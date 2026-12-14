use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use cortex::auth::tokens;
use cortex::managed::HostedSurface;

use crate::DbOpener;

/// What the browser surface asks of a request.
#[derive(Clone)]
pub enum Gate {
    /// A client token with the `webui` scope.
    ClientToken(DbOpener),
    /// A hosted Borg: the owner header must name the owner. Whatever fronts
    /// this Borg authenticated the person and set the header; nothing else
    /// can reach it.
    Owner(HostedSurface),
}

impl Gate {
    /// How the SPA signs in under this gate, as `index.html` tells it.
    pub fn mode(&self) -> &'static str {
        match self {
            Gate::ClientToken(_) => "token",
            Gate::Owner(_) => "proxy",
        }
    }
}

/// Apply `gate` to a gRPC-Web request.
pub async fn require_gate(State(gate): State<Gate>, request: Request, next: Next) -> Response {
    match gate {
        Gate::ClientToken(db_open) => require_client_token(State(db_open), request, next).await,
        Gate::Owner(hosted) => {
            // A page this Borg published runs with no origin (its
            // `Content-Security-Policy: sandbox`), and the browser says so.
            // The owner's own session must not be usable from one.
            if request
                .headers()
                .get(header::ORIGIN)
                .map(axum::http::HeaderValue::as_bytes)
                == Some(b"null")
            {
                return permission_denied("this page cannot use this Borg");
            }
            let owner = request
                .headers()
                .get(hosted.owner_header.as_str())
                .and_then(|value| value.to_str().ok());
            if hosted.is_owner(owner) {
                next.run(request).await
            } else {
                permission_denied("this Borg belongs to someone else")
            }
        }
    }
}

/// Bearer-token gate for the browser's gRPC-Web mount.
///
/// Reuses the same `client_tokens` rows as the OpenAI-compat and MCP surfaces,
/// so the browser is authenticated exactly like every other network client,
/// but the row must carry the `webui` scope (`borg web` issues one): the Admin
/// service behind this mount has write RPCs that a token handed to a chat
/// client or MCP host must not reach. The unix socket needs no equivalent —
/// its file permissions are the boundary — which is why only this path is
/// gated.
pub async fn require_client_token(
    State(db_open): State<DbOpener>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_owned);

    let Some(token) = token else {
        return unauthenticated("missing bearer token");
    };

    let Ok(db) = (db_open)().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "auth backend unavailable").into_response();
    };

    match tokens::verify_for(&db, &token, tokens::Surface::WebUi).await {
        Ok(_) => next.run(request).await,
        Err(_) => unauthenticated(
            "invalid or revoked client token, or one without the webui scope (run `borg web`)",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt as _;

    fn gated_router(db_open: DbOpener) -> Router {
        Router::new()
            .route("/probe", get(|| async { "inner reached" }))
            .layer(axum::middleware::from_fn_with_state(
                db_open,
                require_client_token,
            ))
    }

    fn failing_db() -> DbOpener {
        std::sync::Arc::new(|| Box::pin(async { anyhow::bail!("no database in this test") }))
    }

    /// The gate is the browser surface's only authentication. A request
    /// without a bearer token must be refused as gRPC-Web UNAUTHENTICATED
    /// (401 + grpc-status 16) and must never reach the inner service.
    #[tokio::test]
    async fn missing_token_is_grpc_web_unauthenticated() {
        let resp = gated_router(failing_db())
            .oneshot(
                Request::builder()
                    .uri("/probe")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("grpc-status")
                .expect("grpc-web clients need a grpc-status trailer-header"),
            "16"
        );
        assert_eq!(
            resp.headers().get("grpc-message").unwrap(),
            "unauthenticated"
        );
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("missing bearer token"),
            "refusal must say what was missing: {body}"
        );
        assert!(
            !body.contains("inner reached"),
            "the inner service must not run for an unauthenticated request"
        );
    }

    /// When the auth backend cannot be opened the gate must fail closed
    /// with 503 — not wave the request through, not claim the token is bad.
    #[tokio::test]
    async fn db_unavailable_fails_closed_with_503() {
        let resp = gated_router(failing_db())
            .oneshot(
                Request::builder()
                    .uri("/probe")
                    .header("authorization", "Bearer some-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert!(
            !String::from_utf8_lossy(&body).contains("inner reached"),
            "the inner service must not run when auth cannot be checked"
        );
    }

    /// A hosted Borg answers its owner's browser, and not a page it
    /// published: that page has no origin, and the browser sends `null`.
    #[tokio::test]
    async fn a_hosted_borg_refuses_a_page_with_no_origin_even_for_its_owner() {
        let hosted = HostedSurface {
            owner: "ana".into(),
            owner_header: "x-agent-owner".into(),
            platform: None,
        };
        let app = Router::new()
            .route("/probe", get(|| async { "inner reached" }))
            .layer(axum::middleware::from_fn_with_state(
                Gate::Owner(hosted),
                require_gate,
            ));
        let call = |origin: Option<&'static str>| {
            let mut request = Request::builder()
                .uri("/probe")
                .header("x-agent-owner", "ana");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        assert_eq!(call(None).await.unwrap().status(), StatusCode::OK);
        let own = call(Some("https://agent.example.com")).await.unwrap();
        assert_eq!(own.status(), StatusCode::OK);
        let published = call(Some("null")).await.unwrap();
        assert_ne!(published.status(), StatusCode::OK);
        assert_eq!(published.headers()["grpc-status"], "7");
    }
}

/// 403 carrying `grpc-status: 7`: a signed-in person who is not this
/// Borg's owner.
fn permission_denied(message: &str) -> Response {
    grpc_refusal(StatusCode::FORBIDDEN, "7", "permission denied", message)
}

/// 401 carrying `grpc-status: 16`.
fn unauthenticated(message: &str) -> Response {
    grpc_refusal(StatusCode::UNAUTHORIZED, "16", "unauthenticated", message)
}

/// A refusal that carries its gRPC status in the headers, so gRPC-Web
/// clients surface the real error instead of an opaque transport failure.
fn grpc_refusal(status: StatusCode, code: &str, label: &str, message: &str) -> Response {
    (
        status,
        [("grpc-status", code), ("grpc-message", label)],
        message.to_owned(),
    )
        .into_response()
}
