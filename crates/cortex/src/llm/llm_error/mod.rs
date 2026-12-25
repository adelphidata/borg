use std::fmt;
use std::time::Duration;

use crate::llm::provider::Provider;
use crate::security::secrets::redact_secrets;

mod classify;
mod retry;

// `classify_status` (below) dispatches 400/404 bodies through these refinements.
use classify::{
    body_indicates_billing_exhaustion, body_indicates_cloudflare_block,
    body_indicates_content_policy, body_indicates_context_overflow,
    body_indicates_expired_credential, body_indicates_gateway_policy_refusal,
    body_indicates_image_unsupported, body_indicates_invalid_key,
    body_indicates_malformed_tool_call, body_indicates_model_not_found,
    body_indicates_no_allowed_providers, body_indicates_region_refusal,
    body_indicates_server_injected_param, body_indicates_slow_down,
    body_indicates_unprocessable_overflow, body_mentions_model,
};

pub use classify::{affordable_max_tokens, classify_402, classify_error_text};
pub(crate) use classify::{classify_anthropic_stream_error, classify_network_error};
pub(crate) use retry::{in_loop_retry_delay, override_retry_after};
pub use retry::{parse_retry_after, parse_retry_after_header, parse_retry_hint_from_body};

/// Maximum bytes of provider response body retained in error messages.
/// Bodies are redacted first, then truncated — keeps logs bounded and avoids
/// echoing large quota/billing payloads or accidental secret material.
const ERROR_BODY_MAX_LEN: usize = 512;

/// Sanitize a provider error response body before it is embedded in an
/// `anyhow!` chain (which subsequently flows to `tracing::warn!`). Runs
/// `redact_secrets` (catches sk-…, ghp_…, AKIA…, JWTs, KEY=value, DB URIs,
/// private keys) and truncates to `ERROR_BODY_MAX_LEN` bytes.
fn sanitize_body(body: &str) -> String {
    // Redact before clamping: truncation must not be what hides a secret.
    let redacted = redact_secrets(body);
    crate::util::truncate::truncate_bytes(&redacted, ERROR_BODY_MAX_LEN, "…[truncated]")
}

/// Why a provider failed — drives cooldown duration, key rotation, failover,
/// and reactive recovery decisions (compaction, payload shrink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverReason {
    /// Authentication failure that may be a bad key — rotating to another key
    /// in the pool could recover (401).
    Auth,
    /// Authorization denied in a way rotating keys won't fix (403) — account
    /// disabled, org-level policy, model gated behind entitlement.
    AuthPermanent,
    /// Billing or quota exhaustion (402).
    Billing,
    /// A 402 that names the output cap the account can still afford: the
    /// credential has credit, only the requested `max_tokens` outruns it.
    /// The client lowers the cap and re-sends once; a second one is
    /// [`Self::Billing`]. Never benches the credential on its own.
    OutputCapUnaffordable,
    /// The provider refused the request on content grounds. The verdict is
    /// about the conversation, not the credential or the server, so no
    /// retry, backoff, or key rotation can change it. A different provider
    /// may still answer, so the fallback chain gets its turn.
    ContentPolicy,
    /// The provider, or the edge in front of it, refused the request because
    /// of where it came from: a region or territory the provider does not
    /// serve, or a network its edge blocks. The key was not the reason, so
    /// the credential stays in the pool. A retry gets the same answer; a
    /// provider that serves this region may still answer, so the fallback
    /// chain gets its turn.
    AccessBlocked,
    /// Too many requests (429).
    RateLimit,
    /// Server overloaded or unavailable (500/502/503/504).
    Overloaded,
    /// The provider did not answer in time. The connection itself was fine —
    /// the response was just too slow.
    Timeout,
    /// The connection to the provider dropped or could not be established.
    ///
    /// Split from [`Self::Timeout`] because the recovery is different: a slow
    /// response is worth retrying at ordinary speed, while an unreachable
    /// provider is not — retrying it on the normal schedule burns the whole
    /// budget in seconds and reports failure while the network is merely
    /// between states. This class backs off far harder and tells the user why
    /// it is waiting.
    ///
    /// Scope today: only the response-stream read path constructs this.
    /// [`classify_error_text`] still maps connection prose ("connection reset
    /// by peer") to [`Self::Timeout`], so a failure at request-send time keeps
    /// the ordinary schedule. Widening the classifier is the follow-up.
    ConnectionLost,
    /// Malformed request with no useful recovery path (400 without
    /// context/payload keywords).
    Format,
    /// The provider rejected the *model's own* tool-call arguments — the
    /// assistant turn being replayed carries argument JSON the endpoint
    /// cannot parse or validate. The broken turn is identical on every slot,
    /// so neither a retry nor a sibling provider can serve it; the agent
    /// layer has to repair or drop the turn instead.
    MalformedToolCall,
    /// Request body exceeds the model's context window — compaction before
    /// retry is the recovery path.
    ContextOverflow,
    /// Request body exceeds the transport payload cap (413).
    PayloadTooLarge,
    /// The requested model id isn't available on this provider (404 with
    /// "model" in the body) — fast-fail, don't retry.
    ModelNotFound,
    /// The model cannot accept image input, so a multimodal request is
    /// undeliverable as sent (OpenRouter answers "No endpoints found that
    /// support image input" with a 404). The recovery is to drop the image
    /// parts and re-send text-only, not to rotate keys or abort the turn.
    ImageUnsupported,
    /// Unclassified error.
    Unknown,
}

impl fmt::Display for FailoverReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth => write!(f, "auth"),
            Self::AuthPermanent => write!(f, "auth_permanent"),
            Self::Billing => write!(f, "billing"),
            Self::OutputCapUnaffordable => write!(f, "output_cap_unaffordable"),
            Self::ContentPolicy => write!(f, "content_policy"),
            Self::AccessBlocked => write!(f, "access_blocked"),
            Self::RateLimit => write!(f, "rate_limit"),
            Self::Overloaded => write!(f, "overloaded"),
            Self::Timeout => write!(f, "timeout"),
            Self::ConnectionLost => write!(f, "connection_lost"),
            Self::Format => write!(f, "format"),
            Self::MalformedToolCall => write!(f, "malformed_tool_call"),
            Self::ContextOverflow => write!(f, "context_overflow"),
            Self::PayloadTooLarge => write!(f, "payload_too_large"),
            Self::ModelNotFound => write!(f, "model_not_found"),
            Self::ImageUnsupported => write!(f, "image_unsupported"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

/// An error from an LLM provider request.
#[derive(Debug)]
pub enum LlmError {
    /// Transient error that may succeed on retry.
    Retryable {
        /// The underlying error.
        source: anyhow::Error,
        /// Optional server-suggested retry delay.
        retry_after: Option<Duration>,
        /// Classification of the failure.
        reason: FailoverReason,
        /// HTTP status that produced this error, when it came from a provider
        /// response. `None` for locally-raised errors (serialization, network,
        /// parse). Recorded on the credential so `borg auth list` can show
        /// *why* a key is benched, not just that it is.
        status: Option<u16>,
    },
    /// Permanent error that will not succeed on retry.
    Fatal {
        /// The underlying error.
        source: anyhow::Error,
        /// Classification of the failure.
        reason: FailoverReason,
        /// HTTP status that produced this error, when it came from a provider
        /// response. See [`Self::Retryable::status`].
        status: Option<u16>,
    },
    /// Request was cancelled via cancellation token.
    Interrupted,
    /// The credential backing the call was revoked mid-flight (operator
    /// removal or 401/403 on a concurrent request). The pool's
    /// `cancel_active_calls` fired the cancellation token bound to this
    /// stream. Distinct from `Interrupted` because the agent layer should
    /// rotate to a different credential and retry — the conversation is
    /// recoverable. Distinct from `Fatal { AuthPermanent }` because the
    /// stream was aborted from the pool side, not the provider's response.
    AuthRevoked,
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Retryable { source, .. } => write!(f, "{source}"),
            Self::Fatal { source, .. } => write!(f, "{source}"),
            Self::Interrupted => write!(f, "request interrupted"),
            Self::AuthRevoked => write!(f, "credential revoked mid-stream"),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    /// Returns `true` if this error is transient and may succeed on retry.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable { .. })
    }

    /// A non-retryable error from a local failure (serialization, response
    /// parsing) rather than a provider verdict.
    pub fn fatal(source: impl Into<anyhow::Error>) -> Self {
        Self::Fatal {
            source: source.into(),
            reason: FailoverReason::Format,
            status: None,
        }
    }

    /// A transient error with no server-supplied retry hint.
    pub fn retryable(source: impl Into<anyhow::Error>) -> Self {
        Self::Retryable {
            source: source.into(),
            retry_after: None,
            reason: FailoverReason::Unknown,
            status: None,
        }
    }

    /// The server-supplied `Retry-After` delay, when the provider sent one.
    ///
    /// `Fatal` deliberately has none. The overloaded case is 402: a transient
    /// usage-limit window is classified `Retryable` by `classify_402` and does
    /// carry the hint, while a `Fatal { Billing }` means hard credit
    /// exhaustion — honoring a short `Retry-After` there would re-probe a
    /// spent account every minute, which is exactly what the long
    /// `billing_cooldown` exists to prevent.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Retryable { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// HTTP status that produced this error, when it came from a provider
    /// response. Threaded into `CredentialPool::report_failure` so a benched
    /// key records the status that benched it.
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Retryable { status, .. } | Self::Fatal { status, .. } => *status,
            _ => None,
        }
    }

    /// Returns the failure classification for this error.
    pub fn reason(&self) -> FailoverReason {
        match self {
            Self::Retryable { reason, .. } | Self::Fatal { reason, .. } => *reason,
            Self::Interrupted => FailoverReason::Unknown,
            // Surface mid-stream revocation as `Auth` so the agent layer
            // routes it through the same rotate-credential path as a 401 on
            // the response. `AuthPermanent` would short-circuit fallback;
            // here we want the next pool credential to get a chance.
            Self::AuthRevoked => FailoverReason::Auth,
        }
    }

    /// True when the agent layer should compact conversation history and
    /// retry the turn before propagating this error. Currently only set for
    /// `ContextOverflow` — payload caps are a different recovery path.
    pub fn should_compress(&self) -> bool {
        matches!(self.reason(), FailoverReason::ContextOverflow)
    }

    /// True when rotating to another credential in the pool may recover.
    /// `AuthPermanent` deliberately returns false — rotating won't help when
    /// the account itself is denied.
    pub fn should_rotate_credential(&self) -> bool {
        matches!(
            self.reason(),
            FailoverReason::Auth | FailoverReason::RateLimit
        )
    }

    /// True when, after retries and rotation fail, the agent should try the
    /// next provider in the fallback chain. `AuthPermanent` skips fallback —
    /// the account itself is denied, which is user-fixable, not transient.
    /// `ModelNotFound` DOES fall back: the failure is specific to the active
    /// (provider, model) slot, and a sibling slot with a different model can
    /// serve the turn — aborting without trying it strands users whose
    /// primary model id went stale. `MalformedToolCall` does NOT: the
    /// request replays the model's own broken tool-call arguments, which are
    /// byte-identical on every slot, so walking the chain only multiplies
    /// the same 400.
    pub fn should_fallback(&self) -> bool {
        !matches!(
            self.reason(),
            FailoverReason::AuthPermanent | FailoverReason::MalformedToolCall
        )
    }

    /// True when retrying the *current* slot is pointless — the request is
    /// structurally broken or user-fixable, so a retry just burns tokens.
    ///
    /// Orthogonal to [`Self::should_fallback`], which asks whether a
    /// *different* slot deserves a try: `ModelNotFound` is fast-fail here
    /// (this model will never appear) yet falls back (a sibling model may
    /// serve).
    pub fn is_fast_fail(&self) -> bool {
        matches!(
            self.reason(),
            FailoverReason::ModelNotFound
                | FailoverReason::AuthPermanent
                | FailoverReason::PayloadTooLarge
                // Re-sending the same multimodal body to the same model can
                // only fail the same way; the recovery is the image-strip
                // retry the client performs before it consults this.
                | FailoverReason::ImageUnsupported
                // The broken tool-call arguments are in the request itself.
                | FailoverReason::MalformedToolCall
                // The refusal is about the content; the same request gets
                // the same verdict.
                | FailoverReason::ContentPolicy
                // The refusal is about where the request came from, and that
                // does not change between two attempts.
                | FailoverReason::AccessBlocked
        )
    }
}

/// The HTTP-style status inside an in-stream error frame, when the frame has
/// one. Only an integer in 400..=599 counts: a relay can send `code: 200`
/// with `success: false`, and a string code ("rate_limit_exceeded") is a
/// label, not a status.
fn stream_error_status(frame: &serde_json::Value) -> Option<reqwest::StatusCode> {
    let error = &frame["error"];
    [
        &error["status_code"],
        &error["status"],
        &error["http_status"],
        &error["code"],
        &frame["code"],
    ]
    .into_iter()
    // The range test sits inside the search: an out-of-range first field
    // (`status_code: 200`) must not hide a valid later one (`code: 429`).
    .find_map(|v| v.as_u64().filter(|n| (400..=599).contains(n)))
    .and_then(|n| u16::try_from(n).ok())
    .and_then(|n| reqwest::StatusCode::from_u16(n).ok())
}

/// Classify an error frame that an OpenAI-compatible endpoint sent inside an
/// HTTP 200 stream. `data` is the raw JSON payload of the frame.
///
/// With a status in the frame the result is the same as for a real HTTP
/// response with that status, so key rotation and fallback behave the same.
/// Without one, the message text decides. The result is always an error.
pub(crate) fn classify_stream_error_frame(data: &str, provider: &str) -> LlmError {
    let frame: serde_json::Value = serde_json::from_str(data).unwrap_or(serde_json::Value::Null);

    // A content refusal is terminal whatever status (if any) wraps it, so it
    // is decided before the status lookup can route it to a retryable arm.
    if body_indicates_content_policy(data) {
        return content_policy_error(provider, data, None);
    }

    if let Some(status) = stream_error_status(&frame) {
        // An unknown provider name only changes the provider-specific arms.
        let provider = provider.parse::<Provider>().unwrap_or(Provider::Custom);
        return classify_status(status, data, provider);
    }

    // Decided from the structured code, not from text: the shared text
    // classifier also reads whole error strings, where the token can sit in
    // an unrelated body.
    if body_indicates_model_not_found(data) {
        return LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} stream error (model not found): {}",
                sanitize_body(data)
            ),
            reason: FailoverReason::ModelNotFound,
            status: None,
        };
    }

    let message = frame["error"]["message"]
        .as_str()
        .or_else(|| frame["error"].as_str())
        .or_else(|| frame["message"].as_str())
        .unwrap_or(data);
    // A string code or type (`insufficient_quota`, `invalid_api_key`) is often
    // the clearest signal, so it goes to the classifier with the message.
    let label = frame["error"]["code"]
        .as_str()
        .or_else(|| frame["error"]["type"].as_str())
        .unwrap_or("");
    let reason =
        classify_error_text(&format!("{label} {message}")).unwrap_or(FailoverReason::Unknown);
    let source = anyhow::anyhow!("{provider} stream error: {}", sanitize_body(data));
    match reason {
        FailoverReason::Auth
        | FailoverReason::AuthPermanent
        | FailoverReason::AccessBlocked
        | FailoverReason::Billing
        | FailoverReason::ModelNotFound
        | FailoverReason::PayloadTooLarge
        | FailoverReason::ImageUnsupported
        | FailoverReason::MalformedToolCall
        | FailoverReason::ContextOverflow
        | FailoverReason::Format => LlmError::Fatal {
            source,
            reason,
            status: None,
        },
        _ => LlmError::Retryable {
            source,
            retry_after: parse_retry_after(data).or_else(|| parse_retry_hint_from_body(data)),
            reason,
            status: None,
        },
    }
}

/// The terminal error for a content-policy refusal. The user-facing text
/// names the next action; the provider body goes to the chain for the log.
fn content_policy_error(provider: impl fmt::Display, body: &str, status: Option<u16>) -> LlmError {
    LlmError::Fatal {
        source: anyhow::anyhow!(
            "{provider} refused this content (content policy). The provider will not \
             answer this request as written; change the request or use another provider: {}",
            sanitize_body(body)
        ),
        reason: FailoverReason::ContentPolicy,
        status,
    }
}

pub(crate) fn classify_status(
    status: reqwest::StatusCode,
    body: &str,
    provider: Provider,
) -> LlmError {
    // A content refusal is decided before any status arm: a gateway may wrap
    // it in a 502 (which would walk the whole backoff ladder) or a 400 (which
    // would read as a malformed request). Not on 401/403: there the body
    // explains why the *credential* is refused ("suspended because it
    // violates our usage policies"), and the credential must still be
    // retired rather than the request blamed.
    let auth_status = matches!(status.as_u16(), 401 | 403);
    if !auth_status && body_indicates_content_policy(body) {
        return content_policy_error(provider, body, Some(status.as_u16()));
    }

    // Prefer the structured `retry_after` field; fall back to free-form body hints
    // (`quotaResetDelay`, `resets_at`, "try again in N seconds", …).
    let retry_after = parse_retry_after(body).or_else(|| parse_retry_hint_from_body(body));
    // Classifier predicates run on the raw body (their needles are intentionally
    // benign), but anything embedded in the user-visible error chain is sanitized
    // first — provider error bodies have leaked auth/billing context historically.
    let safe = sanitize_body(body);

    match status.as_u16() {
        // A 429 that names a spent balance or a spend cap is not a throttle:
        // no cooldown clears it, so retrying (or honoring a short Retry-After)
        // only re-probes a dead account. Fatal `Billing` sends the credential
        // to the long billing bench instead.
        429 if body_indicates_billing_exhaustion(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned 429 (billing error: quota or spend limit exhausted): {safe}"
            ),
            reason: FailoverReason::Billing,
            status: Some(status.as_u16()),
        },
        429 => LlmError::Retryable {
            source: anyhow::anyhow!("{provider} returned 429 (rate limited): {safe}"),
            retry_after,
            reason: FailoverReason::RateLimit,
            status: Some(status.as_u16()),
        },
        // 408 Request Timeout is a transient timing failure the server itself
        // flags as safe to retry (RFC 9110 §15.5.9) — commonly a reverse proxy
        // in front of a slow backend closing its request-read window. Without
        // this arm it fell through to Fatal{Unknown} and aborted the turn.
        408 => LlmError::Retryable {
            source: anyhow::anyhow!("{provider} returned 408 (request timeout): {safe}"),
            retry_after: None,
            reason: FailoverReason::Timeout,
            status: Some(status.as_u16()),
        },
        500 | 502 | 504 => LlmError::Retryable {
            source: anyhow::anyhow!("{provider} returned {status}: {safe}"),
            retry_after,
            reason: FailoverReason::Overloaded,
            status: Some(status.as_u16()),
        },
        // `slow_down` is a throttle that borrowed the outage status: honor
        // the provider's back-off hint and treat it as a rate limit.
        503 if body_indicates_slow_down(body) => LlmError::Retryable {
            source: anyhow::anyhow!("{provider} returned {status} (rate limited: slow down): {safe}"),
            retry_after,
            reason: FailoverReason::RateLimit,
            status: Some(status.as_u16()),
        },
        // A plain outage: a body hint is not a back-off request here, so the
        // backoff schedule decides. Only `slow_down` above honors it.
        503 => LlmError::Retryable {
            source: anyhow::anyhow!("{provider} returned {status} (overloaded): {safe}"),
            retry_after: None,
            reason: FailoverReason::Overloaded,
            status: Some(status.as_u16()),
        },
        401 if matches!(provider, Provider::Bedrock)
            && body_indicates_expired_credential(body) =>
        {
            // Amazon Bedrock answers 401 with "Signature expired" (or an
            // expired STS token) when AWS credentials / a short-lived
            // AWS_BEARER_TOKEN_BEDROCK have aged out. Credentials that publish
            // an expiry never reach here — `bedrock::load_region_and_credentials`
            // steps over a lapsed static source and falls through to the
            // container/IMDS providers, which renew themselves. What is left is
            // the genuinely unrecoverable case: a token with no expiry to read
            // and no in-process way to refresh it, so surface an actionable
            // refresh-your-credentials message. Classify as `Auth` (not
            // `AuthPermanent`): on 401 the pool retires the dead credential, so
            // this still rotates to another AWS profile and, failing that, the
            // `llm.fallback` chain — only surfacing this message once every
            // option is exhausted. `AuthPermanent` would forfeit that failover.
            LlmError::Fatal {
                source: anyhow::anyhow!(
                    "{provider} returned 401 (AWS credentials expired — refresh your AWS credentials, or replace/remove AWS_BEARER_TOKEN_BEDROCK, then restart borg): {safe}"
                ),
                reason: FailoverReason::Auth,
                status: Some(status.as_u16()),
            }
        }
        401 => {
            // Gemini AI Studio uses static API keys (no token-refresh dance)
            // — a 401 means the key is wrong/revoked and rotation alone won't
            // recover it. Treat as permanent so the pool retires the
            // credential instead of cooling-down-and-retrying.
            let reason = if matches!(provider, Provider::Gemini) {
                FailoverReason::AuthPermanent
            } else {
                FailoverReason::Auth
            };
            LlmError::Fatal {
                source: anyhow::anyhow!("{provider} returned 401 (auth error): {safe}"),
                reason,
                status: Some(status.as_u16()),
            }
        }
        // The code is authoritative whatever status carries it: a 400 would
        // otherwise read as `Format` and a 403 as `AuthPermanent`, so the
        // turn would either retry a model id that never resolves or skip the
        // fallback slot that runs a different model.
        400 | 403 | 404 if body_indicates_model_not_found(body) => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned {status} (model not found): {safe}"),
            reason: FailoverReason::ModelNotFound,
            status: Some(status.as_u16()),
        },
        // An organization's gateway refusing this request on policy (a
        // guardrail, an access rule). Not the credential: retiring it would
        // leave a hosted Borg, whose only "key" is the gateway, with none, and
        // the card would send the person to a key they do not have. Treated
        // as a content refusal, so the refused request leaves the
        // conversation and the next message is judged on its own.
        403 if body_indicates_gateway_policy_refusal(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned {status} (refused by policy: the gateway would not pass \
                 this request, and a retry gets the same answer): {safe}"
            ),
            reason: FailoverReason::ContentPolicy,
            status: Some(status.as_u16()),
        },
        // The provider answered, accepted the key, and refused the request by
        // region or territory. Gemini sends this as a 400. Ahead of the edge
        // check so a body that names both reads as the provider's own verdict.
        400 | 403 if body_indicates_region_refusal(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned {status} (access blocked: the provider does not serve \
                 requests from this region; the API key is not the cause): {safe}"
            ),
            reason: FailoverReason::AccessBlocked,
            status: Some(status.as_u16()),
        },
        // A Cloudflare edge block (restricted region, flagged VPN/proxy, or a
        // WAF rule) is not a credential problem: the request never reached
        // the provider, so the key is neither proven bad nor retired. A
        // provider behind a different edge may still answer.
        403 if body_indicates_cloudflare_block(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned 403 (access blocked: request blocked by Cloudflare — \
                 usually a restricted region or a flagged VPN/proxy; try a different network \
                 or region): {safe}"
            ),
            reason: FailoverReason::AccessBlocked,
            status: Some(status.as_u16()),
        },
        // A proxy that throttles with a 403 and names when the window opens
        // again ("reset after 2m"). The key is fine and the window reopens,
        // so this is the 429 case under another status: retiring the
        // credential would lose a key that works again in minutes.
        403 if retry_after.is_some() => LlmError::Retryable {
            source: anyhow::anyhow!(
                "{provider} returned 403 (rate limited: the response names a reset window): {safe}"
            ),
            retry_after,
            reason: FailoverReason::RateLimit,
            status: Some(status.as_u16()),
        },
        403 => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned 403 (auth permanent): {safe}"),
            reason: FailoverReason::AuthPermanent,
            status: Some(status.as_u16()),
        },
        // The account can still pay for a smaller answer: the client lowers
        // `max_tokens` to the stated cap and re-sends once. Fatal so the
        // backoff ladder stays out of it; the credential is not benched.
        402 if affordable_max_tokens(body).is_some() => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned {status} (output cap exceeds remaining credit): {safe}"
            ),
            reason: FailoverReason::OutputCapUnaffordable,
            status: Some(status.as_u16()),
        },
        402 => {
            // 402 is overloaded — some providers return it for transient
            // usage-limit windows that recover on their own, others for a
            // hard credit-exhaustion. Both rotate, but the messaging differs.
            let reason = classify_402(body);
            let label = match reason {
                FailoverReason::RateLimit => "usage limit",
                _ => "billing error",
            };
            // Retry-after may be set when the 402 is a transient usage-limit.
            if matches!(reason, FailoverReason::RateLimit) {
                LlmError::Retryable {
                    source: anyhow::anyhow!("{provider} returned {status} ({label}): {safe}"),
                    retry_after,
                    reason,
                    status: Some(status.as_u16()),
                }
            } else {
                LlmError::Fatal {
                    source: anyhow::anyhow!("{provider} returned {status} ({label}): {safe}"),
                    reason,
                    status: Some(status.as_u16()),
                }
            }
        }
        // Image rejection first: the body may also mention the model (which
        // would otherwise read as `ModelNotFound` and abort the turn), yet the
        // model id is fine — only the pixels are undeliverable.
        400 | 404 if body_indicates_image_unsupported(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned {status} (image input unsupported): {safe}"
            ),
            reason: FailoverReason::ImageUnsupported,
            status: Some(status.as_u16()),
        },
        // The account's own routing rules leave no upstream for this model.
        // The key is valid and a sibling slot with another model can serve,
        // so this is a model the slot cannot reach, not a denied account.
        404 if body_indicates_no_allowed_providers(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned 404 (no allowed providers for model — check account provider preferences at https://openrouter.ai/settings/preferences): {safe}"
            ),
            reason: FailoverReason::ModelNotFound,
            status: Some(status.as_u16()),
        },
        404 if body_mentions_model(body) => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned 404 (model not found): {safe}"),
            reason: FailoverReason::ModelNotFound,
            status: Some(status.as_u16()),
        },
        413 => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned 413 (payload too large): {safe}"),
            reason: FailoverReason::PayloadTooLarge,
            status: Some(status.as_u16()),
        },
        // A 400 rejecting a parameter Borg never sends: the provider's own
        // gateway injected the field and then rejected it. The rejection is
        // not deterministic (a byte-identical request can succeed on retry),
        // so this MUST NOT reach the catch-all `Format` arm below — that arm
        // is permanent and would burn the whole fallback chain on a
        // server-side flake. The request shape was fine, so no compaction.
        400 if body_indicates_server_injected_param(body) => LlmError::Retryable {
            source: anyhow::anyhow!(
                "{provider} returned 400 rejecting a parameter Borg never sends (provider-injected; retrying): {safe}"
            ),
            retry_after: None,
            reason: FailoverReason::Overloaded,
            status: Some(status.as_u16()),
        },
        // The model's own tool-call arguments failed the provider's parse or
        // validation. Checked ahead of the overflow refinement (a validation
        // message can mention tokens) and kept out of the catch-all `Format`
        // arm: `Format` walks the fallback chain, and replaying the identical
        // broken turn on every slot just multiplies the same 400.
        400 if body_indicates_malformed_tool_call(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned 400 (malformed tool call): the model emitted tool-call arguments the endpoint could not parse: {safe}"
            ),
            reason: FailoverReason::MalformedToolCall,
            status: Some(status.as_u16()),
        },
        400 if body_indicates_context_overflow(body) => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned 400 (context overflow): {safe}"),
            reason: FailoverReason::ContextOverflow,
            status: Some(status.as_u16()),
        },
        // A router that answers every validation error with 422 also sends
        // an over-long input that way. Compaction is the way out, as for the
        // 400 above; its other 422s stay with the catch-all.
        422 if body_indicates_unprocessable_overflow(body) => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned 422 (context overflow): {safe}"),
            reason: FailoverReason::ContextOverflow,
            status: Some(status.as_u16()),
        },
        // A wrong key sent back as a bad request. The same verdict as a 401:
        // the pool retires the key and the next one gets its turn. As
        // `Format` the key would stay and fail every later request too.
        400 if body_indicates_invalid_key(body) => LlmError::Fatal {
            source: anyhow::anyhow!(
                "{provider} returned 400 (auth error: the API key is not valid): {safe}"
            ),
            reason: FailoverReason::Auth,
            status: Some(status.as_u16()),
        },
        400 => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned {status} (bad request): {safe}"),
            reason: FailoverReason::Format,
            status: Some(status.as_u16()),
        },
        _ => LlmError::Fatal {
            source: anyhow::anyhow!("{provider} returned {status}: {safe}"),
            reason: FailoverReason::Unknown,
            status: Some(status.as_u16()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    // ── FailoverReason Display ──

    #[test]
    fn failover_reason_display() {
        assert_eq!(FailoverReason::Auth.to_string(), "auth");
        assert_eq!(FailoverReason::Billing.to_string(), "billing");
        assert_eq!(FailoverReason::RateLimit.to_string(), "rate_limit");
        assert_eq!(FailoverReason::Overloaded.to_string(), "overloaded");
        assert_eq!(FailoverReason::Timeout.to_string(), "timeout");
        assert_eq!(FailoverReason::Format.to_string(), "format");
        assert_eq!(FailoverReason::Unknown.to_string(), "unknown");
    }

    // ── LlmError methods ──

    #[test]
    fn retryable_error_is_retryable() {
        let err = LlmError::Retryable {
            source: anyhow::anyhow!("rate limited"),
            retry_after: Some(Duration::from_secs(5)),
            reason: FailoverReason::RateLimit,
            status: None,
        };
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::RateLimit);
    }

    #[test]
    fn fatal_error_is_not_retryable() {
        let err = LlmError::Fatal {
            source: anyhow::anyhow!("auth failed"),
            reason: FailoverReason::Auth,
            status: None,
        };
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Auth);
    }

    #[test]
    fn interrupted_error_is_not_retryable() {
        let err = LlmError::Interrupted;
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Unknown);
    }

    #[test]
    fn llm_error_display() {
        let retryable = LlmError::Retryable {
            source: anyhow::anyhow!("overloaded"),
            retry_after: None,
            reason: FailoverReason::Overloaded,
            status: None,
        };
        assert_eq!(retryable.to_string(), "overloaded");

        let fatal = LlmError::Fatal {
            source: anyhow::anyhow!("bad request"),
            reason: FailoverReason::Format,
            status: None,
        };
        assert_eq!(fatal.to_string(), "bad request");

        assert_eq!(LlmError::Interrupted.to_string(), "request interrupted");
    }

    // ── classify_status ──

    /// A 400 rejecting a parameter Borg never sends is a provider-injected
    /// flake: it must retry (Overloaded), never compact, and never reach the
    /// permanent `Format` arm that would burn the fallback chain.
    #[test]
    fn classify_400_server_injected_param_is_retryable_not_format() {
        let body = r#"{"error":{"code":"invalid_parameter","message":"prompt_cache_retention is not supported for this model"}}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
        assert!(err.is_retryable(), "must retry the identical request");
        assert_eq!(err.reason(), FailoverReason::Overloaded);
        assert!(
            !err.should_compress(),
            "request shape was fine — no compaction"
        );
    }

    /// A genuine client-side bad parameter still fails fast as `Format`: the
    /// server-injected arm only fires for parameters Borg provably never
    /// sends, and only when the body actually rejects them.
    #[test]
    fn classify_400_ordinary_bad_parameter_stays_permanent_format() {
        let cases = [
            // A parameter Borg does send on some routes.
            r#"{"error":{"message":"Unsupported parameter: max_tokens"}}"#,
            // The never-sent parameter mentioned without a rejection phrase.
            r#"{"error":{"message":"prompt_cache_retention accepted"}}"#,
        ];
        for body in cases {
            let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
            assert!(!err.is_retryable(), "{body}: must fail fast");
            assert_eq!(err.reason(), FailoverReason::Format, "{body}");
        }
    }

    #[test]
    fn classify_429_is_retryable_rate_limit() {
        let err = classify_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "{}",
            Provider::OpenRouter,
        );
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::RateLimit);
    }

    /// The HTTP path must agree with the text path: a 429 whose `code` says
    /// the account is exhausted is billing, and a retry cannot clear it.
    #[test]
    fn classify_429_with_an_account_exhaustion_code_is_fatal_billing() {
        for body in [
            r#"{"error":{"message":"Your credit balance is too low","code":"credit_balance_exhausted"}}"#,
            r#"{"error":{"code":"organization_spend_limit_exceeded"}}"#,
            r#"{"error":{"code":"organization_usage_limit_exceeded"}}"#,
        ] {
            let err = classify_status(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                body,
                Provider::OpenAi,
            );
            assert_eq!(err.reason(), FailoverReason::Billing, "{body}");
            assert!(!err.is_retryable(), "{body}");
        }
        let window = classify_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":"rate_limit_exceeded"}}"#,
            Provider::OpenAi,
        );
        assert_eq!(window.reason(), FailoverReason::RateLimit);
        assert!(window.is_retryable());
    }

    #[test]
    fn classify_429_splits_account_exhaustion_from_throttling() {
        // (body, expect fatal billing). Account exhaustion never clears on a
        // cooldown, so it must not be retried; a per-window throttle must.
        let cases: &[(&str, bool)] = &[
            // Structured `error.code` / `error.type`.
            (
                r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#,
                true,
            ),
            (r#"{"error":{"code":"credit_balance_exhausted"}}"#, true),
            (
                r#"{"error":{"code":"organization_spend_limit_exceeded"}}"#,
                true,
            ),
            (r#"{"error":{"code":"project_spend_limit_exceeded"}}"#, true),
            (
                r#"{"error":{"code":"organization_usage_limit_exceeded"}}"#,
                true,
            ),
            (r#"{"error":{"type":"billing_hard_limit_reached"}}"#, true),
            // Aggregator re-wrap: numeric code, upstream error as prose.
            (
                r#"{"error":{"code":429,"message":"upstream: insufficient_quota"}}"#,
                true,
            ),
            ("You exceeded your current quota", true),
            // Throttles stay retryable.
            (
                r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached on tokens per min (TPM)"}}"#,
                false,
            ),
            // A structured throttle code is authoritative over billing prose.
            (
                r#"{"error":{"code":"rate_limit_exceeded","message":"see insufficient_quota docs"}}"#,
                false,
            ),
            // Gemini per-minute quota: "quota exceeded" wording, still a throttle.
            (
                r#"{"error":{"code":429,"message":"Quota exceeded for metric generate_content_requests per minute","status":"RESOURCE_EXHAUSTED"}}"#,
                false,
            ),
            // Gemini free-tier throttle reuses the OpenAI quota sentence.
            (
                r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"37s"}]}}"#,
                false,
            ),
            ("", false),
        ];
        for (body, billing) in cases {
            let err = classify_status(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                body,
                Provider::OpenAi,
            );
            assert_eq!(err.status_code(), Some(429), "{body}");
            if *billing {
                assert!(!err.is_retryable(), "billing 429 must be fatal: {body}");
                assert_eq!(err.reason(), FailoverReason::Billing, "{body}");
                // The rendered message must re-classify as billing on the
                // text-only paths (error_format, scheduled-task retry).
                assert_eq!(
                    classify_error_text(&err.to_string()),
                    Some(FailoverReason::Billing),
                    "{body}"
                );
            } else {
                assert!(err.is_retryable(), "throttle 429 must retry: {body}");
                assert_eq!(err.reason(), FailoverReason::RateLimit, "{body}");
            }
        }
    }

    #[test]
    fn classify_503_slow_down_is_a_rate_limit_with_its_hint() {
        // (body, expected reason, expected retry_after)
        let cases: &[(&str, FailoverReason, Option<Duration>)] = &[
            (
                r#"{"error":{"code":"slow_down","message":"Please reduce your request rate","retry_after":12}}"#,
                FailoverReason::RateLimit,
                Some(Duration::from_secs(12)),
            ),
            (
                r#"{"error":{"code":"slow_down"}}"#,
                FailoverReason::RateLimit,
                None,
            ),
            // A plain outage keeps the Overloaded path and no hint.
            (
                r#"{"error":{"code":"service_unavailable","retry_after":12}}"#,
                FailoverReason::Overloaded,
                None,
            ),
            ("", FailoverReason::Overloaded, None),
        ];
        for (body, reason, retry_after) in cases {
            let err = classify_status(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                body,
                Provider::OpenAi,
            );
            assert!(err.is_retryable(), "{body}");
            assert_eq!(err.reason(), *reason, "{body}");
            assert_eq!(err.retry_after(), *retry_after, "{body}");
            assert_eq!(err.status_code(), Some(503), "{body}");
        }
    }

    /// A content refusal is terminal whatever wraps it: a 502 wrapper must
    /// not walk the backoff ladder, a 400 wrapper must not read as a
    /// malformed request, and an in-stream frame with no status must not
    /// fall to the retryable `Unknown` arm. The fallback chain still gets a
    /// turn (another provider may answer); the credential does not rotate.
    #[test]
    fn content_policy_refusals_are_fatal_under_every_wrapper() {
        let bodies = [
            r#"{"error":{"message":"Output data may contain inappropriate content.","code":502}}"#,
            r#"{"error":{"code":"data_inspection_failed","message":"Input data may contain inappropriate content."}}"#,
            r#"{"error":{"code":"content_policy_violation","message":"Your request was rejected."}}"#,
            r#"{"error":{"message":"This request violates our usage policies."}}"#,
            r#"{"error":{"code":"ResponsibleAIPolicyViolation","message":"The response was filtered."}}"#,
            r#"{"error":{"message":"Content Exists Risk"}}"#,
        ];
        for body in bodies {
            for status in [
                reqwest::StatusCode::BAD_GATEWAY,
                reqwest::StatusCode::BAD_REQUEST,
            ] {
                let err = classify_status(status, body, Provider::OpenRouter);
                assert!(!err.is_retryable(), "{status} {body}");
                assert_eq!(
                    err.reason(),
                    FailoverReason::ContentPolicy,
                    "{status} {body}"
                );
                assert!(err.is_fast_fail(), "{status} {body}");
                assert!(err.should_fallback(), "{status} {body}");
                assert!(!err.should_rotate_credential(), "{status} {body}");
                assert_eq!(err.status_code(), Some(status.as_u16()), "{status} {body}");
                let text = err.to_string();
                assert!(text.contains("refused this content"), "{text}");
            }
            let err = classify_stream_error_frame(body, "openrouter");
            assert!(!err.is_retryable(), "stream {body}");
            assert_eq!(err.reason(), FailoverReason::ContentPolicy, "stream {body}");
        }
        // The needles do not swallow an ordinary outage.
        let plain = classify_status(
            reqwest::StatusCode::BAD_GATEWAY,
            r#"{"error":{"message":"upstream connect error"}}"#,
            Provider::OpenRouter,
        );
        assert!(plain.is_retryable());
        assert_eq!(plain.reason(), FailoverReason::Overloaded);
        // On 401/403 the same words explain why the *credential* is refused,
        // not the request: the auth arms keep their verdict so the dead key
        // is retired instead of the request being blamed.
        let suspended = r#"{"error":{"message":"Your account was suspended because it violates our usage policies."}}"#;
        for (status, reason) in [
            (reqwest::StatusCode::UNAUTHORIZED, FailoverReason::Auth),
            (
                reqwest::StatusCode::FORBIDDEN,
                FailoverReason::AuthPermanent,
            ),
        ] {
            let err = classify_status(status, suspended, Provider::OpenRouter);
            assert_eq!(err.reason(), reason, "{status}");
            assert!(!err.is_retryable(), "{status}");
            assert_eq!(err.status_code(), Some(status.as_u16()), "{status}");
        }
    }

    /// The cap after "afford" is the only figure that matters: the requested
    /// count, thousands separators, and casing must not change the result,
    /// and a body with no cap (or a zero) is not an affordable 402.
    #[test]
    fn affordable_max_tokens_reads_the_cap_after_afford() {
        let cases: &[(&str, Option<u32>)] = &[
            (
                "This request requires more credits, or fewer max_tokens. You requested up to 56272 tokens, but can only afford 12000. To increase, visit https://openrouter.ai/settings/credits",
                Some(12000),
            ),
            ("You requested up to 8,192 tokens, but can only AFFORD 1,500.", Some(1500)),
            ("can only afford 0 tokens", None),
            ("Insufficient credits. Add more credits and retry.", None),
            ("we cannot afford this", None),
            ("", None),
        ];
        for (body, want) in cases {
            assert_eq!(affordable_max_tokens(body), *want, "{body}");
        }
    }

    /// An affordable-cap 402 is its own class: fatal (no backoff ladder),
    /// not a credential bench, not the generic billing verdict. A 402 with no
    /// cap keeps the billing classification.
    #[test]
    fn classify_402_with_an_affordable_cap_is_output_cap_unaffordable() {
        let body = r#"{"error":{"message":"This request requires more credits, or fewer max_tokens. You requested up to 56272 tokens, but can only afford 12000.","code":402}}"#;
        let err = classify_status(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            body,
            Provider::OpenRouter,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::OutputCapUnaffordable);
        assert!(!err.should_rotate_credential());
        assert_eq!(
            affordable_max_tokens(&err.to_string()),
            Some(12000),
            "the cap must survive into the error text the client re-reads"
        );

        let spent = classify_status(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            r#"{"error":{"message":"Insufficient credits"}}"#,
            Provider::OpenRouter,
        );
        assert_eq!(spent.reason(), FailoverReason::Billing);
    }

    #[test]
    fn classify_500_is_retryable_overloaded() {
        let err = classify_status(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "error",
            Provider::OpenAi,
        );
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Overloaded);
    }

    #[test]
    fn classify_502_is_retryable() {
        let err = classify_status(reqwest::StatusCode::BAD_GATEWAY, "", Provider::Anthropic);
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Overloaded);
    }

    #[test]
    fn classify_503_is_retryable_overloaded() {
        let err = classify_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "",
            Provider::Gemini,
        );
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Overloaded);
    }

    #[test]
    fn classify_504_is_retryable() {
        let err = classify_status(
            reqwest::StatusCode::GATEWAY_TIMEOUT,
            "",
            Provider::OpenRouter,
        );
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Overloaded);
    }

    #[test]
    fn classify_408_is_retryable_timeout() {
        // A proxy-side request timeout must be retried, not surfaced as an
        // unknown fatal error that aborts the turn.
        let err = classify_status(
            reqwest::StatusCode::REQUEST_TIMEOUT,
            "request timed out",
            Provider::OpenAi,
        );
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Timeout);
    }

    #[test]
    fn classify_409_still_falls_through_unknown() {
        // Boundary guard for the 408 arm: neighboring 4xx statuses keep the
        // fatal catch-all classification.
        let err = classify_status(reqwest::StatusCode::CONFLICT, "conflict", Provider::OpenAi);
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Unknown);
    }

    #[test]
    fn classify_401_is_fatal_auth() {
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "invalid key",
            Provider::OpenAi,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Auth);
    }

    #[test]
    fn classify_401_bedrock_expired_signature_is_actionable_but_keeps_failover() {
        // Bedrock's "Signature expired" 401 means the AWS credential aged out.
        // It carries a refresh-your-creds hint, but stays `Auth` (not
        // `AuthPermanent`) so the pool can retire the dead key and still rotate
        // to another credential / the llm.fallback chain before giving up.
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "Signature expired: 20260625T000000Z is now earlier than ...",
            Provider::Bedrock,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Auth);
        assert!(
            err.should_rotate_credential(),
            "expired credential must still rotate to another key"
        );
        assert!(
            err.should_fallback(),
            "expired credential must not forfeit the llm.fallback chain"
        );
        assert!(
            err.to_string().contains("refresh your AWS credentials"),
            "expired-signature 401 must surface a recovery hint; got: {err}"
        );
    }

    #[test]
    fn classify_401_bedrock_expired_sts_token_is_actionable() {
        // STS session credentials report expiry with different wording than
        // SigV4; it must still hit the actionable refresh-your-creds path.
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "The security token included in the request is expired",
            Provider::Bedrock,
        );
        assert_eq!(err.reason(), FailoverReason::Auth);
        assert!(
            err.to_string().contains("refresh your AWS credentials"),
            "expired STS token 401 must surface a recovery hint; got: {err}"
        );
    }

    #[test]
    fn classify_401_bedrock_wrong_key_stays_generic_auth() {
        // A non-expiry 401 from Bedrock (e.g. a malformed key) is NOT the expiry
        // case: it stays a generic, rotatable auth error.
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "The security token included in the request is invalid",
            Provider::Bedrock,
        );
        assert_eq!(err.reason(), FailoverReason::Auth);
        assert!(!err.to_string().contains("refresh your AWS credentials"));
    }

    #[test]
    fn classify_401_non_bedrock_expiry_text_stays_generic_auth() {
        // The expiry branch is provider-scoped: the same body from another
        // provider must not be rewritten into the Bedrock-specific message.
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "Signature expired",
            Provider::OpenAi,
        );
        assert_eq!(err.reason(), FailoverReason::Auth);
        assert!(!err.to_string().contains("refresh your AWS credentials"));
    }

    #[test]
    fn classify_403_is_fatal_auth_permanent() {
        let err = classify_status(
            reqwest::StatusCode::FORBIDDEN,
            "forbidden",
            Provider::Anthropic,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::AuthPermanent);
    }

    /// A 403 from the edge in front of the provider, or from the provider's
    /// own region rule, says nothing about the key. The key must stay in the
    /// pool, the turn must not retry, and another provider must get its turn.
    #[test]
    fn a_refusal_by_region_or_edge_is_not_about_the_key() {
        let cases = [
            (
                reqwest::StatusCode::FORBIDDEN,
                Provider::OpenRouter,
                "<html><head><title>Attention Required! | Cloudflare</title></head><body>Sorry, you have been blocked<br>Cloudflare Ray ID: 8a1b2c3d</body></html>",
                "Cloudflare",
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                Provider::OpenAi,
                r#"{"error":{"code":"unsupported_country_region_territory","message":"Country, region, or territory not supported","param":null,"type":"request_forbidden"}}"#,
                "region",
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                Provider::OpenRouter,
                r#"{"error":{"message":"This model is not available in your country.","code":403}}"#,
                "region",
            ),
            (
                reqwest::StatusCode::BAD_REQUEST,
                Provider::Gemini,
                r#"{"error":{"code":400,"message":"User location is not supported for the API use.","status":"FAILED_PRECONDITION"}}"#,
                "region",
            ),
        ];
        for (status, provider, body, names) in cases {
            let err = classify_status(status, body, provider);
            assert_eq!(err.reason(), FailoverReason::AccessBlocked, "{body}");
            assert!(!err.is_retryable(), "{body}");
            assert!(err.is_fast_fail(), "{body}");
            assert!(err.should_fallback(), "{body}");
            assert!(!err.should_rotate_credential(), "{body}");
            let rendered = err.to_string();
            assert!(rendered.contains(names), "{rendered}");
            // The text path sees "403" in the same string. It must not read
            // that as a denied key.
            assert_eq!(
                classify_error_text(&rendered),
                Some(FailoverReason::AccessBlocked),
                "{rendered}"
            );
        }
    }

    /// The other side of the rule above: a 403 with no region wording, also
    /// one that passed through Cloudflare, is still a denied account.
    #[test]
    fn a_plain_403_is_still_a_denied_account() {
        for body in [
            "forbidden",
            r#"{"error":{"message":"Your account has been blocked.","type":"permission_error"},"cf-ray":"8a1b2c3d","server":"cloudflare"}"#,
            // "retry after" with no wait behind it, and a number that belongs
            // to something else.
            r#"{"error":{"message":"Forbidden. Retry after you update your billing details (request 81234)."}}"#,
        ] {
            let err = classify_status(reqwest::StatusCode::FORBIDDEN, body, Provider::OpenAi);
            assert_eq!(err.reason(), FailoverReason::AuthPermanent, "{body}");
            assert!(!err.is_retryable(), "{body}");
        }
    }

    /// A proxy that throttles with a 403 and says when the window opens
    /// again. The same key works after the wait, so it is a rate limit.
    #[test]
    fn a_403_that_names_its_reset_window_is_a_rate_limit() {
        for (body, secs) in [
            ("HTTP 403 (reset after 2m)", 120),
            (
                r#"{"error":{"message":"quota window closed","resets_in_seconds":90}}"#,
                90,
            ),
            (r#"{"error":{"message":"slow down","retry_after":15}}"#, 15),
        ] {
            let err = classify_status(reqwest::StatusCode::FORBIDDEN, body, Provider::Custom);
            assert_eq!(err.reason(), FailoverReason::RateLimit, "{body}");
            assert!(err.is_retryable(), "{body}");
            assert_eq!(err.retry_after(), Some(Duration::from_secs(secs)), "{body}");
        }
    }

    /// Found live on the hosted Borg: the Adelphi gateway's prompt-injection
    /// guardrail answered 403 `guardrail_blocked`, Borg read it as a dead key
    /// ("The model provider rejected the key", with a link to a key the
    /// person does not have). A gateway's policy refusal is about the
    /// request: no credential is retired, and the turn is a content refusal.
    #[test]
    fn a_gateway_policy_refusal_is_about_the_request_not_the_key() {
        for (status, body) in [
            (
                reqwest::StatusCode::FORBIDDEN,
                r#"{"error":{"status":403,"code":"guardrail_blocked","message":"blocked by guardrail injection-block","type":"invalid_request_error"}}"#,
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                r#"{"error":{"status":403,"code":"policy_denied","message":"denied by policy"}}"#,
            ),
        ] {
            let err = classify_status(status, body, Provider::Custom);
            assert_eq!(err.reason(), FailoverReason::ContentPolicy, "{body}");
            assert!(!err.is_retryable(), "{body}");
            assert!(!err.should_rotate_credential(), "{body}");
            assert!(err.to_string().contains("refused by policy"), "{err}");
        }
    }

    #[test]
    fn classify_403_generic_forbidden_stays_plain_auth_permanent() {
        // A non-Cloudflare 403 (genuine account/permission denial) must NOT be
        // rewritten into the Cloudflare-specific message.
        let err = classify_status(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"error":{"message":"You do not have access to this model"}}"#,
            Provider::Anthropic,
        );
        assert_eq!(err.reason(), FailoverReason::AuthPermanent);
        assert!(!err.to_string().contains("Cloudflare"));
    }

    #[test]
    fn classify_402_is_fatal_billing() {
        let err = classify_status(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            "insufficient credits",
            Provider::OpenRouter,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Billing);
    }

    #[test]
    fn classify_400_is_fatal_format() {
        let err = classify_status(
            reqwest::StatusCode::BAD_REQUEST,
            "malformed",
            Provider::OpenAi,
        );
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Format);
    }

    #[test]
    fn classify_unknown_status_is_fatal() {
        let err = classify_status(reqwest::StatusCode::IM_A_TEAPOT, "", Provider::OpenRouter);
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Unknown);
    }

    // ── classify_network_error ──

    #[test]
    fn network_error_is_retryable_timeout() {
        let err = classify_network_error(anyhow::anyhow!("connection reset"));
        assert!(err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::Timeout);
    }

    // ── parse_retry_after ──

    #[test]
    fn parse_retry_after_from_json() {
        let body = r#"{"error":{"retry_after":2.5}}"#;
        let dur = parse_retry_after(body);
        assert_eq!(dur, Some(Duration::from_secs_f64(2.5)));
    }

    #[test]
    fn parse_retry_after_missing_field() {
        let body = r#"{"error":{"message":"too many requests"}}"#;
        assert_eq!(parse_retry_after(body), None);
    }

    #[test]
    fn parse_retry_after_invalid_json() {
        assert_eq!(parse_retry_after("not json"), None);
    }

    #[test]
    fn parse_retry_after_empty_body() {
        assert_eq!(parse_retry_after(""), None);
    }

    #[test]
    fn parse_retry_after_rejects_zero_and_negative() {
        // Defends the cooldown floor — a hostile/degenerate `retry_after: -1`
        // or `0` shouldn't unpark a credential immediately.
        assert_eq!(parse_retry_after(r#"{"error":{"retry_after":0}}"#), None);
        assert_eq!(parse_retry_after(r#"{"error":{"retry_after":-5}}"#), None);
    }

    #[test]
    fn parse_retry_after_clamps_to_24h() {
        let dur =
            parse_retry_after(r#"{"error":{"retry_after":999999999}}"#).expect("clamped, not None");
        assert_eq!(dur, Duration::from_secs(24 * 60 * 60));
    }

    /// Spec: a rate-limit error delivered mid-stream carries its `Retry-After`
    /// inside the JSON (`error.headers`, OpenRouter's `error.metadata.headers`,
    /// or top-level `headers`) because the stream's own HTTP headers are long
    /// gone. Each shape must yield the delay, header name case must not
    /// matter, and the structured `retry_after` field still wins when present.
    #[test]
    fn parse_retry_after_reads_headers_embedded_in_the_body() {
        let cases = [
            (r#"{"error":{"headers":{"retry-after":"7"}}}"#, 7.0),
            (r#"{"error":{"headers":{"Retry-After":12}}}"#, 12.0),
            (
                r#"{"error":{"metadata":{"headers":{"Retry-After":"1.5"}}}}"#,
                1.5,
            ),
            (r#"{"headers":{"RETRY-AFTER":"30"}}"#, 30.0),
        ];
        for (body, secs) in cases {
            assert_eq!(
                parse_retry_after(body),
                Some(Duration::from_secs_f64(secs)),
                "body: {body}"
            );
        }
        // Structured field beats the echoed header.
        assert_eq!(
            parse_retry_after(r#"{"error":{"retry_after":3,"headers":{"retry-after":"99"}}}"#),
            Some(Duration::from_secs(3))
        );
        // A degenerate echoed header is rejected like a degenerate field.
        assert_eq!(
            parse_retry_after(r#"{"error":{"headers":{"retry-after":"0"}}}"#),
            None
        );
        assert_eq!(
            parse_retry_after(r#"{"error":{"headers":{"retry-after":"soon"}}}"#),
            None
        );
        assert_eq!(
            parse_retry_after(r#"{"error":{"headers":{"x-request-id":"abc"}}}"#),
            None
        );
    }

    /// Spec: the overflow code alone, in either spelling, means the prompt is
    /// over the window, whatever the message says and whether it arrives on
    /// a 400 response, a status-less stream frame, or as opaque text. Each
    /// path must route to reactive compaction rather than a generic failure.
    #[test]
    fn an_overflow_code_is_overflow_on_every_path() {
        for code in ["context_length_exceeded", "context_window_exceeded"] {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"Request rejected"}}}}"#);
            let body = body.as_str();
            assert_eq!(
                classify_error_text(body),
                Some(FailoverReason::ContextOverflow),
                "{code}"
            );
            assert_eq!(
                classify_stream_error_frame(body, "openai").reason(),
                FailoverReason::ContextOverflow,
                "{code}"
            );
            assert_eq!(
                classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::Custom).reason(),
                FailoverReason::ContextOverflow,
                "{code}"
            );
        }
    }

    /// Spec: the stream-frame classifier reaches the embedded header, so a
    /// mid-stream 429 frame produces a `Retryable` error that carries the
    /// provider's delay instead of `None`.
    #[test]
    fn stream_error_frame_honours_embedded_retry_after_header() {
        let frame = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error","headers":{"retry-after":"20"}}}"#;
        let err = classify_stream_error_frame(frame, "openai");
        match err {
            LlmError::Retryable { retry_after, .. } => {
                assert_eq!(retry_after, Some(Duration::from_secs(20)));
            }
            other => panic!("expected Retryable, got {other:?}"),
        }
    }

    // ── parse_retry_after_header ──

    #[test]
    fn parse_retry_after_header_seconds_form() {
        assert_eq!(
            parse_retry_after_header("300"),
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn parse_retry_after_header_with_whitespace() {
        assert_eq!(
            parse_retry_after_header(" 45 "),
            Some(Duration::from_secs(45))
        );
    }

    #[test]
    fn parse_retry_after_header_zero_means_retry_now_and_negative_is_rejected() {
        // `0` is the provider saying "retry now" — a zero delay, not `None`
        // (which would fall back to the slower local backoff schedule).
        assert_eq!(parse_retry_after_header("0"), Some(Duration::ZERO));
        assert_eq!(parse_retry_after_header("-5"), None);
        assert_eq!(parse_retry_after_header("NaN"), None);
    }

    #[test]
    fn in_loop_retry_delay_floors_zero_hints_but_keeps_real_ones() {
        // `Retry-After: 0` must not turn the retry loop into a tight spin.
        let zero = parse_retry_after_header("0").expect("0 parses");
        assert_eq!(in_loop_retry_delay(zero), Duration::from_millis(250));
        assert_eq!(
            in_loop_retry_delay(Duration::from_millis(10)),
            Duration::from_millis(250)
        );
        assert_eq!(
            in_loop_retry_delay(Duration::from_secs(7)),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn parse_retry_after_header_reads_http_date_forms() {
        use chrono::Utc;
        let fmt = |t: chrono::DateTime<Utc>| t.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let now = Utc::now();

        // Future date: the delay is the time left until it (allow slack for
        // the second-granular format and the test's own runtime).
        let future = parse_retry_after_header(&fmt(now + chrono::Duration::seconds(120)))
            .expect("a future HTTP-date parses");
        assert!(
            (Duration::from_secs(118)..=Duration::from_secs(120)).contains(&future),
            "future HTTP-date must map to ~120s, got {future:?}"
        );

        // Past date: retry now, not `None`.
        assert_eq!(
            parse_retry_after_header(&fmt(now - chrono::Duration::seconds(600))),
            Some(Duration::ZERO)
        );

        // Far future: clamped to the 24h ceiling like the seconds form.
        assert_eq!(
            parse_retry_after_header(&fmt(now + chrono::Duration::days(30))),
            Some(Duration::from_secs(86_400))
        );
    }

    #[test]
    fn parse_retry_after_header_clamps_to_24h() {
        // 99_999_999 seconds → clamped to 86_400 (24h).
        let d = parse_retry_after_header("99999999").expect("clamped value");
        assert_eq!(d, Duration::from_secs(86_400));
    }

    #[test]
    fn parse_retry_after_header_rejects_garbage() {
        assert_eq!(parse_retry_after_header(""), None);
        assert_eq!(parse_retry_after_header("abc"), None);
        assert_eq!(
            parse_retry_after_header("Wed, 99 Oct 2026 07:28:00 GMT"),
            None
        );
    }

    // ── override_retry_after ──

    #[test]
    fn override_retry_after_replaces_on_retryable() {
        let err = LlmError::Retryable {
            source: anyhow::anyhow!("rate limited"),
            retry_after: Some(Duration::from_secs(5)),
            reason: FailoverReason::RateLimit,
            status: None,
        };
        let overridden = override_retry_after(err, Some(Duration::from_secs(300)));
        if let LlmError::Retryable { retry_after, .. } = overridden {
            assert_eq!(retry_after, Some(Duration::from_secs(300)));
        } else {
            panic!("variant preserved");
        }
    }

    #[test]
    fn override_retry_after_keeps_the_http_status() {
        // Regression: the header override rebuilt the error with
        // `status: None`, so the pool recorded a benched key with no status.
        for (code, body) in [
            (429u16, r#"{"error":{"message":"slow"}}"#),
            (503, r#"{"error":{"code":"slow_down"}}"#),
            (503, "upstream down"),
        ] {
            let err = classify_status(
                reqwest::StatusCode::from_u16(code).unwrap(),
                body,
                Provider::OpenAi,
            );
            let overridden = override_retry_after(err, Some(Duration::from_secs(7)));
            assert_eq!(overridden.status_code(), Some(code), "status for {code}");
            assert_eq!(overridden.retry_after(), Some(Duration::from_secs(7)));
        }
    }

    #[test]
    fn server_errors_keep_the_retry_hint_from_the_body() {
        let body = r#"{"error":{"message":"overloaded","retry_after":30}}"#;
        // A plain 503 is left out on purpose: its hint is ignored (see the
        // slow-down test).
        for status in [500u16, 502, 504] {
            let err = classify_status(
                reqwest::StatusCode::from_u16(status).expect("valid status"),
                body,
                Provider::OpenAi,
            );
            assert_eq!(
                err.retry_after(),
                Some(Duration::from_secs(30)),
                "status {status}"
            );
            assert_eq!(err.reason(), FailoverReason::Overloaded, "status {status}");
        }
        // No hint in the body: the backoff schedule decides.
        let err = classify_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            Provider::OpenAi,
        );
        assert_eq!(err.retry_after(), None);
    }

    #[test]
    fn override_retry_after_noop_when_override_is_none() {
        let err = LlmError::Retryable {
            source: anyhow::anyhow!("rate limited"),
            retry_after: Some(Duration::from_secs(5)),
            reason: FailoverReason::RateLimit,
            status: None,
        };
        let kept = override_retry_after(err, None);
        if let LlmError::Retryable { retry_after, .. } = kept {
            assert_eq!(retry_after, Some(Duration::from_secs(5)));
        } else {
            panic!("variant preserved");
        }
    }

    #[test]
    fn override_retry_after_passthrough_on_fatal() {
        let err = LlmError::Fatal {
            source: anyhow::anyhow!("auth"),
            reason: FailoverReason::Auth,
            status: None,
        };
        // Fatal variants don't carry retry_after — override should be a no-op.
        let kept = override_retry_after(err, Some(Duration::from_secs(300)));
        assert!(matches!(kept, LlmError::Fatal { .. }));
    }

    // ── classify_status with retry_after in body ──

    // ── New variants: context overflow, payload too large, model not found ──

    #[test]
    fn classify_400_with_context_overflow_body() {
        // Real-ish OpenAI-style error: "This model's maximum context length is..."
        let body =
            r#"{"error":{"message":"This model's maximum context length is 200000 tokens"}}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::Anthropic);
        assert!(!err.is_retryable());
        assert_eq!(err.reason(), FailoverReason::ContextOverflow);
        assert!(err.should_compress());
    }

    #[test]
    fn classify_400_anthropic_prompt_too_long() {
        // Anthropic phrasing variant.
        let body = r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 205000 tokens > 200000 maximum"}}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::Anthropic);
        assert_eq!(err.reason(), FailoverReason::ContextOverflow);
        assert!(err.should_compress());
    }

    #[test]
    fn classify_400_generic_bad_request_is_format_not_overflow() {
        // A 400 without any context-related phrasing must NOT be misclassified —
        // compacting on a genuine format error would silently drop history.
        let err = classify_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"invalid role 'agent' in messages[0]"}}"#,
            Provider::OpenAi,
        );
        assert_eq!(err.reason(), FailoverReason::Format);
        assert!(!err.should_compress());
    }

    #[test]
    fn classify_404_with_model_body_is_model_not_found() {
        let body = r#"{"error":{"message":"The model 'gpt-6-ultra' does not exist"}}"#;
        let err = classify_status(reqwest::StatusCode::NOT_FOUND, body, Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::ModelNotFound);
        // Don't retry this slot — the model id will never resolve. But DO
        // fall back: a sibling slot running a different model can serve the
        // turn, and aborting without trying strands users whose primary
        // model slug went stale.
        assert!(err.is_fast_fail());
        assert!(err.should_fallback());
    }

    /// Spec: the `model_not_found` code decides the reason on 400, 403 and
    /// 404 alike. A 400 must not read as `Format` and a 403 must not read as
    /// `AuthPermanent`, which would skip the fallback slot.
    #[test]
    fn model_not_found_code_is_model_not_found_on_every_status() {
        let body = r#"{"error":{"code":"model_not_found","message":"no access to gpt-x"}}"#;
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
        ] {
            let err = classify_status(status, body, Provider::OpenAi);
            assert_eq!(err.reason(), FailoverReason::ModelNotFound, "{status}");
            assert!(err.is_fast_fail(), "{status}");
            assert!(err.should_fallback(), "{status}");
            assert_eq!(
                classify_error_text(&err.to_string()),
                Some(FailoverReason::ModelNotFound),
                "{status}"
            );
        }
    }

    /// Spec: a different structured code keeps the status's own reason, so
    /// prose that only names a model does not become `ModelNotFound`.
    #[test]
    fn other_codes_keep_their_status_reason() {
        let body = r#"{"error":{"code":"invalid_value","message":"model_not_found is not a valid field"}}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::Format);
        let err = classify_status(reqwest::StatusCode::FORBIDDEN, body, Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::AuthPermanent);
        // The rendered error keeps its marker's reason too.
        assert_eq!(
            classify_error_text(&err.to_string()),
            Some(FailoverReason::AuthPermanent)
        );
    }

    /// Spec: a stream `error` frame with no status and the code ends the
    /// turn as `ModelNotFound`, not as a retryable `Unknown`.
    #[test]
    fn stream_error_frame_with_model_not_found_code_is_fatal() {
        let frame = r#"{"error":{"code":"model_not_found","message":"The requested model does not exist."}}"#;
        let err = classify_stream_error_frame(frame, "openai");
        assert!(matches!(err, LlmError::Fatal { .. }), "{err:?}");
        assert_eq!(err.reason(), FailoverReason::ModelNotFound);
    }

    #[test]
    fn classify_404_image_input_is_image_unsupported() {
        // Verbatim OpenRouter body for a screenshot sent to a text-only model.
        // Misclassifying this aborts the turn (and every later turn, since the
        // image stays in the history) instead of re-sending without pixels.
        let body =
            r#"{"error":{"message":"No endpoints found that support image input","code":404}}"#;
        let err = classify_status(reqwest::StatusCode::NOT_FOUND, body, Provider::OpenRouter);
        assert_eq!(err.reason(), FailoverReason::ImageUnsupported);
        // Same slot, same payload → same answer. The client's image-strip
        // retry is the recovery, not a plain retry.
        assert!(err.is_fast_fail());
        // Round-trips through the text classifier the UI and agent loop use.
        assert_eq!(
            classify_error_text(&err.to_string()),
            Some(FailoverReason::ImageUnsupported)
        );
    }

    #[test]
    fn not_a_multimodal_model_is_an_image_rejection() {
        // vLLM's wording names no "support" verb, so it used to read as a
        // malformed request and wedge the turn on the same image.
        let body =
            r#"{"object":"error","message":"Qwen/Qwen3-32B is not a multimodal model","code":400}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::Custom);
        assert_eq!(err.reason(), FailoverReason::ImageUnsupported);
    }

    #[test]
    fn image_rejection_beats_model_not_found_when_the_body_says_both() {
        // The model id is fine here — only the pixels are undeliverable.
        // Reading this as ModelNotFound would cool a healthy slot and fail over.
        let body = r#"{"error":{"message":"The model gpt-4o-mini does not support image input"}}"#;
        let err = classify_status(reqwest::StatusCode::NOT_FOUND, body, Provider::OpenRouter);
        assert_eq!(err.reason(), FailoverReason::ImageUnsupported);

        // Same phrasing arriving as a 400 (OpenAI-compat backends) classifies
        // identically rather than as an unrecoverable Format error.
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::ImageUnsupported);
    }

    #[test]
    fn ordinary_bodies_mentioning_images_are_not_image_rejections() {
        // Half a match must not fire: stripping pixels a capable model could
        // read would silently blind it.
        for (status, body) in [
            (
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"invalid image_url: could not decode base64"}}"#,
            ),
            (
                reqwest::StatusCode::NOT_FOUND,
                r#"{"error":{"message":"No endpoints found for this model"}}"#,
            ),
            // The image is at fault, not the model. Reading these as a
            // capability verdict would blind a vision-capable model for the
            // whole process over one bad file.
            (
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"unsupported mimetype for image_url: image/tiff"}}"#,
            ),
            (
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"image_url too large: unsupported above 20MB"}}"#,
            ),
        ] {
            let err = classify_status(status, body, Provider::OpenRouter);
            assert_ne!(
                err.reason(),
                FailoverReason::ImageUnsupported,
                "body wrongly read as an image rejection: {body}"
            );
        }
    }

    #[test]
    fn classify_404_no_allowed_providers_keeps_the_key_and_falls_back() {
        // Real OpenRouter response when the account's allowed-providers filter
        // excludes every upstream that serves the model. The body mentions
        // "model" too — verify the more specific branch wins and the surfaced
        // message points the user at provider preferences.
        let body = r#"{"error":{"message":"No allowed providers are available for the selected model.","code":404,"metadata":{"available_providers":["fireworks","together","minimax"]}}}"#;
        let err = classify_status(reqwest::StatusCode::NOT_FOUND, body, Provider::OpenRouter);
        // The account's routing rules are the cause. The key is valid, and a
        // slot with another model can serve the turn.
        assert_eq!(err.reason(), FailoverReason::ModelNotFound);
        assert!(err.is_fast_fail());
        assert!(err.should_fallback());
        assert!(!err.should_rotate_credential());
        let rendered = err.to_string();
        assert!(
            rendered.contains("no allowed providers"),
            "expected user-facing message, got: {rendered}"
        );
        assert!(
            rendered.contains("openrouter.ai/settings/preferences"),
            "expected preferences link, got: {rendered}"
        );
    }

    #[test]
    fn classify_404_without_model_body_is_unknown() {
        // Generic routing 404 — not model-specific, don't fast-fail.
        let err = classify_status(
            reqwest::StatusCode::NOT_FOUND,
            "not found",
            Provider::OpenAi,
        );
        assert_eq!(err.reason(), FailoverReason::Unknown);
    }

    #[test]
    fn classify_413_is_payload_too_large() {
        let err = classify_status(reqwest::StatusCode::PAYLOAD_TOO_LARGE, "", Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::PayloadTooLarge);
        assert!(err.is_fast_fail());
    }

    // ── Recovery-hint invariants ──
    //
    // should_compress() must be true for ContextOverflow only. Reactive
    // compaction is destructive to history, so any drift here silently drops
    // messages on errors that aren't really about context length.
    #[test]
    fn should_compress_only_for_context_overflow() {
        for reason in ALL_REASONS {
            let err = LlmError::Fatal {
                source: anyhow::anyhow!("test"),
                reason: *reason,
                status: None,
            };
            let expected = *reason == FailoverReason::ContextOverflow;
            assert_eq!(
                err.should_compress(),
                expected,
                "should_compress for {reason:?}"
            );
        }
    }

    #[test]
    fn should_rotate_credential_skips_auth_permanent() {
        // Auth (401) rotates; AuthPermanent (403) must NOT — the whole
        // account is denied, rotating keys burns them pointlessly.
        let auth = LlmError::Fatal {
            source: anyhow::anyhow!("401"),
            reason: FailoverReason::Auth,
            status: None,
        };
        let perm = LlmError::Fatal {
            source: anyhow::anyhow!("403"),
            reason: FailoverReason::AuthPermanent,
            status: None,
        };
        assert!(auth.should_rotate_credential());
        assert!(!perm.should_rotate_credential());
    }

    #[test]
    fn should_fallback_skips_only_auth_permanent() {
        // ModelNotFound must fall back: the failure is slot-specific, and a
        // sibling (provider, model) slot can serve the turn. Only a denied
        // account (AuthPermanent) makes the whole chain pointless.
        for reason in ALL_REASONS {
            let err = LlmError::Fatal {
                source: anyhow::anyhow!("test"),
                reason: *reason,
                status: None,
            };
            let expected = !matches!(reason, FailoverReason::AuthPermanent);
            assert_eq!(
                err.should_fallback(),
                expected,
                "should_fallback for {reason:?}"
            );
        }
    }

    // ── classify_error_text ──

    #[test]
    fn classify_error_text_recognizes_classifier_marker() {
        // Match the format produced by `classify_status` for 400s.
        let msg = "anthropic returned 400 (context overflow): prompt too long";
        assert_eq!(
            classify_error_text(msg),
            Some(FailoverReason::ContextOverflow)
        );
    }

    #[test]
    fn classify_error_text_recognizes_raw_provider_phrases() {
        // Bypass the classifier marker — raw phrase (e.g., from a transport
        // adapter that didn't go through classify_status).
        assert_eq!(
            classify_error_text("this model's maximum context length is 200k tokens"),
            Some(FailoverReason::ContextOverflow)
        );
        assert_eq!(
            classify_error_text("prompt is too long: 205k > 200k"),
            Some(FailoverReason::ContextOverflow)
        );
    }

    #[test]
    fn classify_error_text_recognizes_other_markers() {
        assert_eq!(
            classify_error_text("openai returned 404 (model not found): gpt-6"),
            Some(FailoverReason::ModelNotFound)
        );
        assert_eq!(
            classify_error_text("openai returned 413 (payload too large): "),
            Some(FailoverReason::PayloadTooLarge)
        );
        assert_eq!(
            classify_error_text("anthropic returned 403 (auth permanent): "),
            Some(FailoverReason::AuthPermanent)
        );
    }

    #[test]
    fn byte_cap_bodies_are_payload_too_large_whatever_the_status() {
        let too_large = [
            "gateway returned 400: request body too large, must be less than 20MB",
            "proxy returned 400: Request size exceeds the limit",
            "returned 400: Payload exceeded the maximum allowed size",
            "Request Entity Too Large",
        ];
        for body in too_large {
            assert_eq!(
                classify_error_text(body),
                Some(FailoverReason::PayloadTooLarge),
                "{body}"
            );
        }
        let not_a_size_cap = [
            // One field is too long, not the request.
            "returned 400: 'name' is too long, string exceeds maxLength 64",
            // A throttle that happens to mention size.
            "429 rate limit: request size exceeds your tokens per min quota",
            "invalid payload: missing field `model`",
        ];
        for body in not_a_size_cap {
            assert_ne!(
                classify_error_text(body),
                Some(FailoverReason::PayloadTooLarge),
                "{body}"
            );
        }
    }

    // ── classify_error_text: extended taxonomy (auth / billing / rate_limit /
    //    overloaded / timeout). One table per direction so a missing needle
    //    or a misordered branch fails a concrete row instead of a generic
    //    "didn't classify" assertion.

    /// Real provider phrases that MUST classify. Each entry is the kind of
    /// string that can land in a `StreamEvent::Error(_)` body or a logged
    /// anyhow chain — none of these are synthesized for the test. If a
    /// real provider rolls out a phrasing not covered here, this is the
    /// table to add a row to.
    const POSITIVE_CASES: &[(&str, FailoverReason)] = &[
        // Auth: classifier marker + raw phrases providers actually emit.
        (
            "openai returned 401 (auth error): bad key",
            FailoverReason::Auth,
        ),
        ("Invalid API key provided", FailoverReason::Auth),
        (
            "authentication_error: x-api-key header is invalid",
            FailoverReason::Auth,
        ),
        // AuthPermanent: 403 outranks 401 — listed first so the table also
        // exercises the precedence rule, not just the needle.
        (
            "anthropic returned 403 (auth permanent): account disabled",
            FailoverReason::AuthPermanent,
        ),
        (
            "permission_error: organization does not have access to model",
            FailoverReason::AuthPermanent,
        ),
        // Billing: includes provider-marker and raw OpenAI-style phrasing.
        (
            "openrouter returned 402 (billing error): insufficient_quota",
            FailoverReason::Billing,
        ),
        (
            "You exceeded your current quota, please check your plan",
            FailoverReason::Billing,
        ),
        ("HTTP 402 Payment Required", FailoverReason::Billing),
        // RateLimit: classifier marker + raw 429 phrasing + the Anthropic
        // structured-error name. The TPM-mention case is the disambiguation
        // guard — it must beat the OVERFLOW_NEEDLES "tokens" overlap.
        (
            "openai returned 429 (rate limited): too many requests",
            FailoverReason::RateLimit,
        ),
        ("HTTP 429 Too Many Requests", FailoverReason::RateLimit),
        (
            "rate_limit_error: 5000 input tokens per minute exceeded",
            FailoverReason::RateLimit,
        ),
        // Throttle bodies that embed token/size wording must stay RateLimit:
        // the Bedrock/proxy "Throttling error" prefix and OpenAI's
        // abbreviated per-minute window both previously fell into the
        // overflow needles and compacted a healthy session on every 429.
        (
            "Throttling error: Too many tokens, please wait before trying again.",
            FailoverReason::RateLimit,
        ),
        (
            "Request too large for gpt-4o in organization org-123 on tokens per min (TPM): Limit 30000, Requested 40000",
            FailoverReason::RateLimit,
        ),
        (
            "rate limit reached on requests per min (RPM): Limit 500",
            FailoverReason::RateLimit,
        ),
        // Overloaded: server-side 5xx, both classifier-marker-shaped and
        // the SSE `overloaded_error` structured-error name.
        (
            "anthropic stream error (overloaded_error): Overloaded",
            FailoverReason::Overloaded,
        ),
        ("HTTP 502 Bad Gateway", FailoverReason::Overloaded),
        ("internal server error", FailoverReason::Overloaded),
        // Timeout: network failures collapse into Timeout because the
        // failover layer retries+falls-back identically for both. Each row
        // pins a distinct phrasing path.
        ("connection reset by peer", FailoverReason::Timeout),
        ("request timed out after 30000ms", FailoverReason::Timeout),
        ("deadline exceeded", FailoverReason::Timeout),
        // Stall-detector kill texts (SSE watchdog + Bedrock loop) — the
        // stale-stream circuit breaker keys its strikes off this
        // classification, so these rows pin its primary trigger.
        ("No data received for 90s", FailoverReason::Timeout),
        (
            "No Bedrock stream data received for 120s",
            FailoverReason::Timeout,
        ),
        (
            "DNS lookup failed for api.openai.com",
            FailoverReason::Timeout,
        ),
        // ContextOverflow: raw provider phrasing variants.
        (
            "This model's maximum context length is 200000 tokens",
            FailoverReason::ContextOverflow,
        ),
        (
            "prompt is too long: 205000 tokens > 200000 maximum",
            FailoverReason::ContextOverflow,
        ),
        (
            "Input length 131393 exceeds the maximum allowed input length of 131040 tokens.",
            FailoverReason::ContextOverflow,
        ),
        // Structured 413-style types re-wrapped as plain text by proxies:
        // no status survives, so the string path must route them to the
        // compaction recovery itself.
        (
            "error type request_too_large returned by upstream",
            FailoverReason::ContextOverflow,
        ),
        (
            "Request exceeds the maximum size allowed by the provider",
            FailoverReason::ContextOverflow,
        ),
        // Account exhaustion delivered on a 429: the status says "rate
        // limit" but the `code` says the money is gone. Cooling the key and
        // retrying would spin until the operator noticed on their own.
        (
            r#"openai returned 429: {"error":{"message":"Your credit balance is too low","code":"credit_balance_exhausted"}}"#,
            FailoverReason::Billing,
        ),
        (
            r#"HTTP 429 {"error":{"code":"organization_spend_limit_exceeded","message":"Organization spend limit reached"}}"#,
            FailoverReason::Billing,
        ),
        (
            r#"HTTP 429 {"error":{"code":"project_spend_limit_exceeded","message":"Project spend limit reached"}}"#,
            FailoverReason::Billing,
        ),
        (
            r#"HTTP 429 {"error":{"code":"organization_usage_limit_exceeded"}}"#,
            FailoverReason::Billing,
        ),
        (
            r#"HTTP 429 {"error":{"type":"billing_hard_limit_reached"}}"#,
            FailoverReason::Billing,
        ),
        ("Project spend limit exceeded", FailoverReason::Billing),
        // A 503 back-off code is a throttle, not an outage.
        (
            r#"HTTP 503 {"error":{"code":"slow_down"}}"#,
            FailoverReason::RateLimit,
        ),
        // The same status with a genuine window code stays a rate limit.
        (
            r#"HTTP 429 {"error":{"code":"rate_limit_exceeded","message":"Rate limit reached for gpt-5 on tokens per min (TPM)"}}"#,
            FailoverReason::RateLimit,
        ),
    ];

    /// Strings that MUST NOT classify. Regression net against an overly-eager
    /// needle: substring traps ("5000" matching "500"), false-positive verbs
    /// ("connected" / "cached"), and empty input.
    const NEGATIVE_CASES: &[&str] = &[
        "Hello world",
        "processed 5000 items",
        "connected on port 4290",
        "successfully cached prompt",
        "",
    ];

    #[test]
    fn classify_error_text_positive_table() {
        for (input, expected) in POSITIVE_CASES {
            assert_eq!(
                classify_error_text(input),
                Some(*expected),
                "input={input:?}",
            );
        }
    }

    #[test]
    fn classify_error_text_negative_table() {
        for input in NEGATIVE_CASES {
            assert_eq!(
                classify_error_text(input),
                None,
                "expected None for input={input:?}",
            );
        }
    }

    #[test]
    fn classify_error_text_recovery_hints_match_reason() {
        // Each FailoverReason flips a specific set of recovery hints
        // (`should_compress`, `should_rotate_credential`, `should_fallback`,
        // `is_fast_fail`). Spec-pin those for every category the agent layer
        // actually keys on. If the LlmError variant or hint logic changes,
        // this fails on the actual behavior, not the enum tag.
        for (input, reason) in POSITIVE_CASES {
            let err = match reason {
                FailoverReason::Auth
                | FailoverReason::AuthPermanent
                | FailoverReason::Billing
                | FailoverReason::ContextOverflow
                | FailoverReason::PayloadTooLarge
                | FailoverReason::ModelNotFound
                | FailoverReason::Format => LlmError::Fatal {
                    source: anyhow::anyhow!("{input}"),
                    reason: *reason,
                    status: None,
                },
                _ => LlmError::Retryable {
                    source: anyhow::anyhow!("{input}"),
                    retry_after: None,
                    reason: *reason,
                    status: None,
                },
            };
            // Compaction only fires for ContextOverflow.
            assert_eq!(
                err.should_compress(),
                *reason == FailoverReason::ContextOverflow,
                "should_compress for {reason:?} on input={input:?}",
            );
            // Credential rotation only for transient-auth / rate-limit.
            let rotate_expected =
                matches!(reason, FailoverReason::Auth | FailoverReason::RateLimit);
            assert_eq!(
                err.should_rotate_credential(),
                rotate_expected,
                "should_rotate_credential for {reason:?} on input={input:?}",
            );
            // Fast-fail only for the user-fixable / structurally-broken cases.
            let fast_fail_expected = matches!(
                reason,
                FailoverReason::ModelNotFound
                    | FailoverReason::AuthPermanent
                    | FailoverReason::PayloadTooLarge
            );
            assert_eq!(
                err.is_fast_fail(),
                fast_fail_expected,
                "is_fast_fail for {reason:?} on input={input:?}",
            );
        }
    }

    #[test]
    fn classify_error_text_tpm_rate_limit_beats_context_overflow() {
        // Anthropic 429s include "rate_limit_error" and a per-minute token
        // count, and the OVERFLOW_NEEDLES set contains "tokens" via
        // "too many tokens". The TPM mention must keep this as RateLimit;
        // mis-classifying as ContextOverflow would silently trigger
        // history compaction on a transient throttle.
        assert_eq!(
            classify_error_text("rate_limit_error: 200000 tokens per minute exceeded"),
            Some(FailoverReason::RateLimit),
        );
        assert_eq!(
            classify_error_text("rate limit reached. Limit: 100000 requests per minute"),
            Some(FailoverReason::RateLimit),
        );
    }

    #[test]
    fn classify_error_text_context_overflow_with_429_substring_still_overflow() {
        // The opposite direction: an explicit context-length message that
        // happens to mention a 429 code (e.g. a logged proxy hop) must
        // remain ContextOverflow — compacting is the recovery, not retry.
        assert_eq!(
            classify_error_text(
                "this model's maximum context length is 200000 tokens (provider returned 429)"
            ),
            Some(FailoverReason::ContextOverflow),
        );
    }

    #[test]
    fn classify_error_text_auth_permanent_outranks_auth() {
        // 403 markers must win over 401 markers when both happen to appear.
        assert_eq!(
            classify_error_text(
                "anthropic returned 403 (auth permanent): also mentions 401 in the metadata"
            ),
            Some(FailoverReason::AuthPermanent),
        );
    }

    // ── classify_anthropic_stream_error ──

    /// Every Anthropic SSE error.type value we know about plus the
    /// invalid_request_error split. The bug this method fixes was: every
    /// stream error landed as Overloaded, so an auth-during-stream burned
    /// the retry budget. Each row here is a regression on that.
    const ANTHROPIC_STREAM_CASES: &[(&str, &str, FailoverReason)] = &[
        ("overloaded_error", "Overloaded", FailoverReason::Overloaded),
        ("api_error", "internal error", FailoverReason::Overloaded),
        (
            "rate_limit_error",
            "too many requests",
            FailoverReason::RateLimit,
        ),
        (
            "authentication_error",
            "invalid x-api-key",
            FailoverReason::Auth,
        ),
        (
            "permission_error",
            "org disabled",
            FailoverReason::AuthPermanent,
        ),
        (
            "not_found_error",
            "model not found",
            FailoverReason::ModelNotFound,
        ),
        ("timeout_error", "took too long", FailoverReason::Timeout),
        (
            "request_too_large",
            "100MB body",
            FailoverReason::PayloadTooLarge,
        ),
        // invalid_request_error → ContextOverflow ONLY when the message
        // names a context-length issue; otherwise Format.
        (
            "invalid_request_error",
            "prompt is too long: 205k > 200k",
            FailoverReason::ContextOverflow,
        ),
        (
            "invalid_request_error",
            "messages: at least one message is required",
            FailoverReason::Format,
        ),
    ];

    #[test]
    fn classify_anthropic_stream_error_table() {
        for (err_type, err_msg, expected) in ANTHROPIC_STREAM_CASES {
            assert_eq!(
                classify_anthropic_stream_error(err_type, err_msg),
                *expected,
                "type={err_type:?} msg={err_msg:?}",
            );
        }
    }

    #[test]
    fn classify_anthropic_stream_error_unknown_type_with_overflow_message_falls_through() {
        // A future Anthropic error.type we don't recognize should still
        // classify usefully from the message body — that's the
        // classify_error_text fallback. A context-overflow phrase must
        // surface as ContextOverflow, not Unknown.
        assert_eq!(
            classify_anthropic_stream_error(
                "future_unknown_error",
                "this model's maximum context length is 200000 tokens"
            ),
            FailoverReason::ContextOverflow,
        );
    }

    #[test]
    fn classify_anthropic_stream_error_unknown_type_with_opaque_message_is_unknown() {
        // The original bug: an unrecognized stream error was forced to
        // Overloaded. Now it must surface as Unknown so the failover layer
        // doesn't retry forever on something that isn't actually transient.
        assert_eq!(
            classify_anthropic_stream_error("future_unknown_error", "something happened"),
            FailoverReason::Unknown,
        );
    }

    /// Every variant of `FailoverReason`. Listed explicitly rather than derived
    /// so adding a new variant forces an update here and in the recovery-hint
    /// tests above — that's the compile-time guard this const provides.
    const ALL_REASONS: &[FailoverReason] = &[
        FailoverReason::Auth,
        FailoverReason::AuthPermanent,
        FailoverReason::Billing,
        FailoverReason::RateLimit,
        FailoverReason::Overloaded,
        FailoverReason::Timeout,
        FailoverReason::ConnectionLost,
        FailoverReason::Format,
        FailoverReason::ContextOverflow,
        FailoverReason::PayloadTooLarge,
        FailoverReason::ModelNotFound,
        FailoverReason::Unknown,
    ];

    // ── Body redaction & truncation ──

    #[test]
    fn classify_redacts_anthropic_key_in_body() {
        // Provider 401 echoing back the key Borg sent. Must not survive into the
        // error chain (which is logged at WARN by agent and gateway).
        let leaked = "sk-ant-api03-aBcDeFgHiJkLmNoPqRsTuVwXyZ012345678ZZZ";
        let body = format!(r#"{{"error":{{"message":"invalid key {leaked}"}}}}"#);
        let err = classify_status(
            reqwest::StatusCode::UNAUTHORIZED,
            &body,
            Provider::Anthropic,
        );
        let rendered = err.to_string();
        assert!(
            !rendered.contains(leaked),
            "raw key leaked into error: {rendered}"
        );
        assert!(
            rendered.contains("[REDACTED"),
            "expected redaction marker, got: {rendered}"
        );
    }

    #[test]
    fn classify_redacts_credential_assignment_in_body() {
        // KEY=value style env-leaking response. capture_only pattern keeps the
        // variable name visible but masks the value.
        let body =
            "OPENAI_API_KEY=sk-1234567890abcdef1234567890abcdef1234567890abcdef returned an error";
        let err = classify_status(reqwest::StatusCode::BAD_GATEWAY, body, Provider::OpenAi);
        let rendered = err.to_string();
        assert!(
            !rendered.contains("sk-1234567890abcdef"),
            "key leaked: {rendered}"
        );
        assert!(rendered.contains("[REDACTED"), "no marker: {rendered}");
    }

    #[test]
    fn classify_truncates_oversized_body() {
        // Bodies above ERROR_BODY_MAX_LEN must be truncated to keep daemon.log
        // bounded under provider chattiness.
        let body = "x".repeat(ERROR_BODY_MAX_LEN * 4);
        let err = classify_status(
            reqwest::StatusCode::BAD_GATEWAY,
            &body,
            Provider::OpenRouter,
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains("…[truncated]"),
            "expected truncation: len={}",
            rendered.len()
        );
        // Total rendered string includes the prefix ("openrouter returned …: ");
        // the body portion alone is what we're capping.
        assert!(
            rendered.len() < body.len(),
            "body not truncated: {}",
            rendered.len()
        );
    }

    #[test]
    fn classify_429_extracts_retry_after() {
        let body = r#"{"error":{"retry_after":10.0}}"#;
        let err = classify_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            body,
            Provider::OpenRouter,
        );
        assert!(err.is_retryable());
        if let LlmError::Retryable { retry_after, .. } = err {
            assert_eq!(retry_after, Some(Duration::from_secs(10)));
        } else {
            panic!("expected Retryable");
        }
    }

    // ── parse_retry_hint_from_body ──

    #[test]
    fn retry_hint_empty_body_is_none() {
        assert!(parse_retry_hint_from_body("").is_none());
    }

    #[test]
    fn retry_hint_iso8601_resets_at() {
        let future = chrono::Utc::now() + chrono::Duration::seconds(300);
        let body = format!(r#"{{"resets_at":"{}"}}"#, future.to_rfc3339());
        let d = parse_retry_hint_from_body(&body).expect("should parse");
        assert!(
            d.as_secs() >= 298 && d.as_secs() <= 301,
            "got {}",
            d.as_secs()
        );
    }

    #[test]
    fn retry_hint_epoch_seconds() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let body = format!(r#"{{"resets_at":{}}}"#, now + 120);
        let d = parse_retry_hint_from_body(&body).expect("should parse");
        assert!(d.as_secs() >= 118 && d.as_secs() <= 121);
    }

    #[test]
    fn retry_hint_epoch_millis_autodetected() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let body = format!(r#"{{"resets_at":{}}}"#, now_ms + 60_000);
        let d = parse_retry_hint_from_body(&body).expect("should parse");
        assert!(d.as_secs() >= 58 && d.as_secs() <= 61);
    }

    #[test]
    fn retry_hint_quota_reset_delay_ms() {
        let body = r#"{"error":{"message":"quotaResetDelay: 2500ms"}}"#;
        let d = parse_retry_hint_from_body(body).expect("should parse");
        // clamp_retry enforces a 1s floor.
        assert!(d.as_secs() >= 1);
    }

    #[test]
    fn retry_hint_quota_reset_delay_seconds() {
        let body = r#"{"error":{"message":"quotaResetDelay: 30s"}}"#;
        let d = parse_retry_hint_from_body(body).expect("should parse");
        assert_eq!(d.as_secs(), 30);
    }

    #[test]
    fn retry_hint_try_again_in_minutes() {
        let body = r#"{"error":{"message":"please try again in 5 minutes"}}"#;
        let d = parse_retry_hint_from_body(body).expect("should parse");
        assert_eq!(d.as_secs(), 300);
    }

    #[test]
    fn retry_hint_retry_after_seconds() {
        let body = r#"{"error":{"message":"please retry after 45 seconds"}}"#;
        let d = parse_retry_hint_from_body(body).expect("should parse");
        assert_eq!(d.as_secs(), 45);
    }

    #[test]
    fn retry_hint_past_timestamp_is_none() {
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let body = format!(r#"{{"resets_at":"{}"}}"#, past.to_rfc3339());
        assert!(parse_retry_hint_from_body(&body).is_none());
    }

    #[test]
    fn retry_hint_clamps_to_24h() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // 5 days in the future — must clamp to 24h.
        let body = format!(r#"{{"resets_at":{}}}"#, now + 5 * 86_400);
        let d = parse_retry_hint_from_body(&body).expect("should parse");
        assert_eq!(d.as_secs(), 24 * 60 * 60);
    }

    #[test]
    fn retry_hint_malformed_json_no_panic() {
        // Body is not JSON but contains a free-form hint.
        let d = parse_retry_hint_from_body("not json, try again in 30 seconds");
        assert_eq!(d, Some(Duration::from_secs(30)));
    }

    #[test]
    fn retry_hint_openrouter_wrapped() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let inner = format!(r#"{{"error":{{"resets_at":{}}}}}"#, now + 90);
        let body = format!(
            r#"{{"error":{{"message":"upstream","metadata":{{"raw":{}}}}}}}"#,
            serde_json::to_string(&inner).unwrap()
        );
        let d = parse_retry_hint_from_body(&body).expect("should parse");
        assert!(d.as_secs() >= 88 && d.as_secs() <= 92);
    }

    // ── classify_402 ──

    #[test]
    fn classify_402_usage_limit_transient_is_rate_limit() {
        assert_eq!(
            classify_402("usage limit reached, try again in 5 minutes"),
            FailoverReason::RateLimit
        );
    }

    #[test]
    fn classify_402_credit_exhausted_is_billing() {
        assert_eq!(
            classify_402("credit balance exhausted"),
            FailoverReason::Billing
        );
    }

    #[test]
    fn classify_402_plain_payment_required_is_billing() {
        assert_eq!(classify_402("payment required"), FailoverReason::Billing);
    }

    #[test]
    fn classify_402_quota_resets_in_is_rate_limit() {
        assert_eq!(
            classify_402("quota exceeded; resets at 2026-05-12"),
            FailoverReason::RateLimit
        );
    }

    #[test]
    fn classify_status_402_with_transient_phrasing_is_retryable() {
        let body = r#"{"error":{"message":"usage limit reached, try again in 60 seconds"}}"#;
        let err = classify_status(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            body,
            Provider::OpenRouter,
        );
        assert!(err.is_retryable(), "transient 402 should be retryable");
        assert_eq!(err.reason(), FailoverReason::RateLimit);
    }

    // ── Malformed tool-call arguments ──

    #[test]
    fn malformed_tool_call_400_is_fatal_and_does_not_fall_back() {
        // The model's own tool-call arguments failed the provider's parse.
        // The turn is byte-identical on every fallback slot, so walking the
        // chain (or retrying this slot) only multiplies the same 400.
        let cases: &[(&str, Provider, &str)] = &[
            (
                "openai function.arguments",
                Provider::OpenAi,
                r#"{"error":{"message":"Invalid parameter: 'tool_calls[0].function.arguments' must be a valid JSON string.","type":"invalid_request_error","param":"tool_calls[0].function.arguments"}}"#,
            ),
            (
                "anthropic tool_use.input",
                Provider::Anthropic,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0.tool_use.input: Input should be a valid dictionary"}}"#,
            ),
            (
                "relay prose",
                Provider::OpenRouter,
                r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"Invalid tool call arguments: failed to parse JSON"}}}"#,
            ),
            (
                "malformed spelling",
                Provider::Groq,
                r#"{"error":{"message":"tool call arguments are malformed: unexpected end of JSON input"}}"#,
            ),
            (
                "function_call not valid json",
                Provider::Custom,
                r#"{"error":{"message":"function_call arguments not valid JSON"}}"#,
            ),
        ];
        for (name, provider, body) in cases {
            let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, *provider);
            assert_eq!(
                err.reason(),
                FailoverReason::MalformedToolCall,
                "{name}: reason"
            );
            assert!(!err.should_fallback(), "{name}: must not walk the chain");
            assert!(!err.is_retryable(), "{name}: must not retry this slot");
            assert!(err.is_fast_fail(), "{name}: fast-fail");
            assert!(!err.should_compress(), "{name}: not an overflow");
            assert!(
                err.to_string().contains("(malformed tool call)"),
                "{name}: marker must round-trip through classify_error_text: {err}"
            );
            assert_eq!(
                classify_error_text(&err.to_string()),
                Some(FailoverReason::MalformedToolCall),
                "{name}: opaque-string path"
            );
        }
    }

    #[test]
    fn generic_and_unrelated_400s_keep_failing_over() {
        // Bodies that mention tools without blaming the arguments, or blame
        // arguments without naming a tool call, are ordinary `Format`
        // rejections: a sibling slot may well accept the request.
        let cases: &[(&str, &str)] = &[
            (
                "generic invalid request",
                r#"{"error":{"message":"Invalid request: messages must be a non-empty array","type":"invalid_request_error"}}"#,
            ),
            (
                "tool sequencing, not arguments",
                r#"{"error":{"message":"tool_use ids were found without tool_result blocks immediately after"}}"#,
            ),
            (
                "tool schema, not a call",
                r#"{"error":{"message":"Invalid schema for function 'foo': 'tools[0].function.parameters' is not valid"}}"#,
            ),
            (
                "arguments without a tool call",
                r#"{"error":{"message":"invalid argument: temperature must be between 0 and 2"}}"#,
            ),
        ];
        for (name, body) in cases {
            let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
            assert_eq!(err.reason(), FailoverReason::Format, "{name}: reason");
            assert!(
                err.should_fallback(),
                "{name}: a generic 400 still fails over"
            );
        }
    }

    #[test]
    fn malformed_tool_call_beats_overflow_wording_in_the_same_body() {
        // A validation message can mention tokens; the argument failure is
        // the actionable cause and must not trigger reactive compaction.
        let body = r#"{"error":{"message":"tool_calls[0].function.arguments is not valid JSON (exceeds the maximum nesting depth)"}}"#;
        let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, Provider::OpenAi);
        assert_eq!(err.reason(), FailoverReason::MalformedToolCall);
        assert!(!err.should_compress());
    }

    #[test]
    fn anthropic_stream_invalid_request_with_bad_tool_input_is_malformed_tool_call() {
        assert_eq!(
            classify_anthropic_stream_error(
                "invalid_request_error",
                "messages.3.content.0.tool_use.input: Input should be a valid dictionary"
            ),
            FailoverReason::MalformedToolCall
        );
        // The overflow branch is still reachable for ordinary prompt-length
        // messages on the same error type.
        assert_eq!(
            classify_anthropic_stream_error(
                "invalid_request_error",
                "prompt is too long: 210000 tokens > 200000 maximum"
            ),
            FailoverReason::ContextOverflow
        );
    }

    /// Wordings for a wrong key that arrive as a 400. As `Format` the key
    /// stays in the pool and fails every later request.
    #[test]
    fn a_wrong_key_sent_as_a_400_is_an_auth_failure() {
        for (provider, body) in [
            (
                Provider::XAi,
                r#"{"code":"Client specified an invalid argument","error":"Incorrect API key provided: xa***zz. You can obtain an API key from https://console.x.ai."}"#,
            ),
            (
                Provider::Gemini,
                r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#,
            ),
            // The message alone says nothing; the reason code does.
            (
                Provider::Gemini,
                r#"{"error":{"code":400,"message":"Bad Request","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com"}]}}"#,
            ),
            (
                Provider::Custom,
                r#"{"error":{"message":"No api key passed in.","type":"auth_error","code":"400"}}"#,
            ),
        ] {
            let err = classify_status(reqwest::StatusCode::BAD_REQUEST, body, provider);
            assert_eq!(err.reason(), FailoverReason::Auth, "{body}");
            assert!(err.should_rotate_credential(), "{body}");
            assert!(!err.is_retryable(), "{body}");
        }
        // A 400 about a parameter is still a bad request.
        let err = classify_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"temperature must be between 0 and 2"}}"#,
            Provider::XAi,
        );
        assert_eq!(err.reason(), FailoverReason::Format);
        // A router relays the refusal of the provider behind it. The key
        // this request carried is the router's, and it is fine.
        let err = classify_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"code":400,"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"API key not valid. Please pass a valid API key.\",\"status\":\"INVALID_ARGUMENT\"}}","provider_name":"Google"}}}"#,
            Provider::OpenRouter,
        );
        assert_eq!(err.reason(), FailoverReason::Format);
        assert!(!err.should_rotate_credential());
    }

    /// Overflow wordings that name the input length without any of the usual
    /// "context" or "token limit" phrases. Each must lead to compaction; the
    /// parameter errors that share their frame must not.
    #[test]
    fn input_length_wordings_are_context_overflow() {
        let cases = [
            (
                400,
                "requested input length 135000 exceeds maximum input length 131072",
                FailoverReason::ContextOverflow,
            ),
            (
                400,
                "Range of input length should be [1, 129024]",
                FailoverReason::ContextOverflow,
            ),
            (
                400,
                "Range of top_p should be (0.0, 1.0]",
                FailoverReason::Format,
            ),
            (
                400,
                "length of prompt_tokens (51353) must be less than max_seq_len (32768)",
                FailoverReason::ContextOverflow,
            ),
            (
                422,
                "Input validation error: `inputs` tokens + `max_new_tokens` must be <= 4096. Given: 5000 `inputs` tokens and 512 `max_new_tokens`",
                FailoverReason::ContextOverflow,
            ),
            (
                422,
                "Input validation error: `inputs` must have less than 512 tokens. Given: 800",
                FailoverReason::ContextOverflow,
            ),
            (
                422,
                "Input validation error: `temperature` must be strictly positive",
                FailoverReason::Unknown,
            ),
        ];
        for (status, message, expected) in cases {
            let body = serde_json::json!({ "error": { "message": message } }).to_string();
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let err = classify_status(status, &body, Provider::Custom);
            assert_eq!(err.reason(), expected, "{status} {message}");
            assert_eq!(
                err.should_compress(),
                expected == FailoverReason::ContextOverflow,
                "{status} {message}"
            );
        }
    }

    /// Reset windows as providers write them, and text that only looks like
    /// one. A wrong reading here turns a refusal into a wait.
    #[test]
    fn reset_hints_are_read_from_fields_and_from_prose_that_names_a_wait() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let at = |body: String| parse_retry_hint_from_body(&body).map(|d| d.as_secs());

        // An instant beside the error type, as usage-limit bodies send it.
        let secs = at(format!(
            r#"{{"error":{{"type":"usage_limit_reached","resets_at":{}}}}}"#,
            now + 120
        ))
        .expect("error.resets_at");
        assert!((118..=121).contains(&secs), "{secs}");

        for (body, expected) in [
            (r#"{"error":{"resets_in_seconds":45}}"#, Some(45)),
            (r#"{"resets_in_seconds":"30"}"#, Some(30)),
            (r#"{"resets_in_seconds":0}"#, None),
            (r#"{"resets_in_seconds":-5}"#, None),
            (r#"{"resets_in_seconds":99999999}"#, Some(24 * 60 * 60)),
            ("HTTP 403 (reset after 2m)", Some(120)),
            (
                "Usage limit reached. Resets in 4hr 5min.",
                Some(4 * 60 * 60),
            ),
            ("try again in about 20s", Some(20)),
            (
                r#"{"error":{"message":"quotaResetDelay":"2500ms"}}"#,
                Some(2),
            ),
            // The first "retry after" is prose; the second names the wait.
            (
                "Do not retry after the incident; retry after 15 seconds",
                Some(15),
            ),
            (
                "Retry after you update your billing details (request 81234).",
                None,
            ),
            ("Please try again in a few minutes. Trace 5512.", None),
            // A long window is a long wait (held at the one-day ceiling),
            // not that many seconds.
            ("Usage limit reached. Resets in 3 days.", Some(24 * 60 * 60)),
            ("Your plan resets in 1 week", Some(24 * 60 * 60)),
            ("Limit reached, reset in 1d", Some(24 * 60 * 60)),
            ("retry after 60", Some(60)),
            // A number that ends a sentence or a line stands alone.
            ("Retry after 60. Contact support.", Some(60)),
            ("try again in 20\nRequest ID 991", Some(20)),
            ("Please retry in 6m0s", Some(360)),
            ("retry after 1.5 seconds", Some(1)),
            // The first hit of a marker has no unit of time; a later one has.
            ("retry after 3 attempts fail, retry after 45s", Some(45)),
            // A number with a word that is no unit of time names no wait.
            ("Retry after 30 requests have completed.", None),
            ("Reset in 1 month.", None),
        ] {
            assert_eq!(at(body.to_string()), expected, "{body}");
        }
    }
}
