//! `POST /v1/webhook/{name}` route.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use cortex::ingress::{
    AdmittedIngress, IngressGate, IngressMessage, IngressSource, MessageBody, PrincipalId,
};
use cortex::util::hex::hex_encode;

use super::definitions;
use super::extract::{extract_string, extract_string_opt, verify_signature, HmacError};
use super::replay::{receipt_key, Receipt, ReplayGuard};

/// Maximum body size accepted by the webhook surface — 1 MiB.
/// Bodies above this are 413'd before HMAC verification, which is a
/// load-shed defense (HMAC over very large bodies is CPU-bound).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Shared state for the generic-webhook routes.
#[derive(Clone)]
pub struct WebhookState {
    /// Open a fresh DB connection per request.
    pub db_open: crate::DbOpener,
    /// Pre-dispatch gate (rate-limit + sanitize + audit).
    pub gate: Arc<IngressGate>,
    /// Sink that receives admitted ingresses for downstream dispatch.
    /// Tests inject a recording sink; production wires it to the
    /// agent loop (mirrors the OpenAI-compat dispatcher pattern).
    pub sink: Arc<dyn AdmitSink>,
    /// Receipts of the signed requests already admitted, so a replay inside
    /// the signature window does not run the agent a second time.
    pub replay: Arc<ReplayGuard>,
}

/// The sink has no room for the ingress right now. The route answers 503 so
/// the upstream service retries, instead of a 202 for work that was dropped.
#[derive(Debug, PartialEq, Eq)]
pub struct SinkBusy;

/// Hands an admitted webhook ingress to the agent loop. Trait so
/// tests can record what was admitted without spinning a real agent.
#[async_trait::async_trait]
pub trait AdmitSink: Send + Sync + 'static {
    /// Receive one admitted ingress. `Ok` means the sink took it: an error
    /// later, on the agent side, is logged, and the route still returns 202
    /// so upstream services don't retry on transient agent-side issues.
    /// [`SinkBusy`] means the sink did not take it.
    async fn handle(&self, admitted: AdmittedIngress) -> Result<(), SinkBusy>;
}

/// Build the router for the generic webhook surface.
pub fn router(state: WebhookState) -> Router {
    Router::new()
        .route("/v1/webhook/{name}", post(webhook_handler))
        .with_state(state)
}

async fn webhook_handler(
    State(state): State<WebhookState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!(
                "body exceeds {MAX_BODY_BYTES}-byte limit ({} bytes received)",
                body.len()
            ),
        );
    }

    let db = match (state.db_open)().await {
        Ok(d) => d,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "backend unavailable"),
    };

    let definition = match definitions::lookup(&db, &name).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            // Anti-enumeration: missing-vs-revoked are
            // indistinguishable in the response. A successful POST
            // to `/v1/webhook/{name}` for an unknown `name` returns
            // the same 404 as one whose secret has been revoked.
            return error_response(StatusCode::NOT_FOUND, "no such webhook");
        }
        Err(_) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "webhook lookup failed");
        }
    };

    // The stored `secret_hash` IS the HMAC key both sides use —
    // SHA-256 of the random plaintext shown to the user at create
    // time. Equivalent to a single-iteration KDF over a 32-byte
    // CSPRNG secret. DB read implies sig-forge ability, same threat
    // profile as the existing `credentials` table; OS-keychain wrapping
    // for this column is a follow-up.
    let secret_for_hmac = hex_encode(&definition.secret_hash);
    let now = chrono::Utc::now().timestamp();
    let sig_header = headers
        .get("x-borg-signature")
        .and_then(|v| v.to_str().ok());
    let ts_header = headers
        .get("x-borg-timestamp")
        .and_then(|v| v.to_str().ok());

    let signed_at = match verify_signature(&secret_for_hmac, &body, sig_header, ts_header, now) {
        Ok(ts) => ts,
        Err(e) => {
            let status = match e {
                HmacError::MissingHeader(_) | HmacError::MalformedHeader(_) => {
                    StatusCode::BAD_REQUEST
                }
                HmacError::Replay { .. } | HmacError::Mismatch | HmacError::EmptySecret => {
                    StatusCode::UNAUTHORIZED
                }
            };
            return error_response(status, &e.to_string());
        }
    };

    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, &format!("body is not JSON: {e}"));
        }
    };

    let sender_id = match extract_string(&payload, &definition.sender_path) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => {
            return error_response(StatusCode::BAD_REQUEST, "extracted sender_id is empty");
        }
        Err(e) => return error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let thread_id = definition
        .thread_path
        .as_deref()
        .and_then(|p| extract_string_opt(&payload, p))
        .filter(|s| !s.is_empty());
    let body_text = match extract_string(&payload, &definition.body_path) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    let message = IngressMessage {
        source: IngressSource::Webhook(definition.name.clone()),
        principal: PrincipalId::new(format!("webhook:{}", definition.name)),
        sender_id,
        thread_id,
        body: MessageBody::text(body_text),
        meta: payload,
        received_at: now,
    };

    let admitted = match state.gate.admit(message) {
        Ok(a) => a,
        Err(e) => {
            let status = match e {
                cortex::ingress::IngressReject::EmptyBody => StatusCode::BAD_REQUEST,
                cortex::ingress::IngressReject::RateLimited { .. }
                | cortex::ingress::IngressReject::PrincipalCapacityExhausted => {
                    StatusCode::TOO_MANY_REQUESTS
                }
            };
            return error_response(status, &e.to_string());
        }
    };

    // The receipt is taken last, once nothing but the sink can still refuse
    // the request: a request answered 400 or 429 above was not handed on, and
    // its retry must not be taken for a replay.
    let receipt = receipt_key(&definition.name, signed_at, &body);
    match state.replay.record(receipt, signed_at, now) {
        Receipt::Fresh => {}
        // The upstream's own retry of a request that already went through.
        // 200, not an error, so it stops retrying.
        Receipt::Duplicate => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({"status": "duplicate"})),
            )
                .into_response();
        }
        Receipt::Full => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many webhook requests in flight; retry shortly",
            );
        }
    }

    // Dropped without `keep` on every way out but success, including this
    // handler being dropped at the await below when the caller hangs up.
    let pending = state.replay.pending(receipt);
    if state.sink.handle(admitted).await.is_err() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "this webhook's queue is full; retry shortly",
        );
    }

    pending.keep();

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"status": "accepted"})),
    )
        .into_response()
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": {"message": msg}}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use cortex::db::Database;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    use std::sync::Mutex;
    use tower::ServiceExt;

    /// Records the most recent admitted ingress so tests can assert
    /// the gate passed expected fields through to the agent layer.
    #[derive(Default)]
    struct RecordingSink {
        admitted: Mutex<Vec<AdmittedIngress>>,
    }

    #[async_trait::async_trait]
    impl AdmitSink for RecordingSink {
        async fn handle(&self, admitted: AdmittedIngress) -> Result<(), SinkBusy> {
            self.admitted
                .lock()
                .expect("test mutex unpoisoned")
                .push(admitted);
            Ok(())
        }
    }

    async fn make_state() -> (
        WebhookState,
        Arc<RecordingSink>,
        super::super::definitions::CreatedWebhook,
        tempfile::TempDir,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("test.db");
        let path_for_factory = path.clone();
        let db_open: crate::DbOpener = Arc::new(move || {
            let p = path_for_factory.clone();
            Box::pin(async move { Database::open_at(&p).await })
        });

        let setup_db = (db_open)().await.expect("open setup db");
        let created = super::super::definitions::create(
            &setup_db,
            "alerts",
            "$.user.id",
            Some("$.thread_id"),
            "$.text",
        )
        .await
        .expect("create webhook");

        let sink = Arc::new(RecordingSink::default());
        let gate = Arc::new(IngressGate::with_noop_audit(
            100,
            std::time::Duration::from_secs(1),
        ));
        let state = WebhookState {
            db_open,
            gate,
            sink: Arc::clone(&sink) as Arc<dyn AdmitSink>,
            replay: Arc::new(ReplayGuard::default()),
        };
        (state, sink, created, tmp)
    }

    /// Sign a body with the same hashed-secret-as-key model the
    /// production code uses. Upstream documentation will tell users
    /// this is what to compute; the CLI prints the hex-hash secret
    /// at creation time.
    fn sign(secret_hex: &str, ts: i64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret_hex.as_bytes()).expect("hmac");
        mac.update(format!("{ts}.").as_bytes());
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        let hex = hex_encode(&bytes);
        format!("v1={hex}")
    }

    fn secret_hex(created: &super::super::definitions::CreatedWebhook) -> String {
        super::hex_encode(&created.row.secret_hash)
    }

    fn req(name: &str, sig: Option<&str>, ts: Option<&str>, body: &str) -> Request<Body> {
        let mut b = Request::builder()
            .method("POST")
            .uri(format!("/v1/webhook/{name}"))
            .header("content-type", "application/json");
        if let Some(s) = sig {
            b = b.header("x-borg-signature", s);
        }
        if let Some(t) = ts {
            b = b.header("x-borg-timestamp", t);
        }
        b.body(Body::from(body.to_string())).expect("build")
    }

    #[tokio::test]
    async fn valid_signed_payload_admits_and_dispatches() {
        // Round-trip happy path: a signed payload extracts the
        // configured fields, passes the gate, and reaches the sink
        // with the right session key + source. Regression here means
        // upstream events silently drop on the floor.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u-42"},"text":"deploy started","thread_id":"t-7"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let recorded = sink.admitted.lock().expect("lock");
        assert_eq!(recorded.len(), 1);
        let a = &recorded[0];
        assert!(matches!(&a.message.source, IngressSource::Webhook(n) if n == "alerts"));
        assert_eq!(a.message.sender_id, "u-42");
        assert_eq!(a.message.thread_id.as_deref(), Some("t-7"));
        assert_eq!(a.message.body.text, "deploy started");
        assert_eq!(a.session_key, "u-42:t-7");
    }

    /// A signed request stays valid for the whole replay window. Sent again
    /// inside it — a captured request, or the upstream's own retry — it must
    /// not run the agent a second time.
    #[tokio::test]
    async fn a_replayed_request_is_admitted_once() {
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u-42"},"text":"deploy started"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());
        let send = |ts: String, sig: String| {
            router(state.clone()).oneshot(req("alerts", Some(&sig), Some(&ts), body))
        };

        let first = send(now.to_string(), sig.clone()).await.expect("call");
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        let replay = send(now.to_string(), sig.clone()).await.expect("call");
        assert_eq!(replay.status(), StatusCode::OK, "a replay is not an error");
        // Other spellings of the same signed request verify too, and are the
        // same request.
        let padded = send(format!("0{now}"), sig.clone()).await.expect("call");
        assert_eq!(padded.status(), StatusCode::OK);
        let shouted = format!("v1={}", sig.trim_start_matches("v1=").to_uppercase());
        let shouted = send(now.to_string(), shouted).await.expect("call");
        assert_eq!(shouted.status(), StatusCode::OK);
        assert_eq!(sink.admitted.lock().expect("lock").len(), 1);

        // The same body signed at another second is a new request.
        let later = sign(&secret, now + 1, body.as_bytes());
        let fresh = send((now + 1).to_string(), later).await.expect("call");
        assert_eq!(fresh.status(), StatusCode::ACCEPTED);
        assert_eq!(sink.admitted.lock().expect("lock").len(), 2);
    }

    /// A request the sink refused was not handed on, so the upstream's
    /// retry of it must go through.
    #[tokio::test]
    async fn a_request_the_sink_refused_can_be_retried() {
        struct BusyOnce(std::sync::atomic::AtomicBool, RecordingSink);
        #[async_trait::async_trait]
        impl AdmitSink for BusyOnce {
            async fn handle(&self, admitted: AdmittedIngress) -> Result<(), SinkBusy> {
                if self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(SinkBusy);
                }
                self.1.handle(admitted).await
            }
        }
        let (mut state, _sink, created, _tmp) = make_state().await;
        let busy = Arc::new(BusyOnce(true.into(), RecordingSink::default()));
        state.sink = Arc::clone(&busy) as Arc<dyn AdmitSink>;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u-42"},"text":"deploy started"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());
        let send = || {
            router(state.clone()).oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
        };

        assert_eq!(
            send().await.expect("call").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(send().await.expect("call").status(), StatusCode::ACCEPTED);
        assert_eq!(busy.1.admitted.lock().expect("lock").len(), 1);
    }

    /// A caller that hangs up while the request waits on the sink drops
    /// the handler. Nothing was handed on, so the retry must go through and
    /// not be answered "duplicate".
    #[tokio::test]
    async fn a_request_dropped_before_the_sink_took_it_can_be_retried() {
        struct StuckOnce(std::sync::atomic::AtomicBool, RecordingSink);
        #[async_trait::async_trait]
        impl AdmitSink for StuckOnce {
            async fn handle(&self, admitted: AdmittedIngress) -> Result<(), SinkBusy> {
                if self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                self.1.handle(admitted).await
            }
        }
        let (mut state, _sink, created, _tmp) = make_state().await;
        let stuck = Arc::new(StuckOnce(true.into(), RecordingSink::default()));
        state.sink = Arc::clone(&stuck) as Arc<dyn AdmitSink>;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u-42"},"text":"deploy started"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());
        let send = || {
            router(state.clone()).oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
        };

        let hung_up = tokio::time::timeout(std::time::Duration::from_millis(200), send()).await;
        assert!(hung_up.is_err(), "the first request must still be waiting");

        assert_eq!(send().await.expect("call").status(), StatusCode::ACCEPTED);
        assert_eq!(stuck.1.admitted.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn missing_signature_returns_400() {
        // Distinct from 401 (presented but bad): a missing header is
        // a client-misconfiguration error.
        let (state, _sink, _created, _tmp) = make_state().await;
        let body = r#"{"user":{"id":"u"},"text":"x"}"#;
        let now = chrono::Utc::now().timestamp();

        let resp = router(state)
            .oneshot(req("alerts", None, Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn bad_signature_returns_401() {
        // Forged sig must hit 401, not 4xx-other and not 200.
        let (state, sink, _created, _tmp) = make_state().await;
        let body = r#"{"user":{"id":"u"},"text":"x"}"#;
        let now = chrono::Utc::now().timestamp();
        let bad = "v1=00000000000000000000000000000000000000000000000000000000000000ff";

        let resp = router(state)
            .oneshot(req("alerts", Some(bad), Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // And the sink stays empty — no agent dispatch on auth fail.
        assert!(sink.admitted.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn replay_outside_window_returns_401() {
        // Stale timestamp: 6 minutes ago. Even with a perfectly
        // valid HMAC over `{stale_ts}.{body}`, the verifier rejects.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u"},"text":"x"}"#;
        let stale = chrono::Utc::now().timestamp() - 360;
        let sig = sign(&secret, stale, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&stale.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(sink.admitted.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn unknown_webhook_name_returns_404() {
        // Anti-enumeration: returns 404 before HMAC verify, same as
        // a revoked webhook would.
        let (state, _sink, _created, _tmp) = make_state().await;
        let body = "{}";
        let now = chrono::Utc::now().timestamp();
        let resp = router(state)
            .oneshot(req(
                "does-not-exist",
                Some("v1=00"),
                Some(&now.to_string()),
                body,
            ))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn missing_required_field_returns_400() {
        // sender_id missing → 400 with the path mentioned. Helps
        // operators debug their JSONPath config without exposing the
        // entire payload back to the upstream caller.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"text":"hello"}"#; // no `user.id`
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(sink.admitted.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn omitted_thread_path_is_optional() {
        // thread_id is configured at `$.thread_id` but the payload
        // doesn't include it — that's allowed for non-threaded
        // sources. The session key collapses to `sender:`.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":"u-1"},"text":"x"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let recorded = sink.admitted.lock().expect("lock");
        assert_eq!(recorded[0].message.thread_id, None);
        assert_eq!(recorded[0].session_key, "u-1:");
    }

    #[tokio::test]
    async fn empty_extracted_sender_id_returns_400() {
        // The sender path resolves but to "" — an empty principal must be
        // rejected before it reaches the gate, with a distinct message.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        let body = r#"{"user":{"id":""},"text":"x"}"#;
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&now.to_string()), body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(
            v["error"]["message"]
                .as_str()
                .expect("message")
                .contains("sender_id is empty"),
            "got: {v}"
        );
        assert!(sink.admitted.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn body_at_exactly_the_cap_is_accepted() {
        // The 1 MiB limit is exclusive: a signed body of exactly
        // MAX_BODY_BYTES must pass the size gate and be admitted. This
        // pins both the boundary comparison and the cap's magnitude — a
        // shrunken cap would 413 this payload.
        let (state, sink, created, _tmp) = make_state().await;
        let secret = secret_hex(&created);
        // 1 MiB spelled out, not via MAX_BODY_BYTES: sizing the payload
        // off the constant would track a wrongly-shrunken cap and hide
        // the regression this test exists to catch.
        let cap = 1024 * 1024_usize;
        let prefix = r#"{"user":{"id":"u-9"},"text":"big","pad":""#;
        let suffix = r#""}"#;
        let pad = "p".repeat(cap - prefix.len() - suffix.len());
        let body = format!("{prefix}{pad}{suffix}");
        assert_eq!(body.len(), cap);
        let now = chrono::Utc::now().timestamp();
        let sig = sign(&secret, now, body.as_bytes());

        let resp = router(state)
            .oneshot(req("alerts", Some(&sig), Some(&now.to_string()), &body))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(sink.admitted.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn body_too_large_returns_413() {
        // Abuse defense: a 2 MiB payload should never reach the
        // (CPU-bound) HMAC verifier. The size cap is checked first.
        let (state, _sink, _created, _tmp) = make_state().await;
        let big = "x".repeat(MAX_BODY_BYTES + 1);
        let resp = router(state)
            .oneshot(req("alerts", Some("v1=00"), Some("0"), &big))
            .await
            .expect("call");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
