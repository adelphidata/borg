//! A reload that removes an MCP server waiting for a deferred start retry
//! cancels that retry.
//!
//! Its own test binary: the reload rewrites process-wide MCP state, which
//! would cancel the retries other tests in a shared binary are waiting on.

#![allow(clippy::expect_used, clippy::field_reassign_with_default)]

use std::collections::HashMap;

use cortex::config::{Config, HttpAuthSpec, McpServerConfig, TransportSpec};
use cortex::mcp_clients;
use mcp::manifest::ToolFilter;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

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

/// A server the operator removes while it waits for a deferred retry stays
/// gone, even for a turn still holding the config from before the reload.
#[tokio::test]
async fn a_reload_that_removes_a_failed_server_cancels_its_retry() {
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
        .insert("removed".into(), http_server(&server));
    mcp_clients::initialize(&cfg)
        .await
        .expect("initialize tolerates a failing server");
    let after_start = server.received_requests().await.expect("recorded").len();

    let mut without = cfg.clone();
    without.mcp.servers.remove("removed");
    mcp_clients::reload_from_config(&without)
        .await
        .expect("reload");

    // The stale config still lists the server; the retry must not start it.
    mcp_clients::retry_deferred_starts(
        &cfg,
        std::time::Instant::now() + std::time::Duration::from_secs(3600),
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let after_retry = server.received_requests().await.expect("recorded").len();
    assert_eq!(
        after_retry, after_start,
        "a removed server was contacted again"
    );
}
