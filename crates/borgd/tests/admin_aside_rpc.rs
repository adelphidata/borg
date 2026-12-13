//! `Admin.AskAside`: the `/btw` side question from the web and desktop.
//!
//! Spec: the answer comes from one tool-less model call that sees the
//! conversation so far and the question; nothing is written to the
//! conversation; an empty question and a failed call come back as errors the
//! composer can show in plain words.
//!
//! Drives a real `AdminSvc` over a UDS against a wiremock model.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::await_holding_lock)]

use borgd::daemon::bind_uds;
use borgd::grpc::admin::AdminSvc;
use borgd::session::SessionRegistry;
use cortex::db::Database;
use protocols::admin::admin_client::AdminClient;
use protocols::admin::admin_server::AdminServer;
use protocols::admin::AsideRequest;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

static SERIAL: Mutex<()> = Mutex::new(());

const KEY_ENV: &str = "BORG_TEST_ASIDE_KEY";
const SESSION: &str = "aside-session";

struct Harness {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    model: MockServer,
    _shutdown: oneshot::Sender<()>,
}

async fn start() -> Harness {
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: tests in this binary are serialized via SERIAL.
    unsafe {
        std::env::set_var("BORG_HOME", tmp.path());
        std::env::set_var(KEY_ENV, "test-key");
    }
    let model = MockServer::start().await;
    let db = Database::open().await.expect("db");
    for (key, value) in [
        ("provider", "openai".to_string()),
        ("model", "test-model".to_string()),
        (
            "llm.base_url",
            format!("{}/v1/chat/completions", model.uri()),
        ),
        ("llm.api_key_env", KEY_ENV.to_string()),
        ("llm.max_retries", "0".to_string()),
    ] {
        db.set_setting(key, &value).await.expect("setting");
    }
    db.upsert_session(SESSION, 0, 0, 0, "test-model", "test")
        .await
        .expect("session");
    for (role, text) in [
        ("user", "Ship the release on Friday, not Thursday."),
        ("assistant", "Noted: the release moves to Friday."),
    ] {
        db.insert_message(SESSION, role, Some(text), None, None, None, None)
            .await
            .expect("message");
    }

    let socket = tmp.path().join("borgd.sock");
    let stream = UnixListenerStream::new(bind_uds(&socket).expect("bind_uds"));
    let admin = AdminSvc::new(SessionRegistry::new());
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(AdminServer::new(admin))
            .serve_with_incoming_shutdown(stream, async {
                let _ = rx.await;
            })
            .await;
    });
    let started = std::time::Instant::now();
    while UnixStream::connect(&socket).await.is_err() {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "daemon UDS never became connectable"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Harness {
        _tmp: tmp,
        socket,
        model,
        _shutdown: tx,
    }
}

async fn client(h: &Harness) -> AdminClient<Channel> {
    let p = h.socket.clone();
    let channel = Endpoint::try_from(protocols::TONIC_UDS_PLACEHOLDER_URL)
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let p = p.clone();
            async move {
                let s = UnixStream::connect(&p).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(s))
            }
        }))
        .await
        .unwrap();
    AdminClient::new(channel)
}

/// `run_btw` streams, so the model answers in server-sent events.
fn reply(text: &str) -> ResponseTemplate {
    let chunk = |delta: serde_json::Value, finish: serde_json::Value| {
        serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        })
    };
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        chunk(
            serde_json::json!({ "role": "assistant", "content": text }),
            serde_json::Value::Null
        ),
        chunk(serde_json::json!({}), serde_json::json!("stop")),
    );
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

async fn message_count() -> usize {
    Database::open()
        .await
        .unwrap()
        .load_session_lineage_rows(SESSION)
        .await
        .unwrap()
        .len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aside_is_answered_from_the_conversation_and_leaves_it_alone() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply("Friday."))
        .mount(&h.model)
        .await;
    let mut admin = client(&h).await;
    let before = message_count().await;

    let answer = admin
        .ask_aside(AsideRequest {
            session_id: SESSION.into(),
            question: "  which day did we pick?  ".into(),
        })
        .await
        .expect("answered")
        .into_inner()
        .answer;
    assert_eq!(answer, "Friday.");

    // The model saw the conversation and the question, and was offered no
    // tools.
    let requests = h.model.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let sent = body["messages"].to_string();
    assert!(sent.contains("Ship the release on Friday"), "{sent}");
    assert!(sent.contains("which day did we pick?"), "{sent}");
    assert!(
        body.get("tools")
            .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty)),
        "an aside has no tools: {body}"
    );
    // Nothing was written to the conversation.
    assert_eq!(message_count().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_question_and_a_failed_call_are_refused_in_plain_words() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string("invalid api key"))
        .mount(&h.model)
        .await;
    let mut admin = client(&h).await;

    let empty = admin
        .ask_aside(AsideRequest {
            session_id: SESSION.into(),
            question: "   ".into(),
        })
        .await
        .expect_err("an empty question is refused");
    assert_eq!(empty.code(), tonic::Code::InvalidArgument);
    assert!(empty.message().contains("/btw"), "{}", empty.message());
    assert!(
        h.model.received_requests().await.unwrap().is_empty(),
        "no model call for an empty question"
    );

    let failed = admin
        .ask_aside(AsideRequest {
            session_id: SESSION.into(),
            question: "which day?".into(),
        })
        .await
        .expect_err("a refused key fails the aside");
    assert_eq!(failed.code(), tonic::Code::Unavailable);
    assert!(!failed.message().is_empty());
}

/// The body of the one model request, as text.
async fn sent_messages(h: &Harness) -> String {
    let requests = h.model.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    body["messages"].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aside_with_no_session_reads_no_other_conversation() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply("No idea."))
        .mount(&h.model)
        .await;
    let mut admin = client(&h).await;

    admin
        .ask_aside(AsideRequest {
            session_id: String::new(),
            question: "which day did we pick?".into(),
        })
        .await
        .expect("answered");

    // SESSION is the most recent conversation; an empty id must not borrow it.
    let sent = sent_messages(&h).await;
    assert!(!sent.contains("Ship the release"), "{sent}");
    assert!(sent.contains("which day did we pick?"), "{sent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aside_reads_the_compacted_conversation_not_the_raw_log() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start().await;
    let db = Database::open().await.unwrap();
    let rows = db.load_session_lineage_rows(SESSION).await.unwrap();
    let first = rows.first().expect("seeded rows").id;
    let tail = db
        .insert_message(
            SESSION,
            "user",
            Some("And the changelog?"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    db.append_compaction_checkpoint(
        SESSION,
        first,
        tail - 1,
        "Release day settled as Friday.",
        "test-model",
    )
    .await
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply("Friday."))
        .mount(&h.model)
        .await;
    let mut admin = client(&h).await;

    admin
        .ask_aside(AsideRequest {
            session_id: SESSION.into(),
            question: "which day?".into(),
        })
        .await
        .expect("answered");

    let sent = sent_messages(&h).await;
    assert!(sent.contains("Release day settled as Friday."), "{sent}");
    assert!(sent.contains("And the changelog?"), "{sent}");
    assert!(!sent.contains("Ship the release on Friday"), "{sent}");
}
