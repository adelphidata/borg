//! End-to-end test for streamable-HTTP MCP startup retry.
//!
//! A transient `5xx`/`429` during `initialize` used to permanently fail the
//! server until a daemon restart. The startup path now retries by recreating
//! the transport, bounded by `mcp.startup_max_retries`. This drives the real
//! `mcp_clients::initialize` path against a wiremock server that always 503s and
//! asserts the loop made exactly `1 + startup_max_retries` attempts (each a
//! fresh transport → fresh POST), then gave up cleanly without registering the
//! server. The happy "retry-then-succeed" handshake is covered by the
//! `ScriptedTransport` cases in `mcp_integration.rs`; here we pin the retry
//! count and transport recreation, which a static fixture can't fake.

#![allow(clippy::expect_used, clippy::field_reassign_with_default)]

use std::collections::HashMap;

use cortex::config::{Config, HttpAuthSpec, McpServerConfig, TransportSpec};
use cortex::mcp_clients;
use mcp::manifest::ToolFilter;
use serde_json::{json, Value};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn http_server(server: &MockServer) -> McpServerConfig {
    McpServerConfig {
        enabled: true,
        transport: TransportSpec::Http {
            url: format!("{}/mcp", server.uri()),
            headers: HashMap::new(),
            auth: HttpAuthSpec::None,
            client_cert: None,
            client_key: None,
            ca_cert: None,
        },
        connect_timeout_ms: 2_000,
        call_timeout_ms: 2_000,
        rate_limit_per_minute: 60,
        rate_limit_burst: 10,
        tools: ToolFilter::default(),
        cache_tools: true,
    }
}

#[tokio::test]
async fn http_startup_retries_transient_503_up_to_the_configured_bound() {
    let server = MockServer::start().await;
    // Every POST is a transient 503 — the retry loop should keep recreating the
    // transport and re-`initialize`-ing until the bound is hit.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let mut cfg = Config::default();
    cfg.mcp.enabled = true;
    // wiremock binds loopback + plaintext; allow both so the URL policy admits it.
    cfg.mcp.allow_plaintext_http = true;
    cfg.mcp.allow_local_network = true;
    cfg.mcp.startup_max_retries = 2; // → 3 attempts (1 + 2 retries)
    cfg.mcp.startup_retry_base_ms = 1; // keep the backoff negligible for the test

    cfg.mcp.servers.insert("flaky".into(), http_server(&server));

    // initialize() logs + continues per-server, so a failing server is Ok(()).
    mcp_clients::initialize(&cfg)
        .await
        .expect("initialize tolerates a failing server");

    let requests = server
        .received_requests()
        .await
        .expect("wiremock records requests");
    assert_eq!(
        requests.len(),
        3,
        "startup should attempt initialize exactly 1 + startup_max_retries times \
         (each a recreated transport), got {} POSTs",
        requests.len()
    );

    // A server that never completed startup must register no tools.
    assert!(
        !mcp_clients::tool_definitions()
            .iter()
            .any(|t| t.function.name.contains("flaky")),
        "a server that failed every startup attempt must not register tools"
    );
}

/// A server that was down when the daemon started comes back on a later turn
/// without a reload: the failed start is deferred, and the turn that finds it
/// due starts it again in the background.
#[tokio::test]
async fn a_transiently_failed_http_server_starts_on_a_later_turn() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).expect("JSON-RPC body");
            let result = match body["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "back", "version": "0.1"},
                }),
                Some("tools/list") => json!({"tools": [{
                    "name": "ping_back",
                    "description": "answers once the server is up",
                    "inputSchema": {"type": "object", "properties": {}},
                }]}),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
        })
        .with_priority(2)
        .mount(&server)
        .await;

    let mut cfg = Config::default();
    cfg.mcp.enabled = true;
    cfg.mcp.allow_plaintext_http = true;
    cfg.mcp.allow_local_network = true;
    cfg.mcp.startup_max_retries = 0;
    cfg.mcp
        .servers
        .insert("comeback".into(), http_server(&server));
    let has_tool = || {
        mcp_clients::tool_definitions()
            .iter()
            .any(|t| t.function.name.contains("ping_back"))
    };

    mcp_clients::initialize(&cfg)
        .await
        .expect("initialize tolerates a failing server");
    assert!(!has_tool(), "the first start met the 503");

    // A turn before the back-off has passed leaves the server alone.
    let now = std::time::Instant::now();
    mcp_clients::retry_deferred_starts(&cfg, now);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!has_tool(), "retried before its back-off");

    mcp_clients::retry_deferred_starts(&cfg, now + std::time::Duration::from_secs(3600));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !has_tool() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        has_tool(),
        "the deferred retry should have started the server"
    );
}

/// A turn holding a config that predates the server (it was added by a reload
/// the session has not picked up) skips its retry and leaves it for a turn
/// that knows the server, instead of cancelling it.
#[tokio::test]
async fn a_turn_with_an_older_config_leaves_the_retry_for_a_later_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let mut cfg = Config::default();
    cfg.mcp.enabled = true;
    cfg.mcp.allow_plaintext_http = true;
    cfg.mcp.allow_local_network = true;
    cfg.mcp.startup_max_retries = 0;
    cfg.mcp
        .servers
        .insert("added-later".into(), http_server(&server));
    mcp_clients::initialize(&cfg)
        .await
        .expect("initialize tolerates a failing server");
    let requests = || async { server.received_requests().await.expect("recorded").len() };
    let after_start = requests().await;

    let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    let mut older = cfg.clone();
    older.mcp.servers.remove("added-later");
    mcp_clients::retry_deferred_starts(&older, later);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        requests().await,
        after_start,
        "a config without the server started it"
    );

    mcp_clients::retry_deferred_starts(&cfg, later);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while requests().await == after_start && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        requests().await > after_start,
        "the retry was cancelled, not skipped"
    );
}
