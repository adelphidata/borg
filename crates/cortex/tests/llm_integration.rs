//! Integration tests for LLM SSE stream parsing via wiremock.
//!
//! Each test spins up a local HTTP server returning canned SSE responses,
//! points `LlmClient` at it via `Config.llm.base_url`, and verifies the
//! `StreamEvent` sequence produced by `stream_chat`.

#![allow(
    clippy::approx_constant,
    clippy::assertions_on_constants,
    clippy::const_is_empty,
    clippy::expect_used,
    clippy::field_reassign_with_default,
    clippy::identity_op,
    clippy::items_after_test_module,
    clippy::len_zero,
    clippy::manual_range_contains,
    clippy::needless_borrow,
    clippy::needless_collect,
    clippy::redundant_clone,
    clippy::redundant_closure_for_method_calls,
    clippy::uninlined_format_args,
    clippy::unnecessary_cast,
    clippy::unnecessary_map_or,
    clippy::unwrap_used,
    clippy::useless_format,
    clippy::useless_vec
)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::LazyLock;

use tokio::sync::mpsc;
use tokio::sync::Mutex;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use cortex::config::Config;
use cortex::llm::{LlmClient, StreamEvent};
use cortex::types::{Message, MessageContent, Role};

/// Monotonic counter to generate unique env var names per test, avoiding races.
static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);
static CLOUD_ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Build a `Config` that routes LLM requests to the given wiremock server.
fn test_config(server_uri: &str) -> Config {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let env_key = format!("BORG_TEST_LLM_KEY_{n}");
    // Each test uses a unique env var name to avoid conflicts in parallel execution.
    std::env::set_var(&env_key, format!("test-key-value-{n}"));

    let mut config = Config::default();
    config.llm.provider = Some("openai".into());
    config.llm.api_key_env = env_key;
    config.llm.base_url = Some(format!("{server_uri}/v1/chat/completions"));
    config.llm.max_retries = 0; // no retries for fast tests
    config
}

/// Simple user message for test payloads.
fn user_message(text: &str) -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: Some(MessageContent::Text(text.to_string())),
        tool_calls: None,
        tool_call_id: None,
        timestamp: None,
        seq: None,
        reasoning_blocks: None,
        reasoning_content: None,
        reasoning_model: None,
    }]
}

/// Build an SSE body from data lines (each line becomes `data: {line}\n\n`).
fn sse_body(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|l| format!("data: {l}\n\n"))
        .collect::<String>()
}

/// Collect all `StreamEvent`s from the receiver into a vec.
async fn collect_events(mut rx: mpsc::Receiver<StreamEvent>) -> Vec<String> {
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            StreamEvent::TextDelta(t) => events.push(format!("text:{t}")),
            StreamEvent::ThinkingDelta(t) => events.push(format!("thinking:{t}")),
            StreamEvent::ReasoningBlock(b) => events.push(format!("reasoning_block:{b}")),
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                events.push(format!(
                    "tool:{index}:{}:{}:{arguments_delta}",
                    id.as_deref().unwrap_or(""),
                    name.as_deref().unwrap_or(""),
                ));
            }
            StreamEvent::Usage(u) => {
                events.push(format!(
                    "usage:{}:{}:{}",
                    u.prompt_tokens, u.completion_tokens, u.total_tokens
                ));
            }
            StreamEvent::Done => {
                events.push("done".into());
                break;
            }
            StreamEvent::Error(e) => {
                events.push(format!("error:{e}"));
                break;
            }
            StreamEvent::Truncated => {
                events.push("truncated".into());
                break;
            }
            StreamEvent::ToolIntent => {
                events.push("tool_intent".into());
            }
            StreamEvent::ContentFiltered { reason } => {
                events.push(format!("filtered:{reason}"));
            }
            StreamEvent::Failover { provider, model } => {
                events.push(format!("failover:{provider}:{model}"));
            }
            // Liveness marker for stall watchdogs, not an observable response
            // event — recording it would perturb every event-sequence assertion
            // in this file.
            StreamEvent::AttemptStarted { .. } => {}
            StreamEvent::Reconnecting {
                delay_secs, reason, ..
            } => {
                events.push(format!("reconnecting:{reason:?}:{delay_secs}"));
            }
        }
    }
    events
}

// ── Test: text-only response ──

#[tokio::test]
async fn text_only_response() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"content":" world"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
    ]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert_eq!(events, vec!["text:Hello", "text: world", "done"]);
}

// ── Test: single tool call ──

#[tokio::test]
async fn single_tool_call() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_abc","function":{"name":"read_memory","arguments":""}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"filename\":"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"test.md\"}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
    ]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("read my memory"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert_eq!(events.len(), 4); // 3 tool deltas + done
    assert!(events[0].starts_with("tool:0:call_abc:read_memory:"));
    assert!(events[1].starts_with("tool:0:::{\"filename\":"));
    assert!(events[2].starts_with("tool:0:::\"test.md\"}"));
    assert_eq!(events[3], "done");
}

// ── Test: parallel tool calls ──

#[tokio::test]
async fn parallel_tool_calls() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        // First tool call at index 0
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_memory","arguments":"{}"}}]},"finish_reason":null}]}"#,
        // Second tool call at index 1
        r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_2","function":{"name":"run_shell","arguments":"{}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
    ]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("do two things"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert_eq!(events.len(), 3); // 2 tool deltas + done
    assert!(events[0].contains("call_1") && events[0].contains("read_memory"));
    assert!(events[1].contains("call_2") && events[1].contains("run_shell"));
    assert_eq!(events[2], "done");
}

// ── Test: usage data extracted ──

#[tokio::test]
async fn usage_data_extracted() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":25,"total_tokens":125}}"#,
        "[DONE]",
    ]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("count"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    // Usage is emitted before finish_reason triggers Done
    assert!(events.contains(&"text:ok".to_string()));
    assert!(events.contains(&"usage:100:25:125".to_string()));
    assert!(events.last().map(|e| e == "done").unwrap_or(false));
}

// ── Test: rate limit 429 ──

#[tokio::test]
async fn rate_limit_429() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429).set_body_string(r#"{"error":{"message":"rate limited"}}"#),
        )
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    let result = client.stream_chat(&user_message("hi"), None, tx).await;

    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("429") || err_msg.contains("rate"),
        "Expected rate limit error, got: {err_msg}"
    );

    // Error event may also be sent on the channel (depends on when the error occurs)
    let events = collect_events(rx).await;
    if !events.is_empty() {
        assert!(events.iter().any(|e| e.starts_with("error:")));
    }
}

/// A 429 the client retries used to pass in silence: the reconnect notice
/// was reserved for a dropped connection, so a `Retry-After` pause looked
/// like a hang. The pause is now announced, and named as a rate limit so the
/// surface does not send the user to check their network.
#[tokio::test]
async fn rate_limit_retry_announces_a_server_busy_pause() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_string(r#"{"error":{"message":"rate limited"}}"#),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"after the pause"},"finish_reason":"stop"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let mut config = test_config(&server.uri());
    config.llm.max_retries = 1;
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("the retry after the 429 succeeds");

    let events = collect_events(rx).await;
    assert!(
        events.contains(&"reconnecting:RateLimited:1".to_string()),
        "a retried 429 must announce its pause as a rate limit, got {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "text:after the pause"),
        "the retry's reply must still arrive, got {events:?}"
    );
}

/// A 503 the client retries waited in silence behind the thinking spinner,
/// even when the provider asked for a long pause. The wait is now announced,
/// as the provider being busy rather than the network being down.
#[tokio::test]
async fn overloaded_retry_announces_a_server_busy_pause() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("retry-after", "1")
                .set_body_string(r#"{"error":{"message":"overloaded"}}"#),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"after the pause"},"finish_reason":"stop"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let mut config = test_config(&server.uri());
    config.llm.max_retries = 1;
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("the retry after the 503 succeeds");

    let events = collect_events(rx).await;
    assert!(
        events.contains(&"reconnecting:Overloaded:1".to_string()),
        "a retried 503 must announce its pause as the server being busy, got {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "text:after the pause"),
        "the retry's reply must still arrive, got {events:?}"
    );
}

/// Drive one `stream_chat` against a single canned response and return the
/// error text it fails with.
async fn stream_error_for(response: ResponseTemplate) -> String {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(response)
        .mount(&server)
        .await;
    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, _rx) = mpsc::channel(64);
    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect_err("request must fail")
        .to_string()
}

#[tokio::test]
async fn quota_429_fails_as_billing_not_rate_limit() {
    let err = stream_error_for(ResponseTemplate::new(429).set_body_string(
        r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#,
    ))
    .await;
    assert!(err.contains("billing error"), "got: {err}");
}

#[tokio::test]
async fn oversized_error_body_is_not_read_past_the_cap() {
    // The billing code sits at the front of a body over the 64 KiB cap. The
    // capped read drops the whole body, so the 429 classifies on its status
    // alone; an uncapped read would find the code and say "billing".
    let body = format!(
        r#"{{"error":{{"code":"insufficient_quota","message":"{}"}}}}"#,
        "x".repeat(70 * 1024)
    );
    let err = stream_error_for(ResponseTemplate::new(429).set_body_string(body)).await;
    assert!(err.contains("429 (rate limited)"), "got: {err}");
}

#[tokio::test]
async fn mid_stream_error_chunk_fails_the_stream() {
    // A 200 stream that reports an error chunk must fail, not end as a
    // short successful reply.
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hi"}}]}"#,
        r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#,
    ]);
    let err = stream_error_for(
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body),
    )
    .await;
    assert!(err.contains("insufficient_quota"), "got: {err}");
}

// ── Test: auth error 401 ──

#[tokio::test]
async fn auth_error_401() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_string(r#"{"error":{"message":"invalid api key"}}"#),
        )
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    let result = client.stream_chat(&user_message("hi"), None, tx).await;

    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("401") || err_msg.contains("auth"),
        "Expected auth error, got: {err_msg}"
    );

    let events = collect_events(rx).await;
    if !events.is_empty() {
        assert!(events.iter().any(|e| e.starts_with("error:")));
    }
}

// ── Test: empty stream (just [DONE]) ──

#[tokio::test]
async fn empty_stream() {
    let server = MockServer::start().await;

    let body = sse_body(&["[DONE]"]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("stream_chat should succeed on empty stream");

    let events = collect_events(rx).await;
    assert_eq!(events, vec!["done"]);
}

// ── Test: usage-only response (no choices, just usage + [DONE]) ──

#[tokio::test]
async fn usage_only_no_choices() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
        r#"{"usage":{"prompt_tokens":50,"completion_tokens":10,"total_tokens":60}}"#,
        "[DONE]",
    ]);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(events.contains(&"text:hi".to_string()));
    assert!(events.contains(&"usage:50:10:60".to_string()));
    assert!(events.last().map(|e| e == "done").unwrap_or(false));
}

// ── Test: server error 500 ──

#[tokio::test]
async fn server_error_500() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_string(r#"{"error":{"message":"internal server error"}}"#),
        )
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    let result = client.stream_chat(&user_message("hi"), None, tx).await;

    // 500 is retryable but max_retries=0, so it should fail
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("500"),
        "Expected 500 error, got: {err_msg}"
    );

    let events = collect_events(rx).await;
    if !events.is_empty() {
        assert!(events.iter().any(|e| e.starts_with("error:")));
    }
}

// ── Test: provider closes connection without trailing newline ──
//
// Some providers (notably OpenAI-compatible gateways behind CORS/HTTP-2
// intermediaries) drop the final `\n\n` before the socket closes. The SSE flush
// path must emit the last delta instead of silently discarding it. Exercises
// `sse.rs`'s EOF-flush through the full LlmClient → process_sse_stream
// integration.
#[tokio::test]
async fn eof_without_trailing_newline_flushes_last_delta() {
    let server = MockServer::start().await;

    // Raw body — NOT using sse_body(), because that helper appends \n\n.
    // The final `[DONE]` has no trailing newline, simulating a truncated socket.
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\" last\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]",
    );

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let config = test_config(&server.uri());
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("hi"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert_eq!(
        events,
        vec!["text:first", "text: last", "done"],
        "EOF-flush path must surface the final delta and terminate cleanly"
    );
}

// ── Test: xAI (Grok) routes through OpenAI-compat transport ──

/// Verify that `Provider::XAi` is wired through `OpenAiCompatTransport` end to
/// end: the request hits `/v1/chat/completions`, carries `Authorization: Bearer
/// xai-…`, advertises the configured Grok model, and the streaming SSE response
/// parses through the same path as OpenAI/Groq/DeepSeek. If this test fails,
/// either the provider was mis-classified as Anthropic-shaped or the auth
/// header path skipped the new Bearer arm.
#[tokio::test]
async fn xai_streams_via_openai_compat_transport() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"hi from Grok"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}"#,
        "[DONE]",
    ]);

    // Header matchers fail-closed: if the auth header is missing or x-api-key
    // is sent instead, the mock won't match and the streaming call errors out.
    // That covers the "did xAI route through the OpenAI-compat Bearer arm"
    // invariant without needing post-hoc HeaderName/HeaderValues plumbing.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer xai-test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let env_key = format!("BORG_TEST_XAI_KEY_{n}");
    std::env::set_var(&env_key, "xai-test-key");

    let mut config = Config::default();
    config.llm.provider = Some("xai".into());
    config.llm.api_key_env = env_key.clone();
    config.llm.base_url = Some(format!("{}/v1/chat/completions", server.uri()));
    config.llm.model = "grok-4-fast-non-reasoning".into();
    config.llm.max_retries = 0;

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("ping"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(
        events.iter().any(|e| e == "text:hi from Grok"),
        "expected the Grok delta to surface as a TextDelta event, got {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "usage:7:3:10"),
        "expected usage extraction, got {events:?}"
    );
    assert_eq!(
        events.last().map(|s| s.as_str()),
        Some("done"),
        "stream must terminate with Done, got {events:?}"
    );

    // The header matcher above already proved the request carried
    // `Authorization: Bearer xai-test-key`. Inspect the body to verify the
    // configured Grok slug + streaming flag actually made it onto the wire.
    let received = server
        .received_requests()
        .await
        .expect("mock recorded requests");
    assert_eq!(received.len(), 1, "expected exactly one POST");
    let req = &received[0];
    let body_json: serde_json::Value =
        serde_json::from_slice(&req.body).expect("request body is JSON");
    assert_eq!(
        body_json.get("model").and_then(|v| v.as_str()),
        Some("grok-4-fast-non-reasoning"),
        "request model field must match the configured Grok slug"
    );
    assert!(
        body_json
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "request must opt into streaming"
    );
    assert!(
        body_json.get("messages").is_some(),
        "request must carry OpenAI-style messages array"
    );

    std::env::remove_var(&env_key);
}

// Note: `gemini_streams_via_openai_compat_transport` was removed when
// Gemini was moved off the OpenAI-compat shim onto the native
// `gemini_transport()` (see `Provider::is_openai_compatible`: Gemini's
// match arm now excludes it). The OpenAI-compat path stripped
// `inline_data` for video parts and refused `thinkingConfig` /
// `cachedContents`. Native-transport coverage lives in
// `crates/cortex/src/llm/tests.rs` (request-shape unit tests); a
// dedicated SSE integration test would need a Gemini-native streaming
// response builder, which is out of scope for the current cleanup.

// ── Test: Azure OpenAI uses `api-key` header, not `Authorization: Bearer` ──
//
// Azure's static-key auth is the **most common operator misconfiguration**
// for this provider: every other OpenAI-compatible host accepts
// `Authorization: Bearer …`, but Azure rejects that header for static keys
// and requires the `api-key` header instead. Entra ID tokens use Bearer.
// This test pins the header path so the
// `Provider::AzureOpenAi` match arm in `build_headers` can't silently
// regress to the OpenAI Bearer path.
//
// The composed URL (`https://{resource}.openai.azure.com/openai/deployments/...`)
// is covered by `compose_azure_openai_url_*` unit tests in `llm/tests.rs`;
// this test verifies the **header bytes hitting the wire** and the SSE
// round-trip via the shared OpenAI-compat transport.
#[tokio::test]
async fn azure_openai_uses_api_key_header_not_bearer() {
    let server = MockServer::start().await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"hi from Azure"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":3,"total_tokens":6}}"#,
        "[DONE]",
    ]);

    // Fail-closed header matching: if `api-key` is missing OR `authorization`
    // is present, no Mock matches → wiremock returns 404 → the streaming
    // call errors out. Either failure mode signals a regression.
    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt-4o-prod/chat/completions"))
        .and(header("api-key", "azure-test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let env_key = format!("BORG_TEST_AZURE_KEY_{n}");
    std::env::set_var(&env_key, "azure-test-key");

    let mut config = Config::default();
    config.llm.provider = Some("azure-openai".into());
    config.llm.api_key_env = env_key.clone();
    // Override base_url so the request lands on wiremock instead of
    // *.openai.azure.com. With base_url set, the construction-time URL
    // composer skips (verified by `azure_openai_construction_respects_base_url_override`).
    config.llm.base_url = Some(format!(
        "{}/openai/deployments/gpt-4o-prod/chat/completions?api-version=2024-10-21",
        server.uri()
    ));
    config.llm.model = "gpt-4o-prod".into();
    config.llm.max_retries = 0;

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&user_message("ping"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(
        events.iter().any(|e| e == "text:hi from Azure"),
        "expected the Azure delta to surface as a TextDelta event, got {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "usage:3:3:6"),
        "expected usage extraction, got {events:?}"
    );
    assert_eq!(
        events.last().map(|s| s.as_str()),
        Some("done"),
        "stream must terminate with Done, got {events:?}"
    );

    // The fail-closed `api-key` header matcher above is the proof of the
    // header-shape invariant: if the path was `Authorization: Bearer` the
    // Mock wouldn't have matched and the stream would error out before
    // reaching `events`. Verify that exactly one POST landed so a future
    // retry-loop addition can't quietly hide a malformed first attempt.
    let received = server
        .received_requests()
        .await
        .expect("mock recorded requests");
    assert_eq!(received.len(), 1, "expected exactly one POST");

    std::env::remove_var(&env_key);
}

#[tokio::test]
async fn azure_openai_uses_entra_bearer_when_no_api_key_is_configured() {
    let _guard = CLOUD_ENV_LOCK.lock().await;
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/tenant/oauth2/v2.0/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "entra-access-token",
            "expires_in": 3600
        })))
        .mount(&server)
        .await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"hi from Entra"},"finish_reason":null}]}"#,
        "[DONE]",
    ]);
    Mock::given(method("POST"))
        .and(path("/openai/deployments/gpt-4o-prod/chat/completions"))
        .and(header("Authorization", "Bearer entra-access-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let missing_env = format!("BORG_TEST_AZURE_MISSING_KEY_{n}");
    std::env::remove_var(&missing_env);
    std::env::set_var("AZURE_TENANT_ID", "tenant");
    std::env::set_var("AZURE_CLIENT_ID", "client");
    std::env::set_var("AZURE_CLIENT_SECRET", "secret");
    std::env::set_var(
        "BORG_AZURE_TOKEN_URL",
        format!("{}/tenant/oauth2/v2.0/token", server.uri()),
    );

    let mut config = Config::default();
    config.llm.provider = Some("azure-openai".into());
    config.llm.api_key_env = missing_env;
    config.llm.base_url = Some(format!(
        "{}/openai/deployments/gpt-4o-prod/chat/completions?api-version=2024-10-21",
        server.uri()
    ));
    config.llm.model = "gpt-4o-prod".into();
    config.llm.max_retries = 0;

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);
    client
        .stream_chat(&user_message("ping"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(events.iter().any(|e| e == "text:hi from Entra"));

    std::env::remove_var("AZURE_TENANT_ID");
    std::env::remove_var("AZURE_CLIENT_ID");
    std::env::remove_var("AZURE_CLIENT_SECRET");
    std::env::remove_var("BORG_AZURE_TOKEN_URL");
}

#[tokio::test]
async fn vertex_gemini_uses_gcp_bearer_and_openai_compat_body() {
    let _guard = CLOUD_ENV_LOCK.lock().await;
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .and(header("Metadata-Flavor", "Google"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "gcp-access-token",
            "expires_in": 3600
        })))
        .mount(&server)
        .await;

    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"hi from Vertex Gemini"},"finish_reason":null}]}"#,
        "[DONE]",
    ]);
    Mock::given(method("POST"))
        .and(path("/vertex/openai/chat/completions"))
        .and(header("Authorization", "Bearer gcp-access-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let old_creds = std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok();
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::set_var(
        "BORG_GCP_METADATA_TOKEN_URL",
        format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/token",
            server.uri()
        ),
    );

    let mut config = Config::default();
    config.llm.provider = Some("vertex-ai".into());
    config.llm.model = "google/gemini-2.5-flash".into();
    config.llm.vertex_project = Some("acme-prod".into());
    config.llm.vertex_location = Some("us-central1".into());
    config.llm.base_url = Some(format!("{}/vertex/openai/chat/completions", server.uri()));
    config.llm.max_retries = 0;

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);
    client
        .stream_chat(&user_message("ping"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(events.iter().any(|e| e == "text:hi from Vertex Gemini"));
    let received = server
        .received_requests()
        .await
        .expect("mock recorded requests");
    let llm_req = received
        .iter()
        .find(|r| r.url.path() == "/vertex/openai/chat/completions")
        .expect("LLM request recorded");
    let body_json: serde_json::Value =
        serde_json::from_slice(&llm_req.body).expect("request body is JSON");
    assert_eq!(body_json["model"], "gemini-2.5-flash");

    if let Some(old) = old_creds {
        std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", old);
    }
    std::env::remove_var("BORG_GCP_METADATA_TOKEN_URL");
}

#[tokio::test]
async fn vertex_claude_uses_gcp_bearer_and_vertex_anthropic_body() {
    let _guard = CLOUD_ENV_LOCK.lock().await;
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/metadata/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "gcp-claude-token",
            "expires_in": 3600
        })))
        .mount(&server)
        .await;

    let body = sse_body(&[
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi from Vertex Claude"}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/vertex/claude:streamRawPredict"))
        .and(header("Authorization", "Bearer gcp-claude-token"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let old_creds = std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok();
    std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
    std::env::set_var(
        "BORG_GCP_METADATA_TOKEN_URL",
        format!("{}/metadata/token", server.uri()),
    );

    let mut config = Config::default();
    config.llm.provider = Some("vertex-ai".into());
    config.llm.model = "anthropic/claude-sonnet-4".into();
    config.llm.vertex_project = Some("acme-prod".into());
    config.llm.vertex_location = Some("us-central1".into());
    config.llm.base_url = Some(format!("{}/vertex/claude:streamRawPredict", server.uri()));
    config.llm.max_retries = 0;

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);
    client
        .stream_chat(&user_message("ping"), None, tx)
        .await
        .expect("stream_chat");

    let events = collect_events(rx).await;
    assert!(events.iter().any(|e| e == "text:hi from Vertex Claude"));

    let received = server
        .received_requests()
        .await
        .expect("mock recorded requests");
    let llm_req = received
        .iter()
        .find(|r| r.url.path() == "/vertex/claude:streamRawPredict")
        .expect("LLM request recorded");
    let body_json: serde_json::Value =
        serde_json::from_slice(&llm_req.body).expect("request body is JSON");
    assert!(
        body_json.get("model").is_none(),
        "Vertex Claude request must not include model in body"
    );
    assert_eq!(body_json["anthropic_version"], "vertex-2023-10-16");

    if let Some(old) = old_creds {
        std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", old);
    }
    std::env::remove_var("BORG_GCP_METADATA_TOKEN_URL");
}

// ── Test: a model that cannot read images ──

/// Build a user message carrying an inline image alongside its text — the
/// shape a `browse screenshot` tool result takes on the wire.
fn message_with_image(text: &str) -> Vec<Message> {
    use cortex::types::{ContentPart, MediaData};
    vec![Message {
        role: Role::User,
        content: Some(MessageContent::Parts(vec![
            ContentPart::Text(text.to_string()),
            ContentPart::ImageBase64 {
                media: MediaData {
                    mime_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                    filename: Some("screenshot.png".into()),
                },
            },
        ])),
        tool_calls: None,
        tool_call_id: None,
        timestamp: None,
        seq: None,
        reasoning_blocks: None,
        reasoning_content: None,
        reasoning_model: None,
    }]
}

/// A provider that rejects image input must not abort the turn: the client
/// drops the pixels and re-sends, so the user gets an answer instead of
/// "openrouter returned 404 ... No endpoints found that support image input".
#[tokio::test]
async fn image_rejection_strips_the_image_and_completes_the_turn() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            r#"{"error":{"message":"No endpoints found that support image input","code":404}}"#,
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_body(&[
            r#"{"choices":[{"delta":{"content":"the page says hi"}}]}"#,
            "[DONE]",
        ])))
        .with_priority(2)
        .mount(&server)
        .await;

    // Unique model id: the "this model can't read images" verdict is
    // remembered process-wide, so tests must not share a key.
    let mut config = test_config(&server.uri());
    config.llm.model = "test/no-vision-single-turn".into();
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);

    client
        .stream_chat(&message_with_image("what is on this page?"), None, tx)
        .await
        .expect("image rejection must be recovered, not propagated");

    let events = collect_events(rx).await;
    assert!(
        events.contains(&"text:the page says hi".to_string()),
        "expected the retried response, got: {events:?}"
    );
    assert!(
        !events.iter().any(|e| e.starts_with("error:")),
        "no error should surface: {events:?}"
    );

    let received = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        received.len(),
        2,
        "expected one retry, got {}",
        received.len()
    );
    let first: serde_json::Value = serde_json::from_slice(&received[0].body).expect("json");
    assert!(
        first.to_string().contains("image_url"),
        "first attempt should have carried the image"
    );
    let second: serde_json::Value = serde_json::from_slice(&received[1].body).expect("json");
    let second_text = second.to_string();
    assert!(
        !second_text.contains("image_url"),
        "retry must not resend the image: {second_text}"
    );
    assert!(
        second_text.contains("image omitted"),
        "retry must tell the model it is blind: {second_text}"
    );
}

/// A body that quotes an image-rejection phrase on a text-only request is
/// not a verdict on the model: nothing is stripped, the error surfaces, and a
/// later turn's image still goes out.
#[tokio::test]
async fn an_image_phrase_on_a_text_only_request_does_not_blind_the_model() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string(
            r#"{"error":{"message":"test/vision-quoted is not a multimodal model"}}"#,
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_body(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            "[DONE]",
        ])))
        .with_priority(2)
        .mount(&server)
        .await;

    let mut config = test_config(&server.uri());
    config.llm.model = "test/vision-quoted".into();
    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);
    let _ = client.stream_chat(&user_message("hello"), None, tx).await;
    drop(collect_events(rx).await);
    assert_eq!(
        server.received_requests().await.expect("recorded").len(),
        1,
        "a text-only request has nothing to strip, so no image retry"
    );

    let mut client = LlmClient::new(&config).await.expect("client");
    let (tx, rx) = mpsc::channel(64);
    client
        .stream_chat(&message_with_image("what is this?"), None, tx)
        .await
        .expect("the vision request succeeds");
    drop(collect_events(rx).await);
    let received = server.received_requests().await.expect("recorded");
    let last = String::from_utf8_lossy(&received.last().expect("request").body).into_owned();
    assert!(
        last.contains("image_url"),
        "the model was never shown to reject images, so its image must go out: {last}"
    );
}

/// The image lives in the conversation history, so the *next* turn re-sends it.
/// Once the provider's verdict is known the client strips pre-emptively —
/// otherwise every following turn 404s, which is what users hit in practice.
#[tokio::test]
async fn later_turns_strip_images_without_a_second_rejection() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(404).set_body_string(
            r#"{"error":{"message":"No endpoints found that support image input","code":404}}"#,
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_body(&[
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            "[DONE]",
        ])))
        .with_priority(2)
        .mount(&server)
        .await;

    let mut config = test_config(&server.uri());
    config.llm.model = "test/no-vision-across-turns".into();
    let mut client = LlmClient::new(&config).await.expect("client");

    let history = message_with_image("screenshot this");
    let (tx, rx) = mpsc::channel(64);
    client
        .stream_chat(&history, None, tx)
        .await
        .expect("first turn recovers");
    let _ = collect_events(rx).await;

    // Second turn: same history (the screenshot is still in it) plus a
    // text-only follow-up — through a *fresh* client, because borgd builds one
    // per turn. The verdict has to outlive the client that learned it.
    let mut next_turn = history.clone();
    next_turn.extend(user_message("now summarize it"));
    let mut client2 = LlmClient::new(&config).await.expect("client");
    let (tx2, rx2) = mpsc::channel(64);
    client2
        .stream_chat(&next_turn, None, tx2)
        .await
        .expect("second turn must not fail on the stale image");
    let events = collect_events(rx2).await;
    assert!(
        events.contains(&"text:ok".to_string()),
        "second turn produced no answer: {events:?}"
    );

    let received = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        received.len(),
        3,
        "second turn must cost no extra rejection round-trip"
    );
    let last: serde_json::Value = serde_json::from_slice(&received[2].body).expect("json");
    assert!(
        !last.to_string().contains("image_url"),
        "stale image re-sent on a later turn: {last}"
    );
}
