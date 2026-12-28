//! Strongly-typed MCP error surface.
//!
//! The variants here are the *only* failure shapes the registry promises to
//! the cortex adapter. The adapter maps each variant to a structured tool
//! result the LLM can reason about (`error.kind = "rate_limited" | "auth" |
//! "schema" | …`) so that failures are never silently swallowed.

use std::fmt;
use thiserror::Error;

/// All error shapes returned by the MCP crate.
#[derive(Debug, Error)]
pub enum McpError {
    /// Initial connect failed (DNS, TCP, TLS, handshake before `initialize`).
    #[error("connect failed: {0}")]
    Connect(String),

    /// `initialize` succeeded but server returned an authentication failure
    /// (401/403, or stdio process exited claiming missing credentials).
    ///
    /// Auth failures never auto-retry — the registry stops the session and
    /// surfaces a "fix credentials" warning to the operator.
    #[error("authentication failed: {0}")]
    Auth(String),

    /// Underlying transport closed unexpectedly (subprocess died, socket
    /// reset, EOF on stdio). The session supervisor reconnects with exp
    /// backoff up to a bounded number of attempts.
    #[error("transport closed: {0}")]
    TransportClosed(String),

    /// A transient HTTP status (`408`, `425`, `429`, `5xx`) seen during the
    /// streamable-HTTP handshake or a read-only `tools/list`. Safe to retry by
    /// recreating the transport — unlike `TransportClosed`, which tears the
    /// session down. Never produced for mutating `tools/call` requests.
    #[error("transient http status {status}: {msg}")]
    TransientHttp {
        /// The HTTP status code observed.
        status: u16,
        /// Server name + truncated body, for logs.
        msg: String,
    },

    /// The server no longer recognizes our streamable-HTTP session (`404`).
    ///
    /// Internal to the HTTP transport, which answers it by re-running the
    /// `initialize` handshake and retrying the request once. It reaches a
    /// caller only when there was no session to lose, which means the
    /// endpoint URL itself is wrong.
    #[error("session expired: {0}")]
    SessionExpired(String),

    /// A stdio line exceeded the transport's per-line cap. The rest of the
    /// line is discarded and the session stays up. The session fails the call
    /// waiting on it unless `head` shows the line was something else.
    #[error(
        "{server}: response exceeds max_line_bytes ({limit} bytes) and was discarded; {}",
        OVERSIZED_REPLY_HINT
    )]
    ResponseTooLarge {
        /// Server that sent the line.
        server: String,
        /// The per-line cap it exceeded, in bytes.
        limit: usize,
        /// What the line's first bytes say it was.
        head: FrameHead,
    },

    /// Tool call exceeded its per-call timeout.
    #[error("timeout after {ms}ms")]
    Timeout {
        /// Milliseconds elapsed when the timeout fired.
        ms: u64,
    },

    /// The caller stopped waiting (turn cancelled, or its reply receiver was
    /// dropped) before the response arrived. The peer was sent
    /// `notifications/cancelled` for the abandoned request.
    #[error("cancelled: {0}")]
    Cancelled(String),

    /// Per-server rate limit refused the call.
    #[error("rate limited (server={server}, retry_after_ms={retry_after_ms})")]
    RateLimited {
        /// Server name that throttled the call.
        server: String,
        /// Suggested wait before retrying.
        retry_after_ms: u64,
    },

    /// A tool's JSON schema failed the registration gauntlet (size, depth,
    /// `$ref`, property count, missing `type:object` root, …).
    ///
    /// The offending tool is not registered; other tools from the same server
    /// may still be usable.
    #[error("schema rejected for {server}/{tool}: {reason}")]
    SchemaRejected {
        /// Server the tool came from.
        server: String,
        /// Original (pre-sanitization) tool name.
        tool: String,
        /// Human-readable reason for rejection. Surfaces in `borg mcp status`.
        reason: SchemaRejectionReason,
    },

    /// Tool name collision: either with a builtin tool name, or with an
    /// already-registered MCP tool. The later registration loses.
    #[error("tool name collision: {full_name} (server={server})")]
    NameCollision {
        /// Server attempting the registration.
        server: String,
        /// The full namespaced name (`mcp_<server>_<tool>`).
        full_name: String,
    },

    /// HTTP transport refused a URL (plaintext when not allowed, loopback /
    /// RFC1918 when not allowed, non-https, etc.).
    #[error("URL refused by transport policy: {url} ({reason})")]
    UrlRefused {
        /// The refused URL.
        url: String,
        /// Why the policy refused it.
        reason: UrlRefusalReason,
    },

    /// Protocol-level error from the peer (JSON-RPC `error` field, or a
    /// malformed response we can't parse).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// I/O failure not otherwise classified.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON (de)serialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl McpError {
    /// Stable, machine-readable variant kind (snake_case) for telemetry and
    /// audit attribution. Lets failure rows carry a structured error code
    /// alongside the free-text message, so operators can aggregate failures by
    /// kind rather than grepping strings. Values are part of the audit
    /// contract — extend, don't rename.
    pub fn kind(&self) -> &'static str {
        match self {
            McpError::Connect(_) => "connect",
            McpError::Auth(_) => "auth",
            McpError::TransportClosed(_) => "transport_closed",
            McpError::TransientHttp { .. } => "transient_http",
            McpError::SessionExpired(_) => "session_expired",
            McpError::ResponseTooLarge { .. } => "response_too_large",
            McpError::Timeout { .. } => "timeout",
            McpError::Cancelled(_) => "cancelled",
            McpError::RateLimited { .. } => "rate_limited",
            McpError::SchemaRejected { .. } => "schema_rejected",
            McpError::NameCollision { .. } => "name_collision",
            McpError::UrlRefused { .. } => "url_refused",
            McpError::Protocol(_) => "protocol",
            McpError::Io(_) => "io",
            McpError::Json(_) => "json",
        }
    }

    /// Whether this error is worth retrying during a *server startup* sequence
    /// (the idempotent `initialize` followed by a read-only `tools/list`).
    /// Transient transport/HTTP failures are retryable by recreating the
    /// transport; deterministic policy / auth / schema failures are not. Only
    /// ever consulted for the startup path — a mutating `tools/call` is never
    /// auto-retried, so this must not be used to gate replay of tool calls.
    pub fn is_retryable_startup(&self) -> bool {
        // Note: a generic `TransportClosed` is deliberately NOT retryable — it
        // also covers deterministic non-success statuses (e.g. `400`) and the
        // `404` session-teardown, which must fail fast. Genuinely-transient
        // connect/timeout send failures are classified as `Connect`/`Timeout`.
        matches!(
            self,
            McpError::TransientHttp { .. }
                | McpError::Connect(_)
                | McpError::Timeout { .. }
                | McpError::Io(_)
        )
    }
}

/// Tail of every "the reply was too big" error. The model reads it: without
/// it, a refused reply looks like a call that did nothing and is safe to repeat.
pub(crate) const OVERSIZED_REPLY_HINT: &str =
    "a tool call may already have completed its action, so ask for less output instead of repeating it unchanged";

/// What the first bytes of a discarded over-cap line say it was. Read only
/// from a leading `"jsonrpc"`, `"id"` and `"method"`; anything else, such as a
/// reply that puts its `"result"` before its `"id"`, is [`FrameHead::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHead {
    /// A reply to request `id`.
    ReplyTo(u64),
    /// A notification or a server-initiated request: no reply to us.
    Message,
    /// Cannot tell.
    Unknown,
}

impl FrameHead {
    /// Whether the line was certainly not the reply to request `id`, so the
    /// call waiting on `id` should keep waiting rather than fail.
    pub fn is_not_reply_to(self, id: u64) -> bool {
        match self {
            FrameHead::ReplyTo(other) => other != id,
            FrameHead::Message => true,
            FrameHead::Unknown => false,
        }
    }
}

/// Why a tool's schema was rejected at registration time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaRejectionReason {
    /// Serialized schema exceeded the per-tool size cap.
    TooLarge {
        /// Observed serialized size in bytes.
        bytes: usize,
    },
    /// Schema root was not `{"type":"object", …}`.
    NotObjectRoot,
    /// Schema used `$ref`, which we do not resolve (external-ref attack
    /// surface).
    ContainsRef,
    /// Property count exceeded the cap.
    TooManyProperties {
        /// Number of properties observed.
        count: usize,
    },
    /// Per-server `tools.max` cap reached; no more registrations accepted
    /// from this server.
    PerServerCapReached,
    /// Global `mcp.max_tools_total` cap reached.
    GlobalCapReached,
    /// Sanitized tool name was empty (e.g. all-non-alphanumeric source name).
    EmptyName,
}

impl fmt::Display for SchemaRejectionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes } => write!(f, "schema too large ({bytes} bytes)"),
            Self::NotObjectRoot => write!(f, "schema root is not type:object"),
            Self::ContainsRef => write!(f, "schema contains $ref"),
            Self::TooManyProperties { count } => {
                write!(f, "schema declares {count} properties (cap exceeded)")
            }
            Self::PerServerCapReached => write!(f, "per-server tool cap reached"),
            Self::GlobalCapReached => write!(f, "global tool cap reached"),
            Self::EmptyName => write!(f, "sanitized name was empty"),
        }
    }
}

/// Why the HTTP transport refused a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlRefusalReason {
    /// URL used a scheme other than `https`, and `allow_plaintext_http` is
    /// disabled (the default).
    NotHttps,
    /// URL pointed at loopback or RFC1918 space, and `allow_local_network` is
    /// disabled (the default). SSRF guard.
    LocalNetworkBlocked,
    /// URL failed to parse.
    Malformed,
}

impl fmt::Display for UrlRefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotHttps => write!(f, "not https"),
            Self::LocalNetworkBlocked => write!(f, "loopback / RFC1918 blocked"),
            Self::Malformed => write!(f, "malformed url"),
        }
    }
}

/// Convenience result alias.
pub type Result<T, E = McpError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_retryable_startup_classifies_transient_vs_terminal() {
        // Transient transport/HTTP failures are safe to retry on the idempotent
        // startup path (recreate the transport and re-`initialize`).
        assert!(McpError::TransientHttp {
            status: 503,
            msg: "x".into()
        }
        .is_retryable_startup());
        assert!(McpError::Connect("dns".into()).is_retryable_startup());
        assert!(McpError::Timeout { ms: 1000 }.is_retryable_startup());

        // A generic `TransportClosed` is terminal: it also encodes deterministic
        // non-success statuses (e.g. `400`) and the `404` session teardown, so it
        // must fail fast rather than spin a doomed retry loop.
        assert!(!McpError::TransportClosed("HTTP 400".into()).is_retryable_startup());

        // Deterministic policy / auth / schema failures must NOT spin a retry
        // loop — retrying can burn an auth-lockout budget or never converge.
        assert!(!McpError::Auth("401".into()).is_retryable_startup());
        assert!(!McpError::Protocol("bad json-rpc".into()).is_retryable_startup());
        assert!(!McpError::UrlRefused {
            url: "http://x".into(),
            reason: UrlRefusalReason::NotHttps,
        }
        .is_retryable_startup());
        assert!(!McpError::RateLimited {
            server: "s".into(),
            retry_after_ms: 1000,
        }
        .is_retryable_startup());
        assert!(!McpError::NameCollision {
            server: "s".into(),
            full_name: "mcp_s_t".into(),
        }
        .is_retryable_startup());
    }

    #[test]
    fn kind_maps_every_variant_to_a_stable_audit_code() {
        // These strings are the audit contract: failure rows aggregate by them,
        // so a rename or mis-mapping is a breaking change. Cover every variant.
        let cases: &[(McpError, &str)] = &[
            (McpError::Connect("x".into()), "connect"),
            (McpError::Auth("401".into()), "auth"),
            (McpError::TransportClosed("eof".into()), "transport_closed"),
            (
                McpError::TransientHttp {
                    status: 503,
                    msg: "x".into(),
                },
                "transient_http",
            ),
            (McpError::Timeout { ms: 10 }, "timeout"),
            (McpError::Cancelled("caller gone".into()), "cancelled"),
            (
                McpError::RateLimited {
                    server: "s".into(),
                    retry_after_ms: 1,
                },
                "rate_limited",
            ),
            (
                McpError::SchemaRejected {
                    server: "s".into(),
                    tool: "t".into(),
                    reason: SchemaRejectionReason::NotObjectRoot,
                },
                "schema_rejected",
            ),
            (
                McpError::NameCollision {
                    server: "s".into(),
                    full_name: "mcp_s_t".into(),
                },
                "name_collision",
            ),
            (
                McpError::UrlRefused {
                    url: "http://x".into(),
                    reason: UrlRefusalReason::NotHttps,
                },
                "url_refused",
            ),
            (McpError::Protocol("bad".into()), "protocol"),
            (McpError::Io(std::io::Error::other("boom")), "io"),
            (
                McpError::Json(serde_json::from_str::<i32>("nope").unwrap_err()),
                "json",
            ),
        ];
        for (err, expected) in cases {
            assert_eq!(err.kind(), *expected, "kind for {err:?}");
        }
    }

    #[test]
    fn kind_survives_round_trip_through_anyhow_error() {
        // The dispatch site recovers the kind by downcasting the anyhow root the
        // session actor wraps the typed error in. If that wrapping ever flattens
        // the error to a string again, this downcast fails and the audit row
        // loses its structured `error_kind`.
        let err = anyhow::Error::new(McpError::Protocol("bad json-rpc".into()));
        let recovered = err
            .downcast_ref::<McpError>()
            .map(McpError::kind)
            .expect("typed McpError must survive as the anyhow root");
        assert_eq!(recovered, "protocol");
        // Display is preserved for the message surfaced to the LLM.
        assert_eq!(err.to_string(), "protocol error: bad json-rpc");
    }

    #[test]
    fn schema_rejection_display_includes_diagnostic_payload() {
        // The Display output is operator-facing in `borg mcp status` and
        // structured-tool-result JSON. A regression that dropped the
        // numeric byte-count or property-count would surface as a less
        // actionable "schema too large" with no number. Lock the payload.
        assert_eq!(
            SchemaRejectionReason::TooLarge { bytes: 12_345 }.to_string(),
            "schema too large (12345 bytes)"
        );
        assert_eq!(
            SchemaRejectionReason::TooManyProperties { count: 99 }.to_string(),
            "schema declares 99 properties (cap exceeded)"
        );
        assert_eq!(
            SchemaRejectionReason::NotObjectRoot.to_string(),
            "schema root is not type:object"
        );
        assert_eq!(
            SchemaRejectionReason::ContainsRef.to_string(),
            "schema contains $ref"
        );
        assert_eq!(
            SchemaRejectionReason::PerServerCapReached.to_string(),
            "per-server tool cap reached"
        );
        assert_eq!(
            SchemaRejectionReason::GlobalCapReached.to_string(),
            "global tool cap reached"
        );
        assert_eq!(
            SchemaRejectionReason::EmptyName.to_string(),
            "sanitized name was empty"
        );
    }

    #[test]
    fn url_refusal_display_distinguishes_reasons() {
        // Distinct phrasing per variant lets operators disambiguate
        // "switch to https" vs "flip allow_local_network" without reading
        // the source. Catch any reword that collapses the variants.
        assert_eq!(UrlRefusalReason::NotHttps.to_string(), "not https");
        assert_eq!(
            UrlRefusalReason::LocalNetworkBlocked.to_string(),
            "loopback / RFC1918 blocked"
        );
        assert_eq!(UrlRefusalReason::Malformed.to_string(), "malformed url");
    }

    #[test]
    fn mcp_error_display_surfaces_inner_context() {
        // Spec: every variant carries enough context that an operator
        // can act without log-grepping. The schema/URL/rate-limit/timeout
        // variants embed their structured payloads in Display; locking
        // the exact wording protects the audit log format.
        let timeout = McpError::Timeout { ms: 2_500 };
        assert_eq!(timeout.to_string(), "timeout after 2500ms");

        let rate = McpError::RateLimited {
            server: "github".into(),
            retry_after_ms: 4_000,
        };
        assert_eq!(
            rate.to_string(),
            "rate limited (server=github, retry_after_ms=4000)"
        );

        let schema = McpError::SchemaRejected {
            server: "notion".into(),
            tool: "ghost".into(),
            reason: SchemaRejectionReason::ContainsRef,
        };
        let s = schema.to_string();
        assert!(s.contains("notion/ghost"), "must name server/tool: {s}");
        assert!(s.contains("$ref"), "must surface inner reason: {s}");

        let url = McpError::UrlRefused {
            url: "http://10.0.0.1".into(),
            reason: UrlRefusalReason::LocalNetworkBlocked,
        };
        let s = url.to_string();
        assert!(s.contains("http://10.0.0.1"), "must echo URL: {s}");
        assert!(
            s.contains("loopback / RFC1918 blocked"),
            "must explain reason: {s}"
        );

        let collision = McpError::NameCollision {
            server: "github".into(),
            full_name: "mcp_github_search".into(),
        };
        let s = collision.to_string();
        assert!(s.contains("mcp_github_search"));
        assert!(s.contains("server=github"));
    }

    #[test]
    fn io_and_json_errors_convert_via_from() {
        // The #[from] derivations are how transport code wraps low-level
        // failures without losing the original cause. A breaking refactor
        // (e.g. removing #[from]) would surface as a compile error here,
        // not silently change the type at runtime.
        let io: McpError = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst").into();
        match io {
            McpError::Io(inner) => assert_eq!(inner.kind(), std::io::ErrorKind::ConnectionReset),
            other => panic!("expected Io variant, got {other:?}"),
        }

        let parse_err = serde_json::from_str::<serde_json::Value>("{not json").unwrap_err();
        let json: McpError = parse_err.into();
        assert!(matches!(json, McpError::Json(_)));
        assert!(json.to_string().starts_with("json error:"));
    }
}
