// Integration tests are a separate compilation unit and don't pick up the
// crate-level `cfg(test)` allow for expect/unwrap. Allowed here for the same
// reason: failed setup means the test environment itself is broken.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::type_complexity)]

//! End-to-end smoke test for the daemon's gRPC kernel. Spins a borgd server
//! against a tempdir BORG_HOME, attaches a stub session backend, and exercises
//! Open / Send / Stream / Cancel / Close / RespondToPrompt over a real UDS.
//!
//! Avoids touching the real `Database` or LLM providers — the goal is to
//! verify the daemon's transport, codec, prompt routing, and broadcast
//! fan-out under realistic transport conditions.

use async_trait::async_trait;
use borgd::daemon::bind_uds;
use borgd::grpc::session::{SessionFactory, SessionSvc};
use borgd::session::backend::SessionBackend;
use borgd::session::{SessionHost, SessionRegistry};
use cortex::agent::AgentEvent as CoreEvent;
use protocols::session::agent_event::Kind;
use protocols::session::session_client::SessionClient;
use protocols::session::session_server::SessionServer;
use protocols::session::{
    CancelRequest, CloseRequest, OpenRequest, PromptResponse, SendRequest, SessionStateRequest,
    StreamRequest,
};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::UnixListenerStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

/// Stub backend whose script is decided per-test.
struct ScriptedBackend {
    id: String,
    /// Closure-like script: takes (text, event_tx, cancel) and runs the turn.
    script: Mutex<
        Option<
            Box<
                dyn Send
                    + 'static
                    + FnMut(
                        String,
                        mpsc::Sender<CoreEvent>,
                        CancellationToken,
                    ) -> tokio::task::JoinHandle<()>,
            >,
        >,
    >,
}

impl ScriptedBackend {
    fn new<F>(id: &str, script: F) -> Arc<Self>
    where
        F: Send
            + 'static
            + FnMut(String, mpsc::Sender<CoreEvent>, CancellationToken) -> tokio::task::JoinHandle<()>,
    {
        Arc::new(Self {
            id: id.into(),
            script: Mutex::new(Some(Box::new(script))),
        })
    }
}

#[async_trait]
impl SessionBackend for ScriptedBackend {
    async fn run_turn(
        &self,
        text: String,
        _images: Vec<borgd::session::backend::InlineImage>,
        event_tx: mpsc::Sender<CoreEvent>,
        cancel: CancellationToken,
        _text_file_bridge: Option<std::sync::Arc<dyn cortex::execution_context::TextFileBridge>>,
    ) {
        // Take the script out, run it (synchronously — it spawns its own
        // task), put it back. Drop the guard before the only `.await` so the
        // future stays Send.
        let handle = {
            let mut g = self.script.lock().expect("script poisoned");
            g.as_mut().map(|s| s(text, event_tx.clone(), cancel))
        };
        match handle {
            Some(h) => {
                tokio::spawn(async move {
                    let _ = h.await;
                });
            }
            None => {
                let _ = event_tx
                    .send(CoreEvent::Error("backend exhausted".into()))
                    .await;
            }
        }
    }

    fn session_id(&self) -> &str {
        &self.id
    }

    /// Enough of a snapshot for `Session.GetState` to answer. The interesting
    /// half of that response — `turn_in_flight` — comes from the host, not
    /// from here.
    fn snapshot_state(&self) -> anyhow::Result<borgd::session::backend::SessionStateSnapshot> {
        Ok(borgd::session::backend::SessionStateSnapshot {
            agent_session_id: self.id.clone(),
            title: String::new(),
            message_count: 0,
            user_message_count: 0,
            token_estimate: 0,
            llm_provider: String::new(),
            llm_model: String::new(),
            collab_mode: String::new(),
        })
    }
}

struct StubFactory {
    next: Mutex<Option<Arc<dyn SessionBackend>>>,
}

impl StubFactory {
    fn new(backend: Arc<dyn SessionBackend>) -> Arc<Self> {
        Arc::new(Self {
            next: Mutex::new(Some(backend)),
        })
    }
}

impl SessionFactory for StubFactory {
    fn open<'a>(
        &'a self,
        _resume_id: Option<&'a str>,
        _execution_context: Option<cortex::execution_context::ExecutionContext>,
    ) -> Pin<Box<dyn Future<Output = Result<SessionHost, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let backend = self
                .next
                .lock()
                .expect("factory poisoned")
                .take()
                .ok_or_else(|| anyhow::anyhow!("factory exhausted"))?;
            Ok(SessionHost::new(backend))
        })
    }
}

async fn spawn_session_service(
    tmp: &std::path::Path,
    factory: Arc<dyn SessionFactory>,
) -> (PathBuf, oneshot::Sender<()>) {
    serve_session_svc(tmp, SessionSvc::new(SessionRegistry::new(), factory)).await
}

async fn serve_session_svc(
    tmp: &std::path::Path,
    svc: SessionSvc,
) -> (PathBuf, oneshot::Sender<()>) {
    let socket = tmp.join("borgd.sock");
    let listener = bind_uds(&socket).expect("bind_uds");
    let stream = UnixListenerStream::new(listener);

    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(SessionServer::new(svc))
            .serve_with_incoming_shutdown(stream, async {
                let _ = rx.await;
            })
            .await;
    });

    let started = std::time::Instant::now();
    loop {
        if UnixStream::connect(&socket).await.is_ok() {
            break;
        }
        if started.elapsed() > Duration::from_secs(2) {
            panic!("daemon UDS never became connectable");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (socket, tx)
}

async fn uds_channel(socket: PathBuf) -> Channel {
    Endpoint::try_from(protocols::TONIC_UDS_PLACEHOLDER_URL)
        .expect("endpoint")
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move {
                let stream = UnixStream::connect(&socket).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .expect("connect")
}

/// Spec: a resume carries no new user content. Text sent alongside
/// `resume_interrupted` would be silently dropped — the resume path never
/// reads it — so the daemon must refuse instead of quietly losing the user's
/// message.
#[tokio::test]
async fn a_resume_carrying_a_message_is_refused_rather_than_dropped() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s1", |_text, tx, _cancel| {
        tokio::spawn(async move {
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    let status = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "and also do this".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: true,
        })
        .await
        .expect_err("a resume with a message must be refused");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(
        status.message().contains("ordinary turn"),
        "the refusal must name the next action: {}",
        status.message()
    );

    // A bare resume is accepted and routed to `resume_turn`, not `run_turn`.
    // This backend scripts `run_turn` to answer TurnComplete and inherits the
    // trait's default `resume_turn`, which reports the limitation as a turn
    // error — so the arm that answers proves which one the daemon called.
    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: String::new(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: true,
        })
        .await
        .expect("a bare resume must be accepted")
        .into_inner();
    let mut reported = None;
    while let Some(item) = stream.next().await {
        match item.expect("evt ok").kind {
            Some(Kind::Error(e)) => reported = Some(e.message),
            Some(Kind::TurnComplete(_)) => {
                panic!("a resume must not be routed to run_turn")
            }
            _ => {}
        }
    }
    assert!(
        reported.is_some_and(|m| m.contains("resuming an interrupted turn")),
        "the resume must reach the backend's resume path"
    );
}

#[tokio::test]
async fn open_send_streams_deltas_and_terminates_on_turn_complete() {
    // Real failure mode: the per-turn server-stream from `Session.Send` would
    // either drop events (mpsc/broadcast wiring bug) or never close (terminal-
    // event detection bug). Asserts both: full delta sequence arrives AND
    // stream ends after TurnComplete.
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s1", |_text, tx, _cancel| {
        tokio::spawn(async move {
            for d in ["hello ", "world"] {
                let _ = tx.send(CoreEvent::TextDelta(d.into())).await;
            }
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();
    assert_eq!(opened.session_id, "s1");

    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "go".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();

    let mut text = String::new();
    let mut closed_with_complete = false;
    while let Some(item) = stream.next().await {
        let evt = item.expect("evt ok");
        match evt.kind {
            Some(Kind::TextDelta(d)) => text.push_str(&d.text),
            Some(Kind::TurnComplete(_)) => {
                closed_with_complete = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "hello world");
    assert!(closed_with_complete, "stream must close on TurnComplete");
}

#[tokio::test]
async fn cancel_during_turn_aborts_within_500ms_and_emits_error() {
    // Real failure mode: cancellation token not propagated through the gRPC
    // bridge → the tool would run to completion ignoring `/cancel`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s2", |_text, tx, cancel| {
        tokio::spawn(async move {
            for _ in 0..50 {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(CoreEvent::Error("cancelled".into())).await;
                        return;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                        let _ = tx.send(CoreEvent::TextDelta(".".into())).await;
                    }
                }
            }
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "long".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();

    // Receive at least one delta so we know the turn is running.
    let _ = tokio::time::timeout(Duration::from_millis(500), stream.next()).await;

    let cancel_at = std::time::Instant::now();
    client
        .cancel(CancelRequest {
            session_id: opened.session_id.clone(),
        })
        .await
        .expect("cancel ok");

    let mut got_error = false;
    while let Some(item) = stream.next().await {
        let evt = item.expect("evt");
        if matches!(evt.kind, Some(Kind::Error(ref e)) if e.message == "cancelled") {
            got_error = true;
            break;
        }
    }
    let elapsed = cancel_at.elapsed();
    assert!(got_error, "expected terminal Error('cancelled')");
    assert!(
        elapsed < Duration::from_millis(500),
        "cancel→drain took {elapsed:?}; must be <500ms"
    );
}

#[tokio::test]
async fn stream_resume_after_disconnect_replays_missed_events_with_no_dupes() {
    // Real failure mode: subscriber resuming with `since=N` would either
    // re-receive already-seen events (off-by-one inclusive) or miss the next
    // one (broadcast/buffer race).
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s3", |_text, tx, _cancel| {
        tokio::spawn(async move {
            for c in ["a", "b", "c", "d"] {
                let _ = tx.send(CoreEvent::TextDelta(c.into())).await;
            }
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket.clone()).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    // Drive the turn to completion via Send.
    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "go".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();
    while let Some(item) = stream.next().await {
        let evt = item.expect("evt");
        if matches!(evt.kind, Some(Kind::TurnComplete(_))) {
            break;
        }
    }

    // Now resume from seq=2 — should get seqs 3, 4, 5 (the last two deltas
    // plus TurnComplete).
    let mut resumed = client
        .stream(StreamRequest {
            session_id: opened.session_id.clone(),
            since_event_seq: 2,
        })
        .await
        .expect("stream ok")
        .into_inner();
    let mut seqs = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(100), resumed.next()).await {
            Ok(Some(Ok(evt))) => {
                seqs.push(evt.event_seq);
                if matches!(evt.kind, Some(Kind::TurnComplete(_))) {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(
        seqs.iter().all(|s| *s > 2),
        "replay returned seqs {seqs:?}; all must be > 2"
    );
    let mut sorted = seqs.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, seqs, "no duplicates expected");
}

#[tokio::test]
async fn approval_request_round_trips_via_respond_to_prompt() {
    // Real failure mode: the prompt_id wire translation drops the oneshot
    // sender (so the agent hangs forever) or routes the response to the
    // wrong session/prompt. End-to-end: agent emits ApprovalRequest, client
    // calls RespondToPrompt, agent's `respond.await` resolves with the value.
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s4", |_text, tx, _cancel| {
        tokio::spawn(async move {
            let (otx, orx) = oneshot::channel();
            let _ = tx
                .send(CoreEvent::ApprovalRequest {
                    request: cortex::approval::ApprovalRequest {
                        tool: "run_shell".into(),
                        title: "Borg wants to run a command".into(),
                        detail: "rm -rf build".into(),
                        session_scope: None,
                        destructive: true,
                    },
                    respond: otx,
                })
                .await;
            // Wait for the user's reply.
            let approved = match tokio::time::timeout(Duration::from_secs(2), orx).await {
                Ok(Ok(decision)) => decision == cortex::approval::ApprovalDecision::Allow,
                _ => {
                    let _ = tx.send(CoreEvent::Error("no reply".into())).await;
                    return;
                }
            };
            let result = if approved { "approved" } else { "rejected" };
            let _ = tx
                .send(CoreEvent::ToolResult {
                    tool_call_id: "call-1".into(),
                    name: "run_shell".into(),
                    result: result.into(),
                    images: Vec::new(),
                })
                .await;
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "delete".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();

    let mut prompt_id = None;
    let mut tool_result = None;
    while let Some(item) = stream.next().await {
        let evt = item.expect("evt");
        match evt.kind {
            Some(Kind::ApprovalRequest(sc)) => {
                assert_eq!(sc.detail, "rm -rf build");
                assert!(sc.destructive);
                prompt_id = Some(sc.prompt_id.clone());
                // Reply "false" → rejected.
                client
                    .respond_to_prompt(PromptResponse {
                        session_id: opened.session_id.clone(),
                        prompt_id: sc.prompt_id,
                        value: "false".into(),
                    })
                    .await
                    .expect("respond ok");
            }
            Some(Kind::ToolResult(tr)) => tool_result = Some(tr.result),
            Some(Kind::TurnComplete(_)) => break,
            _ => {}
        }
    }
    assert!(prompt_id.is_some(), "must have received an ApprovalRequest");
    assert_eq!(tool_result.as_deref(), Some("rejected"));
}

#[tokio::test]
async fn a_window_opened_late_gets_the_open_question_and_hears_the_answer() {
    // Real failure mode: a page reload opens the conversation with its cursor
    // already past the ApprovalRequest. Without a repeat the turn is parked
    // on buttons no window shows, and the only way out is to stop it.
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s-late", |_text, tx, _cancel| {
        tokio::spawn(async move {
            let (otx, orx) = oneshot::channel();
            let _ = tx
                .send(CoreEvent::ApprovalRequest {
                    request: cortex::approval::ApprovalRequest {
                        tool: "run_shell".into(),
                        title: "Borg wants to run a command".into(),
                        detail: "mkdir notes".into(),
                        session_scope: Some("mkdir commands".into()),
                        destructive: false,
                    },
                    respond: otx,
                })
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(5), orx).await;
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut first = SessionClient::new(uds_channel(socket.clone()).await);
    let opened = first
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();
    let session_id = opened.session_id.clone();
    let mut turn = first
        .send(SendRequest {
            session_id: session_id.clone(),
            text: "make a folder".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();
    let asked = loop {
        let evt = turn.next().await.expect("stream open").expect("evt");
        if let Some(Kind::ApprovalRequest(request)) = evt.kind {
            break (evt.event_seq, request.prompt_id);
        }
    };

    // A second window attaches with its cursor past the question.
    let attach = |since| StreamRequest {
        session_id: session_id.clone(),
        since_event_seq: since,
    };
    let mut second = SessionClient::new(uds_channel(socket).await);
    let mut late = second
        .stream(attach(asked.0))
        .await
        .expect("stream ok")
        .into_inner();
    let repeat = tokio::time::timeout(Duration::from_secs(2), late.next())
        .await
        .expect("the open question is sent again")
        .expect("stream open")
        .expect("evt");
    assert_eq!(repeat.event_seq, asked.0, "the same event, not a new one");
    match repeat.kind {
        Some(Kind::ApprovalRequest(request)) => {
            assert_eq!(request.prompt_id, asked.1);
            assert_eq!(request.detail, "mkdir notes");
        }
        other => panic!("expected the approval request, got {other:?}"),
    }

    // It answers; the window that asked first hears the answer too.
    second
        .respond_to_prompt(PromptResponse {
            session_id: session_id.clone(),
            prompt_id: asked.1.clone(),
            value: "always".into(),
        })
        .await
        .expect("respond ok");
    let mut resolved = None;
    while let Some(item) = turn.next().await {
        match item.expect("evt").kind {
            Some(Kind::PromptResolved(r)) => resolved = Some((r.prompt_id, r.value)),
            Some(Kind::TurnComplete(_)) => break,
            _ => {}
        }
    }
    assert_eq!(resolved, Some((asked.1.clone(), "always".to_string())));

    // Answered, it is not offered to the next window.
    let mut after = second
        .stream(attach(u64::MAX))
        .await
        .expect("stream ok")
        .into_inner();
    let nothing = tokio::time::timeout(Duration::from_millis(200), after.next()).await;
    assert!(
        nothing.is_err(),
        "an answered question was sent again: {nothing:?}"
    );
}

#[tokio::test]
async fn two_consecutive_sends_yield_disjoint_per_turn_event_streams() {
    // Real failure mode (fixed in this commit): if the per-turn baseline_seq
    // were captured BEFORE start_turn, the second Send's stream could include
    // a tail event from the first turn (or, depending on timing, miss the
    // second turn's first event). Asserts strict disjointness.
    let tmp = tempfile::tempdir().expect("tempdir");
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counter_in = counter.clone();
    let backend = ScriptedBackend::new("seq", move |text, tx, _cancel| {
        let n = counter_in.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::spawn(async move {
            // Each turn emits a deterministic prefix so we can attribute
            // events to a specific Send call after the fact.
            let prefix = format!("turn{n}:{text}/");
            for c in ["a", "b", "c"] {
                let _ = tx.send(CoreEvent::TextDelta(format!("{prefix}{c}"))).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    // Drive turn 0 and collect.
    let mut s0 = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "first".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send 0")
        .into_inner();
    let mut texts0 = Vec::new();
    while let Some(item) = s0.next().await {
        let evt = item.expect("evt");
        match evt.kind {
            Some(Kind::TextDelta(d)) => texts0.push(d.text),
            Some(Kind::TurnComplete(_)) => break,
            _ => {}
        }
    }

    // Now turn 1.
    let mut s1 = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "second".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send 1")
        .into_inner();
    let mut texts1 = Vec::new();
    while let Some(item) = s1.next().await {
        let evt = item.expect("evt");
        match evt.kind {
            Some(Kind::TextDelta(d)) => texts1.push(d.text),
            Some(Kind::TurnComplete(_)) => break,
            _ => {}
        }
    }

    assert!(
        texts0.iter().all(|t| t.starts_with("turn0:first/")),
        "turn 0 stream must contain only turn-0 events, got {texts0:?}"
    );
    assert!(
        texts1.iter().all(|t| t.starts_with("turn1:second/")),
        "turn 1 stream must contain only turn-1 events (no leak from turn 0), got {texts1:?}"
    );
    assert_eq!(texts0.len(), 3);
    assert_eq!(texts1.len(), 3);
}

#[tokio::test]
async fn close_returns_not_found_for_unknown_session() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = ScriptedBackend::new("s5", |_t, tx, _c| {
        tokio::spawn(async move {
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let err = client
        .close(CloseRequest {
            session_id: "nonexistent".into(),
        })
        .await
        .expect_err("must fail");
    assert_eq!(err.code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn get_state_reports_whether_a_turn_is_in_flight() {
    // Real failure mode: a client that reopens a conversation mid-reply reads
    // this field to decide whether the composer is waiting on the agent. A
    // constant `false` here renders an idle UI over a running turn — the user
    // types into a session that is already working and sees nothing happen.
    let tmp = tempfile::tempdir().expect("tempdir");
    let (release, held) = oneshot::channel::<()>();
    let held = Mutex::new(Some(held));
    let backend = ScriptedBackend::new("s-inflight", move |_text, tx, _cancel| {
        let held = held.lock().expect("release poisoned").take();
        tokio::spawn(async move {
            if let Some(held) = held {
                let _ = held.await;
            }
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let factory = StubFactory::new(backend);
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    let turn_in_flight = |client: &mut SessionClient<Channel>, id: String| {
        let mut client = client.clone();
        async move {
            client
                .get_state(SessionStateRequest { session_id: id })
                .await
                .expect("get_state ok")
                .into_inner()
                .turn_in_flight
        }
    };

    assert!(
        !turn_in_flight(&mut client, opened.session_id.clone()).await,
        "a session with no turn must not report one in flight"
    );

    let mut stream = client
        .send(SendRequest {
            session_id: opened.session_id.clone(),
            text: "go".into(),
            images: Vec::new(),
            documents: Vec::new(),
            resume_interrupted: false,
        })
        .await
        .expect("send ok")
        .into_inner();

    assert!(
        turn_in_flight(&mut client, opened.session_id.clone()).await,
        "a turn that has started must be reported as in flight"
    );

    let _ = release.send(());
    while let Some(item) = stream.next().await {
        if matches!(item.expect("evt ok").kind, Some(Kind::TurnComplete(_))) {
            break;
        }
    }

    // The forwarder clears the flag after the terminal event drains.
    let mut settled = false;
    for _ in 0..100 {
        if !turn_in_flight(&mut client, opened.session_id.clone()).await {
            settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(settled, "the flag must clear once the turn completes");
}

/// Spec: `borg pause` halts NEW turns on every surface. The TUI, `borg ask`,
/// desktop, and web all start turns through `Session.Send`, so it must refuse
/// with the paused notice (naming `borg resume`) without reaching the backend,
/// and run turns again once the flag is released.
#[tokio::test]
async fn send_is_refused_while_the_emergency_pause_is_engaged() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: the only test in this binary that reads the settings DB; the
    // others serve a SessionSvc without the pause gate.
    unsafe { std::env::set_var("BORG_HOME", tmp.path()) };
    let db = cortex::db::Database::open().await.expect("db");
    db.set_setting(cortex::emergency_pause::SETTING_KEY, "true")
        .await
        .expect("engage pause");

    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runs_in_script = runs.clone();
    let backend = ScriptedBackend::new("paused", move |_text, tx, _cancel| {
        runs_in_script.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(async move {
            let _ = tx.send(CoreEvent::TurnComplete).await;
        })
    });
    let svc = SessionSvc::new(SessionRegistry::new(), StubFactory::new(backend))
        .with_emergency_pause_gate();
    let (socket, _shutdown) = serve_session_svc(tmp.path(), svc).await;

    let mut client = SessionClient::new(uds_channel(socket).await);
    let opened = client
        .open(OpenRequest {
            resume_id: String::new(),
            workspace_cwd: String::new(),
            workspace_root: String::new(),
            enforce_workspace_root: false,
            working_dir: String::new(),
        })
        .await
        .expect("open ok")
        .into_inner();

    async fn send_and_collect(
        client: &mut SessionClient<Channel>,
        session_id: &str,
    ) -> Vec<Option<Kind>> {
        let mut stream = client
            .send(SendRequest {
                session_id: session_id.to_string(),
                text: "do something".into(),
                images: Vec::new(),
                documents: Vec::new(),
                resume_interrupted: false,
            })
            .await
            .expect("send ok")
            .into_inner();
        let mut kinds = Vec::new();
        while let Some(item) = stream.next().await {
            kinds.push(item.expect("evt ok").kind);
        }
        kinds
    }

    let paused = send_and_collect(&mut client, &opened.session_id).await;
    match paused.as_slice() {
        [Some(Kind::Error(e))] => assert!(
            e.message.contains("borg resume"),
            "the refusal must name the next action: {}",
            e.message
        ),
        other => panic!("a paused Send must answer with only the paused notice: {other:?}"),
    }
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a paused Send must not reach the backend"
    );

    db.set_setting(cortex::emergency_pause::SETTING_KEY, "false")
        .await
        .expect("release pause");
    let resumed = send_and_collect(&mut client, &opened.session_id).await;
    assert!(
        matches!(resumed.last(), Some(Some(Kind::TurnComplete(_)))),
        "after resume the turn must run: {resumed:?}"
    );
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A backend that works in the folder its session was opened with.
struct FolderBackend {
    id: String,
    folder: Option<PathBuf>,
}

#[async_trait]
impl SessionBackend for FolderBackend {
    async fn run_turn(
        &self,
        _text: String,
        _images: Vec<borgd::session::backend::InlineImage>,
        _event_tx: mpsc::Sender<CoreEvent>,
        _cancel: CancellationToken,
        _text_file_bridge: Option<std::sync::Arc<dyn cortex::execution_context::TextFileBridge>>,
    ) {
    }

    fn session_id(&self) -> &str {
        &self.id
    }

    fn working_dir(&self) -> Option<PathBuf> {
        self.folder.clone()
    }
}

/// Opens every session in the folder the request named, unfenced or fenced
/// as asked, and keeps what it was asked.
#[derive(Default)]
struct FolderFactory {
    asked: Mutex<Vec<Option<(PathBuf, bool)>>>,
}

impl SessionFactory for FolderFactory {
    fn open<'a>(
        &'a self,
        resume_id: Option<&'a str>,
        execution_context: Option<cortex::execution_context::ExecutionContext>,
    ) -> Pin<Box<dyn Future<Output = Result<SessionHost, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let asked = execution_context.map(|ctx| {
                (
                    ctx.workspace_cwd().to_path_buf(),
                    ctx.enforce_workspace_root(),
                )
            });
            let folder = asked.as_ref().map(|(dir, _)| dir.clone());
            self.asked.lock().expect("factory poisoned").push(asked);
            Ok(SessionHost::new(Arc::new(FolderBackend {
                id: resume_id.unwrap_or("s1").to_string(),
                folder,
            })))
        })
    }
}

/// Spec: `working_dir` reaches the session as an unfenced folder, and the
/// answer says where the session works. A session that is still live keeps
/// its folder when a second client asks for another one, and the answer says
/// that too — the client must not assume its own.
#[tokio::test]
async fn a_working_folder_goes_over_the_wire_and_a_live_session_keeps_its_own() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonicalize");
    let first = base.join("first");
    let second = base.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let factory = Arc::new(FolderFactory::default());
    let (socket, _shutdown) = spawn_session_service(tmp.path(), factory.clone()).await;
    let mut client = SessionClient::new(uds_channel(socket).await);
    let open = |resume_id: &str, working_dir: &std::path::Path| OpenRequest {
        resume_id: resume_id.to_string(),
        workspace_cwd: String::new(),
        workspace_root: String::new(),
        enforce_workspace_root: false,
        working_dir: working_dir.to_string_lossy().into_owned(),
    };

    let opened = client
        .open(open("", &first))
        .await
        .expect("open ok")
        .into_inner();
    assert_eq!(opened.working_dir, first.to_string_lossy());
    assert_eq!(
        factory.asked.lock().unwrap().as_slice(),
        [Some((first.clone(), false))],
        "the folder must arrive, and without a fence"
    );

    let again = client
        .open(open(&opened.session_id, &second))
        .await
        .expect("open ok")
        .into_inner();
    assert_eq!(again.session_id, opened.session_id);
    assert_eq!(
        again.working_dir,
        first.to_string_lossy(),
        "a live session keeps its folder"
    );
    assert_eq!(
        factory.asked.lock().unwrap().len(),
        1,
        "no second session may be made"
    );
}
