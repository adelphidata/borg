use anyhow::{Context, Result};
use scraper::{Html, Selector};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};

use crate::config::{UrlPolicyConfig, WebConfig};
use crate::constants;
use crate::url_policy::{self, ssrf, ClassifyOutcome};

const MAX_FETCH_CHARS: usize = constants::WEB_FETCH_MAX_CHARS;
const MAX_SEARCH_RESULTS: usize = constants::WEB_MAX_SEARCH_RESULTS;
const USER_AGENT: &str = "Mozilla/5.0 (compatible; Borg/0.1)";

/// Builds its own client rather than using [`crate::http::shared`]: web
/// fetching presents a browser user-agent, because sites serve different
/// content (or refuse outright) to an unfamiliar one. The sibling client at
/// [`fetch_url`] additionally installs an SSRF-guarding DNS resolver, which is
/// a security boundary for this path only.
fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .map_err(Into::into)
}

/// [`build_http_client`] for a search API that takes a key, in a custom
/// header (Brave, Serper) or in the body (Tavily). It stops at a cross-origin
/// redirect, which would otherwise carry the key to the redirect target.
fn build_keyed_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .redirect(crate::http::cross_host_safe_redirect_policy())
        .build()
        .map_err(Into::into)
}

/// Filter a set of resolved IPs down to those the SSRF policy permits,
/// returning `SocketAddr`s (port 0 — the HTTP connector overrides it with the
/// destination port). Mirrors the IP gate in [`url_policy::classify`]:
/// always-blocked cloud-metadata/link-local addresses are dropped, and private
/// addresses are dropped unless `allow_private` is set. This is the pure core
/// of [`SsrfGuardResolver`], extracted so it can be unit-tested without DNS.
fn ssrf_filter_addrs(ips: Vec<IpAddr>, allow_private: bool) -> Vec<SocketAddr> {
    ips.into_iter()
        .filter(|ip| !ssrf::is_always_blocked_ip(ip))
        .filter(|ip| allow_private || !url_policy::is_private_class(ip))
        .map(|ip| SocketAddr::new(ip, 0))
        .collect()
}

/// A reqwest DNS resolver that enforces the SSRF IP policy at connect time.
///
/// reqwest/hyper invoke this for the initial request AND for every redirect hop
/// (each new host is resolved through it), so a hostname that resolves — right
/// now, at the moment of connection — to a blocked or private address is
/// refused. This is what closes the DNS-rebinding / redirect-to-internal window
/// that a pre-flight `classify()` alone leaves open: the pre-flight lookup and
/// the connect-time lookup are no longer allowed to disagree, because the
/// connection uses exactly the addresses this resolver validated.
#[derive(Debug, Clone)]
pub struct SsrfGuardResolver {
    allow_private: bool,
}

/// Build the connect-time SSRF DNS guard that `web_fetch` pins into its client,
/// exposed so other outbound-fetch paths (e.g. the gateway link-unfurl) enforce
/// the same IP policy on the initial request AND every redirect hop instead of
/// re-implementing a weaker offline (no-DNS) per-hop check. With
/// `allow_private = false` the resolver refuses, at connect time, any host that
/// resolves to private/loopback/link-local/CGNAT or cloud-metadata space —
/// closing the redirect-to-internal and DNS-rebinding window that a name-fronted
/// internal host on an intermediate hop would otherwise slip through.
pub fn ssrf_guard_resolver(allow_private: bool) -> Arc<SsrfGuardResolver> {
    Arc::new(SsrfGuardResolver { allow_private })
}

impl reqwest::dns::Resolve for SsrfGuardResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let host = name.as_str().to_string();
            let ips = ssrf::resolve_host(&host).await?;
            let allowed = ssrf_filter_addrs(ips, allow_private);
            if allowed.is_empty() {
                // All resolved addresses are blocked (or the host resolves only
                // to internal space). Fail the connection rather than fall back
                // to an OS resolve that would skip the policy.
                let err: Box<dyn std::error::Error + Send + Sync> = format!(
                    "SSRF policy: host '{host}' resolves only to blocked/private addresses"
                )
                .into();
                return Err(err);
            }
            let addrs: reqwest::dns::Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

/// Read a response body chunk-by-chunk, aborting as soon as the cumulative size
/// exceeds `max_bytes`. Unlike `Response::bytes()` (which buffers the entire body
/// before any size check), this bounds peak memory: a hostile or compromised
/// server that streams a multi-GB chunked response is stopped after ~`max_bytes`
/// rather than OOMing the process.
async fn read_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("error reading response chunk")? {
        if buf.len() + chunk.len() > max_bytes {
            anyhow::bail!("Response body too large (exceeds {max_bytes} bytes)");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Attach the active trace context to an outbound request as a `traceparent`
/// header so collectors can stitch the HTTP call to the agent span. Inert when
/// telemetry is disabled or there is no recording span (no header is added).
fn with_trace_context(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    // `HeaderMap::new()` doesn't allocate and merging an empty map is a no-op,
    // so this stays cheap when telemetry is off (no traceparent injected).
    let mut headers = reqwest::header::HeaderMap::new();
    crate::telemetry::propagation::inject_current_context(&mut headers);
    req.headers(headers)
}

/// Where each search provider is reached. Production uses the real hosts;
/// tests point every field at a local mock server.
#[derive(Debug, Clone)]
pub struct SearchEndpoints {
    /// DuckDuckGo HTML endpoint (keyless).
    pub duckduckgo: String,
    /// Tavily `POST /search`.
    pub tavily: String,
    /// Serper `POST /search`.
    pub serper: String,
    /// Brave `GET /res/v1/web/search`.
    pub brave: String,
}

impl Default for SearchEndpoints {
    fn default() -> Self {
        Self {
            duckduckgo: "https://html.duckduckgo.com/html/".to_string(),
            tavily: "https://api.tavily.com/search".to_string(),
            serper: "https://google.serper.dev/search".to_string(),
            brave: "https://api.search.brave.com/res/v1/web/search".to_string(),
        }
    }
}

/// Environment lookup for API keys, injected so provider selection and key
/// resolution are testable without racing on process env vars.
pub type EnvLookup<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

/// A search provider answered with a non-success status. Typed (rather than
/// a bare string) so `auto` mode can tell a key/quota/outage failure, which
/// a keyless fallback can cover, from a malformed request, which it cannot.
#[derive(Debug)]
pub struct SearchHttpError {
    /// Provider display name ("Tavily", "DuckDuckGo", ...).
    pub provider: String,
    /// The HTTP status the provider returned.
    pub status: reqwest::StatusCode,
    /// Response body, for the error message.
    pub body: String,
}

impl std::fmt::Display for SearchHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} returned HTTP {}: {}",
            self.provider, self.status, self.body
        )
    }
}

impl std::error::Error for SearchHttpError {}

impl SearchHttpError {
    /// True for the failures a keyless provider can stand in for: bad or
    /// exhausted credentials, rate limiting, and provider outages. A 4xx
    /// about the request itself (400, 404, 422) is not retried elsewhere —
    /// the same query would fail the same way.
    pub fn is_fallback_worthy(&self) -> bool {
        matches!(self.status.as_u16(), 401 | 402 | 403 | 429) || self.status.is_server_error()
    }
}

/// What a search call produced. `result_count` lets the caller refuse to
/// cache an empty page (a challenge page or a transient blank must not be
/// served from cache for the whole TTL).
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    /// Formatted results for the model.
    pub text: String,
    /// Number of results in `text`.
    pub result_count: usize,
    /// Set when `auto` mode fell back to DuckDuckGo: names the provider
    /// that failed and how.
    pub fallback_from: Option<String>,
}

impl SearchOutcome {
    fn new(query: &str, results: &[SearchResult]) -> Self {
        Self {
            text: format_results(query, results),
            result_count: results.len(),
            fallback_from: None,
        }
    }

    /// True when no results came back — never worth caching.
    pub fn is_empty(&self) -> bool {
        self.result_count == 0
    }
}

/// A single search result from any provider.
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Format search results into a human-readable string.
pub fn format_results(query: &str, results: &[SearchResult]) -> String {
    if results.is_empty() {
        return format!("No search results found for: {query}");
    }
    let formatted: Vec<String> = results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            format!(
                "{}. {}\n   URL: {}\n   {}",
                i + 1,
                r.title.trim(),
                r.url,
                r.snippet.trim()
            )
        })
        .collect();
    format!(
        "Search results for \"{query}\":\n\n{}",
        formatted.join("\n\n")
    )
}

/// Resolve which search provider to use based on config and available env vars.
///
/// Priority when `search_provider = "auto"`:
///   Tavily > Serper > Brave > DuckDuckGo (keyless fallback)
pub fn resolve_provider_id(config: &WebConfig) -> &str {
    resolve_provider_with(config, |var| std::env::var(var).is_ok())
}

/// [`resolve_provider_id`] with the env lookup injected, so the
/// auto-detect priority is testable without racing on process env vars.
fn resolve_provider_with(config: &WebConfig, has_env: impl Fn(&str) -> bool) -> &str {
    let p = config.search_provider.as_str();
    if p != "auto" {
        return p;
    }

    // Auto-detect from env vars in priority order
    const AUTO_DETECT: &[(&str, &str)] = &[
        ("tavily", "TAVILY_API_KEY"),
        ("serper", "SERPER_API_KEY"),
        ("brave", "BRAVE_SEARCH_API_KEY"),
    ];

    for (id, env_var) in AUTO_DETECT {
        if has_env(env_var) {
            return id;
        }
    }

    "duckduckgo"
}

/// Fetch a URL and return its text content. HTML is stripped to plain text.
///
/// The URL is run through [`url_policy::classify`] pre-flight; redirects
/// are gated via a `Policy::custom` callback that runs the no-DNS
/// classifier on each hop; and the final landing URL is re-checked with
/// the full classifier post-fetch to defend against DNS rebinding.
#[tracing::instrument(
    skip_all,
    fields(http.method = "GET", http.url = %url, http.status_code = tracing::field::Empty)
)]
pub async fn web_fetch(
    url: &str,
    max_chars: Option<usize>,
    policy: &UrlPolicyConfig,
) -> Result<String> {
    let max = max_chars.unwrap_or(MAX_FETCH_CHARS);

    // Pre-flight: full classify (DNS + transforms + throttle). Surface the
    // block/throttle message via the canonical `describe_block_or_throttle`
    // helper so `web_fetch` and `browser` callers always see identical
    // wording (avoids silent desync between two error formatters).
    let preflight = url_policy::classify(url, policy).await;
    let effective_url = match &preflight {
        ClassifyOutcome::Allow { effective_url } => effective_url.clone(),
        _ => {
            let msg = url_policy::describe_block_or_throttle(&preflight)
                .unwrap_or_else(|| "URL policy refused request".to_string());
            anyhow::bail!("{msg}");
        }
    };

    // Per-hop redirect re-validation (no DNS — full re-classify is too
    // expensive on every redirect; the post-fetch check below covers DNS).
    let redirect_policy_cfg = policy.clone();
    let redirect_limit = constants::WEB_REDIRECT_LIMIT;
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= redirect_limit {
            return attempt.error("too many redirects");
        }
        let next_url = attempt.url().to_string();
        match url_policy::classify_offline(&next_url, &redirect_policy_cfg) {
            ClassifyOutcome::Allow { .. } => attempt.follow(),
            ClassifyOutcome::Block { reason, rule } => attempt.error(format!(
                "URL policy blocked redirect to {next_url}: {reason} (rule: {rule})"
            )),
            ClassifyOutcome::Throttle { .. } => {
                // Throttle has no meaning on a redirect hop — let it follow.
                attempt.follow()
            }
        }
    });

    // Pin SSRF enforcement into the connector's DNS resolver so the addresses
    // actually connected to — on the initial request and on every redirect hop —
    // are exactly the ones validated against the policy. This closes the
    // DNS-rebinding / redirect-to-internal window: the connect-time resolve can
    // no longer differ from a pre-flight lookup, because there is only one
    // resolve and it enforces the IP gate.
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(
            constants::WEB_FETCH_TIMEOUT_SECS,
        ))
        .redirect(redirect)
        .dns_resolver(Arc::new(SsrfGuardResolver {
            allow_private: policy.allow_private_urls,
        }))
        .build()?;

    let resp = with_trace_context(client.get(&effective_url))
        .send()
        .await
        .with_context(|| format!("Failed to fetch {effective_url}"))?;
    tracing::Span::current().record("http.status_code", resp.status().as_u16());

    // Post-fetch: re-validate the final landing URL with full DNS as
    // defense-in-depth. The connector's `SsrfGuardResolver` is the primary
    // guard — it already enforced the IP policy on the addresses actually
    // connected to, for every hop — so this recheck is a belt-and-suspenders
    // catch for the final host rather than the sole rebinding defense.
    let final_url = resp.url().to_string();
    let post = url_policy::classify_no_throttle(&final_url, policy).await;
    if !matches!(post, ClassifyOutcome::Allow { .. }) {
        let msg = url_policy::describe_block_or_throttle(&post)
            .unwrap_or_else(|| "URL policy refused final URL".to_string());
        anyhow::bail!("post-fetch: {msg} (final url: {final_url})");
    }

    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status} fetching {effective_url}");
    }

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    const MAX_BODY_BYTES: usize = constants::WEB_MAX_BODY_BYTES;
    let bytes = read_body_capped(resp, MAX_BODY_BYTES)
        .await
        .with_context(|| format!("Failed to read body from {effective_url}"))?;
    let body = String::from_utf8_lossy(&bytes).into_owned();

    let text = if content_type.contains("text/html") || content_type.contains("application/xhtml") {
        html_to_text(&body)
    } else {
        body
    };

    let char_count = text.chars().count();
    if char_count > max {
        let truncated: String = text.chars().take(max).collect();
        Ok(format!(
            "{truncated}\n\n[truncated — showing {max} of {char_count} chars]"
        ))
    } else {
        Ok(text)
    }
}

/// Search the web and return formatted results.
pub async fn web_search(query: &str, config: &WebConfig) -> Result<SearchOutcome> {
    let env = |var: &str| std::env::var(var).ok();
    web_search_with(query, config, &SearchEndpoints::default(), &env).await
}

/// [`web_search`] with the provider endpoints and env lookup injected.
///
/// In `auto` mode a keyed provider that fails with a credential, quota,
/// rate-limit or server error is retried once on DuckDuckGo and the result
/// is labelled as a fallback. An explicitly configured provider never falls
/// back: the operator chose it, so its failure is the answer.
pub async fn web_search_with(
    query: &str,
    config: &WebConfig,
    endpoints: &SearchEndpoints,
    env: EnvLookup<'_>,
) -> Result<SearchOutcome> {
    let provider = resolve_provider_with(config, |var| env(var).is_some());
    let primary = match provider {
        "tavily" => tavily_search(query, config, &endpoints.tavily, env).await,
        "serper" => serper_search(query, config, &endpoints.serper, env).await,
        "brave" => brave_search(query, config, &endpoints.brave, env).await,
        _ => duckduckgo_search(query, &endpoints.duckduckgo).await,
    };
    let err = match primary {
        Ok(outcome) => return Ok(outcome),
        Err(err) => err,
    };
    let fallback_worthy = config.search_provider == "auto"
        && provider != "duckduckgo"
        && err
            .downcast_ref::<SearchHttpError>()
            .is_some_and(SearchHttpError::is_fallback_worthy);
    if !fallback_worthy {
        return Err(err);
    }
    let reason = err
        .downcast_ref::<SearchHttpError>()
        .map(|e| format!("{} returned HTTP {}", e.provider, e.status))
        .unwrap_or_else(|| err.to_string());
    tracing::warn!("web_search: {reason}; falling back to DuckDuckGo");
    let mut outcome = duckduckgo_search(query, &endpoints.duckduckgo)
        .await
        .with_context(|| format!("DuckDuckGo fallback after {reason}"))?;
    outcome.text = format!(
        "[fallback: {reason}; results below are from DuckDuckGo]\n\n{}",
        outcome.text
    );
    outcome.fallback_from = Some(reason);
    Ok(outcome)
}

// Provider implementations

/// Fragments that mark DuckDuckGo's bot-challenge page. It can arrive with
/// a 2xx status and parses to zero results, which must not pass as "no
/// results found".
const DUCKDUCKGO_CHALLENGE_MARKERS: &[&str] = &[
    "anomaly-modal",
    "anomaly_modal",
    "bots use DuckDuckGo too",
    "challenge-form",
    "cf-chl",
];

/// True when a DuckDuckGo body is a challenge page rather than results.
fn is_duckduckgo_challenge(html: &str) -> bool {
    DUCKDUCKGO_CHALLENGE_MARKERS
        .iter()
        .any(|marker| html.contains(marker))
}

/// Search via DuckDuckGo HTML endpoint (no API key needed).
#[tracing::instrument(skip_all, fields(search.provider = "duckduckgo"))]
async fn duckduckgo_search(query: &str, endpoint: &str) -> Result<SearchOutcome> {
    let client = build_http_client(15)?;

    let resp = with_trace_context(client.post(endpoint).form(&[("q", query)]))
        .send()
        .await
        .context("Failed to reach DuckDuckGo")?;

    let resp = ensure_search_ok(resp, "DuckDuckGo").await?;
    let html = resp.text().await?;
    if is_duckduckgo_challenge(&html) {
        anyhow::bail!(
            "DuckDuckGo returned a bot-challenge page instead of results; retry later or configure a keyed search provider"
        );
    }
    let document = Html::parse_document(&html);

    static RESULT_SEL: LazyLock<Option<Selector>> =
        LazyLock::new(|| Selector::parse(".result").ok());
    static TITLE_SEL: LazyLock<Option<Selector>> =
        LazyLock::new(|| Selector::parse(".result__a").ok());
    static SNIPPET_SEL: LazyLock<Option<Selector>> =
        LazyLock::new(|| Selector::parse(".result__snippet").ok());
    let (Some(result_selector), Some(title_selector), Some(snippet_selector)) = (
        RESULT_SEL.as_ref(),
        TITLE_SEL.as_ref(),
        SNIPPET_SEL.as_ref(),
    ) else {
        tracing::error!("Failed to parse DuckDuckGo CSS selectors");
        return Ok(SearchOutcome::new(query, &[]));
    };

    let mut results = Vec::new();
    for (i, result) in document.select(result_selector).enumerate() {
        if i >= MAX_SEARCH_RESULTS {
            break;
        }

        let title: String = result
            .select(title_selector)
            .next()
            .map(|e| e.text().collect())
            .unwrap_or_default();

        if title.is_empty() {
            continue;
        }

        let url: String = result
            .select(title_selector)
            .next()
            .and_then(|e| e.value().attr("href"))
            .unwrap_or("")
            .to_string();

        let snippet: String = result
            .select(snippet_selector)
            .next()
            .map(|e| e.text().collect())
            .unwrap_or_default();

        results.push(SearchResult {
            title: title.trim().to_string(),
            url,
            snippet: snippet.trim().to_string(),
        });
    }

    Ok(SearchOutcome::new(query, &results))
}

/// Resolve a search provider's API key from the configured env var (falling
/// back to the provider's default). `provider` names the provider in the error.
fn resolve_search_api_key(
    config: &WebConfig,
    default_env: &str,
    provider: &str,
    env: EnvLookup<'_>,
) -> Result<String> {
    let api_key_env = config.search_api_key_env.as_deref().unwrap_or(default_env);
    env(api_key_env).with_context(|| format!("{provider} API key not found. Set {api_key_env}"))
}

/// Fail with a typed [`SearchHttpError`] (provider, status, body) when a
/// search call returned a non-success status; otherwise pass the response
/// through.
async fn ensure_search_ok(resp: reqwest::Response, provider: &str) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_else(|e| {
        tracing::warn!("Failed to read error response body: {e}");
        String::new()
    });
    Err(SearchHttpError {
        provider: provider.to_string(),
        status,
        body,
    }
    .into())
}

/// Collect up to [`MAX_SEARCH_RESULTS`] results from a provider's JSON result
/// array, reading title/url/snippet from the provider-specific keys.
fn collect_search_results(
    array: Option<&Vec<serde_json::Value>>,
    title_key: &str,
    url_key: &str,
    snippet_key: &str,
) -> Vec<SearchResult> {
    array
        .into_iter()
        .flatten()
        .take(MAX_SEARCH_RESULTS)
        .map(|r| SearchResult {
            title: r[title_key].as_str().unwrap_or("").to_string(),
            url: r[url_key].as_str().unwrap_or("").to_string(),
            snippet: r[snippet_key].as_str().unwrap_or("").to_string(),
        })
        .collect()
}

/// Search via Brave Search API (requires API key).
#[tracing::instrument(skip_all, fields(search.provider = "brave"))]
async fn brave_search(
    query: &str,
    config: &WebConfig,
    endpoint: &str,
    env: EnvLookup<'_>,
) -> Result<SearchOutcome> {
    let api_key = resolve_search_api_key(config, "BRAVE_SEARCH_API_KEY", "Brave Search", env)?;
    let client = build_keyed_http_client(15)?;

    let resp = with_trace_context(
        client
            .get(endpoint)
            .header("X-Subscription-Token", &api_key)
            .header("Accept", "application/json")
            .query(&[("q", query), ("count", "8")]),
    )
    .send()
    .await
    .context("Failed to reach Brave Search API")?;

    let resp = ensure_search_ok(resp, "Brave Search").await?;
    let body: serde_json::Value = resp.json().await?;
    let results = collect_search_results(
        body["web"]["results"].as_array(),
        "title",
        "url",
        "description",
    );
    Ok(SearchOutcome::new(query, &results))
}

/// Search via Tavily API (AI-optimized search, requires TAVILY_API_KEY).
#[tracing::instrument(skip_all, fields(search.provider = "tavily"))]
async fn tavily_search(
    query: &str,
    config: &WebConfig,
    endpoint: &str,
    env: EnvLookup<'_>,
) -> Result<SearchOutcome> {
    let api_key = resolve_search_api_key(config, "TAVILY_API_KEY", "Tavily", env)?;
    let client = build_keyed_http_client(15)?;

    let body = serde_json::json!({
        "query": query,
        "max_results": MAX_SEARCH_RESULTS,
        "include_answer": false,
    });

    let resp = with_trace_context(
        client
            .post(endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&body),
    )
    .send()
    .await
    .context("Failed to reach Tavily API")?;

    let resp = ensure_search_ok(resp, "Tavily").await?;
    let resp_body: serde_json::Value = resp.json().await?;
    let results =
        collect_search_results(resp_body["results"].as_array(), "title", "url", "content");
    Ok(SearchOutcome::new(query, &results))
}

/// Search via Serper API (Google results, requires SERPER_API_KEY).
#[tracing::instrument(skip_all, fields(search.provider = "serper"))]
async fn serper_search(
    query: &str,
    config: &WebConfig,
    endpoint: &str,
    env: EnvLookup<'_>,
) -> Result<SearchOutcome> {
    let api_key = resolve_search_api_key(config, "SERPER_API_KEY", "Serper", env)?;
    let client = build_keyed_http_client(15)?;

    let body = serde_json::json!({
        "q": query,
        "num": MAX_SEARCH_RESULTS,
    });

    let resp = with_trace_context(
        client
            .post(endpoint)
            .header("X-API-KEY", &api_key)
            .header("Content-Type", "application/json")
            .json(&body),
    )
    .send()
    .await
    .context("Failed to reach Serper API")?;

    let resp = ensure_search_ok(resp, "Serper").await?;
    let resp_body: serde_json::Value = resp.json().await?;
    let results =
        collect_search_results(resp_body["organic"].as_array(), "title", "link", "snippet");
    Ok(SearchOutcome::new(query, &results))
}

// HTML helpers

/// Extract readable text from HTML, trying to focus on main content.
fn html_to_text(html: &str) -> String {
    let document = Html::parse_document(html);

    let content_selectors = ["main", "article", "#content", ".content", "body"];
    for sel_str in &content_selectors {
        if let Ok(sel) = Selector::parse(sel_str) {
            if let Some(el) = document.select(&sel).next() {
                let text = extract_text(&el);
                // Under ~100 chars the container is almost certainly chrome (nav,
                // cookie banner) rather than the article body — keep searching.
                if text.len() > 100 {
                    return text;
                }
            }
        }
    }

    let text: String = document.root_element().text().collect::<Vec<_>>().join(" ");
    collapse_whitespace(&text)
}

/// The readable text of an HTML message body (an email, a chat message): all
/// of it, without markup, comments, scripts and styles. Outlook pads with
/// non-breaking spaces; they come out as plain ones, as a phrase filter is
/// typed.
///
/// One pass over the text, with no tree. The body comes from whoever sent
/// the message, and a parser's time on deeply nested markup grows with the
/// square of its size: minutes for a megabyte of `<div>`.
pub(crate) fn html_body_text(html: &str) -> String {
    /// Elements whose content is not text, with the tag that ends each.
    const SKIPPED: &[(&str, &str)] = &[
        ("script", "</script"),
        ("style", "</style"),
        ("noscript", "</noscript"),
    ];
    // ASCII lowering keeps every byte offset: names are found in `lower`,
    // text is taken from `html`.
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 2);
    let mut at = 0;
    while let Some(found) = html[at..].find('<') {
        let open = at + found;
        push_decoded(&mut out, &html[at..open]);
        let rest = &lower[open..];
        let named = |name: &str| {
            rest[1..]
                .strip_prefix(name)
                .is_some_and(|after| !after.starts_with(|c: char| c.is_ascii_alphanumeric()))
        };
        at = if rest.starts_with("<!--") {
            rest.find("-->").map_or(html.len(), |end| open + end + 3)
        } else if let Some((_, close)) = SKIPPED.iter().find(|(name, _)| named(name)) {
            // Up to its closing tag, which the next round reads as a tag.
            rest.find(close).map_or(html.len(), |end| open + end)
        } else if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || "/!?".contains(c)) {
            tag_end(rest).map_or(html.len(), |end| open + end + 1)
        } else {
            // "a < b": not a tag.
            out.push('<');
            open + 1
        };
        // Markup separates words: "<p>one</p><p>two</p>" is two words.
        out.push(' ');
    }
    push_decoded(&mut out, &html[at..]);
    collapse_whitespace(&out)
}

/// Where the tag that `tag` starts with ends: its first `>` outside a quoted
/// attribute value. A quote opens a value only straight after `=`, as in a
/// browser; anywhere else it is a character like any other, or one stray
/// apostrophe (`<p title=don't>`) would hide the rest of the mail from the
/// filter and the run while the reader's mail client shows all of it.
fn tag_end(tag: &str) -> Option<usize> {
    #[derive(Clone, Copy)]
    enum At {
        TagName,
        BeforeName,
        Name,
        AfterName,
        BeforeValue,
        Quoted(u8),
        Unquoted,
    }
    let bytes = tag.as_bytes();
    // `<!…>` and `<?…>` end at the first `>`, quotes or not.
    if matches!(bytes.get(1), Some(b'!' | b'?')) {
        return tag.find('>');
    }
    let from = if bytes.get(1) == Some(&b'/') { 2 } else { 1 };
    let mut at = At::TagName;
    for (i, &b) in bytes.iter().enumerate().skip(from) {
        let space = b.is_ascii_whitespace();
        at = match (at, b) {
            (At::Quoted(q), _) if b == q => At::BeforeName,
            (At::Quoted(_), _) => at,
            (_, b'>') => return Some(i),
            (At::TagName | At::Name, b'/') | (At::AfterName, b'/') => At::BeforeName,
            (At::TagName | At::Unquoted, _) if space => At::BeforeName,
            (At::TagName | At::Unquoted, _) => at,
            (At::BeforeName, _) if space || b == b'/' => at,
            (At::BeforeName, _) => At::Name,
            (At::Name | At::AfterName, b'=') => At::BeforeValue,
            (At::Name, _) if space => At::AfterName,
            (At::Name, _) => at,
            (At::AfterName, _) if space => at,
            (At::AfterName, _) => At::Name,
            (At::BeforeValue, b'"' | b'\'') => At::Quoted(b),
            (At::BeforeValue, _) if space => at,
            (At::BeforeValue, _) => At::Unquoted,
        };
    }
    None
}

/// Append `text` with its character references (`&amp;`, `&#39;`) decoded.
/// One that is not known stays as written.
fn push_decoded(out: &mut String, text: &str) {
    // The longest reference read here is far shorter; a `;` further on
    // belongs to something else.
    const LONGEST: usize = 12;
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest
            .bytes()
            .take(LONGEST)
            .position(|b| b == b';')
            .and_then(|end| Some((character_reference(&rest[1..end])?, end)));
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

/// The named references of Latin-1, in code point order from U+00A0.
const LATIN_1: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr \
    deg plusmn sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest \
    Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml \
    ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig \
    agrave aacute acirc atilde auml aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml \
    eth ntilde ograve oacute ocirc otilde ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";

/// The named references mail uses outside Latin-1.
const NAMED: &[(&str, char)] = &[
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("lsquo", '\u{2018}'),
    ("rsquo", '\u{2019}'),
    ("sbquo", '\u{201a}'),
    ("ldquo", '\u{201c}'),
    ("rdquo", '\u{201d}'),
    ("bdquo", '\u{201e}'),
    ("ndash", '\u{2013}'),
    ("mdash", '\u{2014}'),
    ("hellip", '\u{2026}'),
    ("bull", '\u{2022}'),
    ("trade", '\u{2122}'),
    ("euro", '\u{20ac}'),
    ("ensp", '\u{2002}'),
    ("emsp", '\u{2003}'),
    ("thinsp", '\u{2009}'),
    ("zwnj", '\u{200c}'),
    ("zwj", '\u{200d}'),
    ("lrm", '\u{200e}'),
    ("rlm", '\u{200f}'),
];

/// What the numbers 128 to 159 mean in a reference: Windows-1252, as every
/// browser reads them. Old Word HTML writes `&#146;` for an apostrophe.
const WINDOWS_1252: [char; 32] = [
    '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
];

fn character_reference(name: &str) -> Option<char> {
    if let Some(code) = name.strip_prefix('#') {
        let number = match code.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => code.parse().ok()?,
        };
        return Some(match number {
            0 => char::REPLACEMENT_CHARACTER,
            128..=159 => WINDOWS_1252[(number - 128) as usize],
            _ => char::from_u32(number)?,
        });
    }
    if let Some(&(_, c)) = NAMED.iter().find(|(known, _)| *known == name) {
        return Some(c);
    }
    let at = LATIN_1.split_whitespace().position(|known| known == name)?;
    char::from_u32(0xa0 + at as u32)
}

/// Extract text from an element, skipping script/style/noscript content.
fn extract_text(element: &scraper::ElementRef<'_>) -> String {
    use scraper::node::Node;

    let skip_tags: &[&str] = &["script", "style", "noscript"];

    let mut parts = Vec::new();
    for node in element.descendants() {
        if let Node::Text(text_node) = node.value() {
            // Check if any ancestor is a script/style/noscript element
            let mut in_skip = false;
            let mut ancestor = node.parent();
            while let Some(a) = ancestor {
                if let Node::Element(el) = a.value() {
                    if skip_tags.contains(&el.name.local.as_ref()) {
                        in_skip = true;
                        break;
                    }
                }
                ancestor = a.parent();
            }
            if !in_skip {
                let trimmed = text_node.text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }
    parts.join(" ")
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_body_is_read_without_markup_comments_styles_and_scripts() {
        let html = r#"<html><head><STYLE type="text/css">p{color:red}</STYLE>
            <!--[if gte mso 9]><xml><o:x>hidden</o:x></xml><![endif]-->
            <script>alert("</p>")</script></head>
            <body><p class="a > b" title='it"s'>Invoice&nbsp;4471 is <b>over</b>due</p>
            <div>Tom &amp; Ana&#39;s &#x41;&lt;tag&gt; 3 < 4 &unknown; &</div><br/>bye</body></html>"#;
        assert_eq!(
            html_body_text(html),
            "Invoice 4471 is over due Tom & Ana's A<tag> 3 < 4 &unknown; & bye"
        );
        assert_eq!(html_body_text("plain words"), "plain words");
        assert_eq!(html_body_text("é<b>ü</b>ß"), "é ü ß");
        // Cut-off markup ends the text; it never panics or reads on.
        assert_eq!(html_body_text("seen <style>p{}"), "seen");
        assert_eq!(html_body_text("seen <!-- note"), "seen");
        assert_eq!(html_body_text("seen <a href=\"x"), "seen");
        assert_eq!(html_body_text("seen <"), "seen <");
    }

    /// Seen in review: a quote was taken to open a value anywhere in a tag,
    /// so one apostrophe hid the rest of the mail. Each of these reads as a
    /// browser shows it.
    #[test]
    fn a_stray_quote_in_a_tag_does_not_hide_the_text_after_it() {
        for (html, text) in [
            (
                "<p title=don't>Hello there</p><p>second paragraph</p>",
                "Hello there second paragraph",
            ),
            (
                "<p title=don't>Hello it's me</p><p>second</p>",
                "Hello it's me second",
            ),
            ("<img alt='it's'>after one", "after one"),
            (
                "<p a\"b>shown by a browser</p> and <i>more</i>",
                "shown by a browser and more",
            ),
            ("</p '>after</p> tail", "after tail"),
            ("<!foo's bar>after", "after"),
            ("<a href = 'x>y' title=\"a>b\">link</a> end", "link end"),
            ("<br/>one<hr / >two<a b=c/>three", "one two three"),
        ] {
            assert_eq!(html_body_text(html), text, "{html}");
        }
    }

    #[test]
    fn character_references_of_ordinary_mail_are_decoded() {
        assert_eq!(
            html_body_text(
                "caf&eacute; don&rsquo;t &mdash; &copy; &Uuml;ber &yuml; &euro;5 &hellip;"
            ),
            "café don’t — © Über ÿ €5 …"
        );
        // Old Word HTML numbers its quotes in Windows-1252.
        assert_eq!(
            html_body_text("it&#146;s &#147;here&#148; &#x80;"),
            "it’s “here” €"
        );
        assert_eq!(html_body_text("a&#0;b"), "a\u{fffd}b");
        assert_eq!(
            html_body_text("&notaname; &#xzz; &#99999999999;"),
            "&notaname; &#xzz; &#99999999999;"
        );
    }

    /// A parser with a tree took minutes for this body; it is from whoever
    /// sent the mail.
    #[test]
    fn a_deeply_nested_message_body_is_read_in_one_pass() {
        let depth = 150_000;
        let html = format!("{}needle{}", "<div>".repeat(depth), "</div>".repeat(depth));
        let started = std::time::Instant::now();
        assert_eq!(html_body_text(&html), "needle");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn html_to_text_basic() {
        let html = r#"<html><body><h1>Hello</h1><p>World</p></body></html>"#;
        let text = html_to_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("World"));
    }

    #[test]
    fn ssrf_filter_drops_metadata_and_link_local() {
        // The IMDS IP and link-local space must be dropped regardless of the
        // allow-private toggle — this is the core SSRF gate the resolver pins
        // into the connector for every hop (initial + redirects).
        let imds: IpAddr = "169.254.169.254".parse().unwrap();
        let azure_wire: IpAddr = "168.63.129.16".parse().unwrap();
        let public: IpAddr = "8.8.8.8".parse().unwrap();
        for allow_private in [false, true] {
            let out = ssrf_filter_addrs(vec![imds, azure_wire, public], allow_private);
            let ips: Vec<IpAddr> = out.iter().map(|s| s.ip()).collect();
            assert!(!ips.contains(&imds), "IMDS IP must be dropped");
            assert!(
                !ips.contains(&azure_wire),
                "Azure wireserver must be dropped"
            );
            assert!(ips.contains(&public), "public IP must survive");
        }
    }

    #[test]
    fn ssrf_filter_gates_private_on_allow_flag() {
        let private: IpAddr = "10.1.2.3".parse().unwrap();
        // Default: private addresses are refused (empty → connection fails).
        assert!(ssrf_filter_addrs(vec![private], false).is_empty());
        // Only when the operator opts in are they allowed.
        assert_eq!(ssrf_filter_addrs(vec![private], true).len(), 1);
    }

    /// One-shot loopback HTTP server that replies with `body`, returning its
    /// port. Lets us exercise `read_body_capped` against a real
    /// `reqwest::Response` stream.
    async fn spawn_oneshot_http(body: Vec<u8>) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.flush().await;
            }
        });
        port
    }

    #[tokio::test]
    async fn read_body_capped_rejects_oversized_body() {
        // A body larger than the cap must error rather than buffer whole — the
        // guard against a hostile server OOMing the fetch path.
        let port = spawn_oneshot_http(vec![b'x'; 8192]).await;
        let resp = reqwest::get(format!("http://127.0.0.1:{port}/"))
            .await
            .unwrap();
        let err = read_body_capped(resp, 64)
            .await
            .expect_err("oversized body must be rejected");
        assert!(
            err.to_string().contains("too large"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn read_body_capped_returns_body_under_cap() {
        // Control case: a body under the cap is returned intact.
        let port = spawn_oneshot_http(b"hello world".to_vec()).await;
        let resp = reqwest::get(format!("http://127.0.0.1:{port}/"))
            .await
            .unwrap();
        let out = read_body_capped(resp, 1024).await.unwrap();
        assert_eq!(out, b"hello world");
    }

    #[test]
    fn ssrf_filter_addrs_use_zero_port() {
        // Port 0 — hyper's HTTP connector overrides it with the destination port.
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let out = ssrf_filter_addrs(vec![public], false);
        assert_eq!(out[0].port(), 0);
    }

    #[test]
    fn html_to_text_strips_tags() {
        let html = r#"<html><body><p>This is <b>bold</b> and <i>italic</i>.</p></body></html>"#;
        let text = html_to_text(html);
        assert!(text.contains("bold") && text.contains("italic"));
    }

    #[test]
    fn html_to_text_handles_empty() {
        let text = html_to_text("");
        assert!(text.is_empty() || text.trim().is_empty());
    }

    #[test]
    fn collapse_whitespace_works() {
        assert_eq!(collapse_whitespace("  hello   world  "), "hello world");
    }

    #[test]
    fn format_results_empty() {
        let results: Vec<SearchResult> = vec![];
        let output = format_results("test", &results);
        assert_eq!(output, "No search results found for: test");
    }

    #[test]
    fn collect_search_results_maps_keys_and_caps() {
        // More items than the cap, with provider-specific key names and one
        // entry missing the snippet key (should fall back to empty string).
        let raw = serde_json::Value::Array(
            (0..MAX_SEARCH_RESULTS + 3)
                .map(|i| {
                    let mut obj =
                        serde_json::json!({"t": format!("title{i}"), "u": format!("https://{i}")});
                    if i != 1 {
                        obj["s"] = serde_json::json!(format!("snippet{i}"));
                    }
                    obj
                })
                .collect(),
        );
        let results = collect_search_results(raw.as_array(), "t", "u", "s");
        assert_eq!(results.len(), MAX_SEARCH_RESULTS, "truncated to cap");
        assert_eq!(results[0].title, "title0");
        assert_eq!(results[0].url, "https://0");
        assert_eq!(results[0].snippet, "snippet0");
        // Missing snippet key resolves to empty, not a panic.
        assert_eq!(results[1].snippet, "");
    }

    #[test]
    fn collect_search_results_none_is_empty() {
        let absent = serde_json::Value::Null;
        let results = collect_search_results(absent.as_array(), "title", "url", "snippet");
        assert!(results.is_empty());
    }

    #[test]
    fn format_results_with_items() {
        let results = vec![
            SearchResult {
                title: "First Result".into(),
                url: "https://example.com/1".into(),
                snippet: "A snippet".into(),
            },
            SearchResult {
                title: "Second Result".into(),
                url: "https://example.com/2".into(),
                snippet: "Another snippet".into(),
            },
        ];
        let output = format_results("rust", &results);
        assert!(output.contains("Search results for \"rust\""));
        assert!(output.contains("1. First Result"));
        assert!(output.contains("URL: https://example.com/1"));
        assert!(output.contains("2. Second Result"));
        assert!(output.contains("A snippet"));
    }

    fn web_config(provider: &str) -> WebConfig {
        WebConfig {
            enabled: true,
            search_provider: provider.into(),
            search_api_key_env: None,
            search_cache_ttl_secs: 3600,
        }
    }

    /// An explicitly configured provider must win even when API keys for
    /// higher-priority providers are present — auto-detection only runs
    /// for `"auto"`.
    /// Point every provider at one mock server. Tavily/Serper/Brave share
    /// the path shape of their real APIs so the mounted routes read like
    /// the production ones.
    fn endpoints_for(server: &wiremock::MockServer) -> SearchEndpoints {
        SearchEndpoints {
            duckduckgo: format!("{}/html/", server.uri()),
            tavily: format!("{}/tavily/search", server.uri()),
            serper: format!("{}/serper/search", server.uri()),
            brave: format!("{}/brave/search", server.uri()),
        }
    }

    const DDG_RESULTS_HTML: &str = r#"<html><body>
        <div class="result"><a class="result__a" href="https://example.org/a">Alpha page</a>
          <div class="result__snippet">first snippet</div></div>
        <div class="result"><a class="result__a" href="https://example.org/b">Beta page</a>
          <div class="result__snippet">second snippet</div></div>
    </body></html>"#;

    fn no_keys(_: &str) -> Option<String> {
        None
    }

    fn tavily_key(var: &str) -> Option<String> {
        (var == "TAVILY_API_KEY").then(|| "tvly-test".to_string())
    }

    #[tokio::test]
    async fn duckduckgo_non_success_status_is_an_error_not_an_empty_result() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/html/"))
            .respond_with(ResponseTemplate::new(403).set_body_string("<html>blocked</html>"))
            .mount(&server)
            .await;

        let err = web_search_with(
            "rust",
            &web_config("duckduckgo"),
            &endpoints_for(&server),
            &no_keys,
        )
        .await
        .expect_err("a 403 must not parse to 'no results found'");
        assert!(err.to_string().contains("HTTP 403"), "got: {err:#}");
        let typed = err
            .downcast_ref::<SearchHttpError>()
            .expect("typed status error");
        assert_eq!(typed.status.as_u16(), 403);
    }

    #[tokio::test]
    async fn duckduckgo_challenge_page_with_2xx_is_an_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/html/"))
            .respond_with(ResponseTemplate::new(202).set_body_string(
                r#"<html><body><div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div></body></html>"#,
            ))
            .mount(&server)
            .await;

        let err = web_search_with(
            "rust",
            &web_config("duckduckgo"),
            &endpoints_for(&server),
            &no_keys,
        )
        .await
        .expect_err("a challenge page parses to zero results and must surface as an error");
        assert!(err.to_string().contains("challenge"), "got: {err:#}");
    }

    #[tokio::test]
    async fn duckduckgo_results_are_counted_so_empty_pages_are_distinguishable() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/html/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(DDG_RESULTS_HTML))
            .mount(&server)
            .await;
        let outcome = web_search_with(
            "rust",
            &web_config("duckduckgo"),
            &endpoints_for(&server),
            &no_keys,
        )
        .await
        .expect("results page");
        assert_eq!(outcome.result_count, 2);
        assert!(!outcome.is_empty());
        assert!(outcome.fallback_from.is_none());
        assert!(outcome.text.contains("Alpha page"), "got: {}", outcome.text);
    }

    #[tokio::test]
    async fn auto_mode_falls_back_to_duckduckgo_when_keyed_provider_fails_on_quota() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/tavily/search"))
            .respond_with(ResponseTemplate::new(402).set_body_string(r#"{"detail":"quota"}"#))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/html/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(DDG_RESULTS_HTML))
            .expect(1)
            .mount(&server)
            .await;

        let outcome = web_search_with(
            "rust",
            &web_config("auto"),
            &endpoints_for(&server),
            &tavily_key,
        )
        .await
        .expect("fallback must rescue a quota failure");
        assert_eq!(outcome.result_count, 2);
        assert!(outcome.text.contains("Alpha page"), "got: {}", outcome.text);
        let from = outcome
            .fallback_from
            .as_deref()
            .expect("labelled as a fallback");
        assert!(
            from.contains("Tavily") && from.contains("402"),
            "got: {from}"
        );
        assert!(
            outcome
                .text
                .starts_with("[fallback: Tavily returned HTTP 402"),
            "the model must see the fallback label: {}",
            outcome.text
        );
    }

    /// A malformed request (400) would fail identically on any provider, and
    /// an explicitly chosen provider is the operator's decision: neither
    /// falls back. The DuckDuckGo mock expects zero hits in both cases.
    #[tokio::test]
    async fn no_fallback_for_request_errors_or_explicit_providers() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for (config, status) in [(web_config("auto"), 400), (web_config("tavily"), 402)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/tavily/search"))
                .respond_with(ResponseTemplate::new(status).set_body_string("bad"))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/html/"))
                .respond_with(ResponseTemplate::new(200).set_body_string(DDG_RESULTS_HTML))
                .expect(0)
                .mount(&server)
                .await;

            let err = web_search_with("rust", &config, &endpoints_for(&server), &tavily_key)
                .await
                .expect_err("must surface the provider's own failure");
            assert!(
                err.to_string().contains(&format!("HTTP {status}")),
                "provider={} got: {err:#}",
                config.search_provider
            );
            assert!(
                !err.to_string().contains("DuckDuckGo"),
                "provider={} must not fall back: {err:#}",
                config.search_provider
            );
            server.verify().await;
        }
    }

    #[test]
    fn fallback_worthy_statuses_are_credential_quota_rate_and_server_errors() {
        let cases = [
            (401, true),
            (402, true),
            (403, true),
            (429, true),
            (500, true),
            (503, true),
            (400, false),
            (404, false),
            (422, false),
        ];
        for (code, want) in cases {
            let err = SearchHttpError {
                provider: "Tavily".into(),
                status: reqwest::StatusCode::from_u16(code).unwrap(),
                body: String::new(),
            };
            assert_eq!(err.is_fallback_worthy(), want, "status {code}");
        }
    }

    #[test]
    fn explicit_provider_beats_available_keys() {
        let config = web_config("duckduckgo");
        assert_eq!(resolve_provider_with(&config, |_| true), "duckduckgo");
    }

    /// Auto-detect priority: Tavily > Serper > Brave > DuckDuckGo, decided
    /// by which API keys exist. Deterministic via the injected env lookup —
    /// the old env-reading version of this test could not pin the fallback
    /// row without racing other tests on process env vars.
    #[test]
    fn auto_detect_follows_key_priority_order() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["TAVILY_API_KEY", "SERPER_API_KEY", "BRAVE_SEARCH_API_KEY"],
                "tavily",
            ),
            (&["SERPER_API_KEY", "BRAVE_SEARCH_API_KEY"], "serper"),
            (&["BRAVE_SEARCH_API_KEY"], "brave"),
            (&[], "duckduckgo"),
        ];
        let config = web_config("auto");
        for (available, expected) in cases {
            assert_eq!(
                resolve_provider_with(&config, |var| available.contains(&var)),
                *expected,
                "keys {available:?} must resolve to {expected}"
            );
        }
    }
}
