//! Shared outbound HTTP clients.
//!
//! Before this module every call site built its own `reqwest::Client`. That
//! had two costs. Timeouts, proxy handling and TLS could not be changed in one
//! place — and many sites set none at all, so a server that accepted the
//! connection and then went quiet wedged the caller forever. And each client
//! owns a private connection pool, so repeated calls to the same host from
//! different subsystems re-handshaked every time.
//!
//! Three named profiles cover almost everything:
//!
//! * [`shared`] — ordinary request/response JSON traffic.
//! * [`credentialed`] — the same, for a request that carries an API key in a
//!   custom header or in its body. It stops at a cross-origin redirect.
//! * [`downloads`] — large transfers that legitimately take minutes.
//!
//! **A call site with genuinely different needs still builds its own**, and
//! several do: the web-fetch path installs an SSRF-guarding DNS resolver, the
//! memory providers disable redirects entirely, and the LLM transport carries
//! a cross-host-safe redirect policy. Those settings are the security boundary
//! for those paths, not a default anyone should inherit. Each such site says
//! so in a comment — do not "consolidate" them back in.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Client;

/// Identifies Borg to the servers it talks to. A request with no user-agent is
/// the first thing an API operator blocks, and a shared string means one place
/// to change when that happens.
pub const USER_AGENT: &str = concat!("borg/", env!("CARGO_PKG_VERSION"));

/// Ceiling on an ordinary request. Long enough for a slow API, short enough
/// that a silently-dropped connection surfaces inside one agent turn instead
/// of hanging it.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on establishing the connection, applied to both profiles. A
/// download may legitimately run for minutes, but *reaching* the host should
/// never take more than a moment.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling on a large transfer. Release archives are tens of megabytes and a
/// slow link is not an error; an hour is not.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

static SHARED: OnceLock<Client> = OnceLock::new();
static DOWNLOADS: OnceLock<Client> = OnceLock::new();
static CREDENTIALED: OnceLock<Client> = OnceLock::new();

/// The client for ordinary request/response traffic.
///
/// Cloning a `reqwest::Client` shares its connection pool, so callers should
/// clone this rather than keep a reference when they need an owned value.
pub fn shared() -> &'static Client {
    SHARED.get_or_init(|| build(DEFAULT_TIMEOUT, false))
}

/// [`shared`] for a request that carries an API key where the HTTP client
/// does not strip it by itself: a custom header (`xi-api-key`,
/// `X-Subscription-Token`, `X-BB-API-Key`) or the body. It follows a redirect
/// on the same origin and stops at any other
/// ([`cross_host_safe_redirect_policy`]), so the caller sees the 3xx and the
/// key goes nowhere new.
pub fn credentialed() -> &'static Client {
    CREDENTIALED.get_or_init(|| build(DEFAULT_TIMEOUT, true))
}

/// The client for large transfers (release archives, media).
pub fn downloads() -> &'static Client {
    DOWNLOADS.get_or_init(|| build(DOWNLOAD_TIMEOUT, false))
}

/// Redirect policy for credential-bearing HTTP clients: follow same-host
/// redirects (legitimate path-level 3xx) but refuse to follow a redirect whose
/// host differs from the origin host we authenticated to.
///
/// Provider API keys travel as `x-api-key` (Anthropic), `x-goog-api-key`
/// (Gemini), `api-key` (Azure), `xi-api-key` (ElevenLabs) and
/// `X-Subscription-Token` (Brave) headers, and OAuth refresh clients carry the
/// `refresh_token` in the request *body*. reqwest's built-in cross-host
/// stripping only removes `Authorization`/`Cookie`/`Proxy-Authorization` — it
/// never touches those custom headers or the body — so following a cross-host
/// 3xx (from a compromised/misconfigured endpoint or a poisoned, operator- or
/// credential-supplied `base_url`) would forward the raw secret to the redirect
/// target. reqwest's public redirect API can't mutate per-hop headers, so we
/// fail closed instead: the cross-host request is simply never sent. The
/// comparison is against the full *origin* (scheme + host + port) of the first
/// URL in the chain, so a redirect to a different port or scheme on the same
/// host is refused too.
pub fn cross_host_safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        // Compare full origin (scheme + host + port) against the origin we
        // authenticated to; empty history (shouldn't happen inside a redirect)
        // fails closed.
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|origin| origin.origin() == attempt.url().origin());
        if same_origin {
            attempt.follow()
        } else {
            // Cross-origin (or unknown) redirect: stop here rather than re-send
            // the credentialed request to a different origin.
            attempt.stop()
        }
    })
}

/// Build a profile, falling back to reqwest's own defaults if the builder
/// fails.
///
/// The fallback exists because these are process-wide singletons reached from
/// paths that cannot return an error, and a builder failure here means the TLS
/// backend did not initialise — a condition under which every request will
/// fail anyway, with a real error the caller can report. Losing the timeout is
/// strictly better than panicking during startup. The fallback keeps the
/// redirect policy of the credentialed profile: a timeout may be lost, the
/// rule that keeps a key on its origin may not.
fn build(timeout: Duration, keep_credentials_on_origin: bool) -> Client {
    let base = || {
        let builder = Client::builder();
        if keep_credentials_on_origin {
            builder.redirect(cross_host_safe_redirect_policy())
        } else {
            builder
        }
    };
    base()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .or_else(|e| {
            tracing::warn!("shared http client builder failed ({e}); using reqwest defaults");
            base().build()
        })
        .unwrap_or_else(|e| {
            // No client can be built at all (the TLS backend did not start),
            // so no request leaves the process either.
            tracing::error!("http client cannot be built ({e})");
            Client::new()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_client_is_built_once_and_reused() {
        // The pool is the point: two callers must land on the same client, or
        // consolidating the construction buys nothing.
        assert!(
            std::ptr::eq(shared(), shared()),
            "every caller must share one connection pool"
        );
        assert!(std::ptr::eq(downloads(), downloads()));
        assert!(std::ptr::eq(credentialed(), credentialed()));
        assert!(
            !std::ptr::eq(shared(), credentialed()),
            "only the credentialed profile stops at a cross-origin redirect"
        );
        assert!(
            !std::ptr::eq(shared(), downloads()),
            "the profiles must stay distinct — a 30s cap would break downloads"
        );
    }

    #[test]
    fn the_download_profile_allows_far_longer_than_an_ordinary_request() {
        assert!(
            DOWNLOAD_TIMEOUT > DEFAULT_TIMEOUT,
            "a release archive on a slow link is not an error"
        );
        assert!(
            CONNECT_TIMEOUT < DEFAULT_TIMEOUT,
            "reaching a host must fail faster than a whole request"
        );
    }

    #[test]
    fn the_user_agent_names_borg_and_its_version() {
        // An API operator blocks unidentified traffic first.
        assert!(USER_AGENT.starts_with("borg/"));
        assert!(USER_AGENT.len() > "borg/".len(), "version must be present");
    }

    /// A key in a custom header is not stripped by the HTTP client on a
    /// redirect, so the credentialed profile must not follow one to another
    /// origin. Two mock servers share the host and differ in port: distinct
    /// origins.
    #[tokio::test]
    async fn the_credentialed_profile_keeps_a_key_header_on_its_origin() {
        use wiremock::matchers::{any, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let other = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&other)
            .await;
        let api = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/away"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("location", other.uri().as_str()),
            )
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/here"))
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path("/here"))
            .and(header("xi-api-key", "SECRET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&api)
            .await;

        let get = |route: &str| {
            credentialed()
                .get(format!("{}{route}", api.uri()))
                .header("xi-api-key", "SECRET")
                .send()
        };
        let away = get("/away").await.expect("send");
        assert_eq!(away.status().as_u16(), 307, "the caller sees the redirect");
        let moved = get("/moved").await.expect("send");
        assert_eq!(
            moved.status().as_u16(),
            200,
            "a same-origin redirect is followed"
        );
    }

    /// Control for the test above: the ordinary profile does follow the
    /// redirect and does carry the header to the other origin.
    #[tokio::test]
    async fn the_shared_profile_carries_a_key_header_across_origins() {
        use wiremock::matchers::{any, header};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let other = MockServer::start().await;
        Mock::given(header("xi-api-key", "SECRET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&other)
            .await;
        let api = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(307).insert_header("location", other.uri().as_str()),
            )
            .mount(&api)
            .await;
        let resp = shared()
            .get(api.uri())
            .header("xi-api-key", "SECRET")
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status().as_u16(), 200);
    }

    /// Strip every `#[cfg(test)]` module from `source`, leaving the shipped
    /// code. A test that wants a bare client is building a fixture, not
    /// shipping an untimed request — but truncating at the *first* test module
    /// would also blind the guard to every line after it, which is where an
    /// inline `mod tests` sits in the middle of a file.
    fn production_source(source: &str) -> String {
        let mut kept = String::with_capacity(source.len());
        let mut skipping_from_depth: Option<i32> = None;
        let mut depth: i32 = 0;
        for line in source.lines() {
            let opens = line.matches('{').count() as i32;
            let closes = line.matches('}').count() as i32;
            if skipping_from_depth.is_none() && line.trim_start().starts_with("#[cfg(test)]") {
                skipping_from_depth = Some(depth);
            }
            if skipping_from_depth.is_none() {
                kept.push_str(line);
                kept.push('\n');
            }
            depth += opens - closes;
            if let Some(start) = skipping_from_depth {
                // The test module has closed; resume scanning after it.
                if depth <= start && closes > 0 {
                    skipping_from_depth = None;
                }
            }
        }
        kept
    }

    /// The stripper must not blind the guard to code that follows an inline
    /// test module — the case the old "split at the first `#[cfg(test)]`"
    /// approach missed entirely.
    #[test]
    fn stripping_test_modules_keeps_the_code_that_follows_them() {
        let source = "fn before() {}\n\
                      #[cfg(test)]\n\
                      mod tests {\n\
                      fn t() { let c = reqwest::Client::new(); }\n\
                      }\n\
                      fn after() { let c = reqwest::Client::new(); }\n";
        let kept = production_source(source);
        assert!(kept.contains("fn before"), "code before must survive");
        assert!(kept.contains("fn after"), "code after must survive");
        assert!(
            kept.matches("reqwest::Client::new()").count() == 1,
            "exactly the post-test-module call must remain visible, got: {kept}"
        );
    }

    /// Guard: a bare `reqwest::Client::new()` has no timeout, so a server that
    /// accepts the connection and then goes quiet wedges the caller forever.
    /// The type system cannot express "construct clients only here", and the
    /// mistake reappears every time someone adds an integration — so the
    /// invariant is checked against the source, matching the precedent of the
    /// redaction-chokepoint and TUI mouse guards.
    #[test]
    fn no_cortex_call_site_builds_a_bare_client() {
        // Files that legitimately build their own, each with the security
        // setting that forces it. Adding a name here needs a real reason.
        const EXEMPT: &[&str] = &[
            // Installs an SSRF-guarding DNS resolver.
            "src/web.rs",
            // Calendar feeds: the same resolver, plus a per-hop redirect check.
            "src/meetings/calendar/ics.rs",
            // Redirects disabled: the endpoint guard validates only the first URL.
            "src/memory/provider/mod.rs",
            // Cross-host-safe redirect policy for provider credentials.
            "src/llm/mod.rs",
            "src/llm/oauth_refresh.rs",
            // Operator-supplied webhook URLs, with their own timeout policy.
            "src/hooks/webhook.rs",
            // Media uploads carry their own long transfer budgets.
            "src/tool/vision_analyze.rs",
            "src/tool/video_analyze.rs",
            // This module — it is where the clients are built.
            "src/http.rs",
        ];

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = Vec::new();
        let mut stack = vec![root.join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if EXEMPT.contains(&rel.as_str()) {
                    continue;
                }
                let Ok(source) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if production_source(&source).contains("reqwest::Client::new()")
                    || production_source(&source).contains("reqwest::Client::builder()")
                    || production_source(&source).contains("reqwest::ClientBuilder::new()")
                {
                    offenders.push(rel);
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "these files build their own HTTP client; use crate::http::shared() \
             (or downloads()), or add the file to EXEMPT with the reason: {offenders:?}"
        );
    }
}
