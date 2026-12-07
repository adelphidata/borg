//! Convert a gRPC `pb::AgentEvent` stream back into the in-process
//! `cortex::agent::AgentEvent` enum used by the TUI/REPL render layer.
//!
//! The two prompt variants (`ShellConfirmation`, `UserInputRequest`) carry
//! `oneshot::Sender` channels in the core enum; on the wire they're a
//! `prompt_id`. We bridge by creating a local oneshot, handing the receiver
//! end to a background task that forwards the answer back to the daemon via
//! `Session.RespondToPrompt`. The render layer never knows it's talking to a
//! daemon — it consumes the same enum it always has.

use std::collections::HashMap;

use cortex::agent::AgentEvent as CoreEvent;
use cortex::tool_handlers::user_input::{Answer, Question, QuestionOption};
use cortex::types::{PlanStep, PlanStepStatus};
use protocols::session::agent_event::Kind;
use protocols::session::AgentEvent as PbEvent;
use tokio::sync::{mpsc, oneshot};
use tonic::Streaming;

use super::DaemonClient;

/// What the user reads when the connection to `borgd` itself drops during a
/// turn. Without it the raw transport error ("connection reset", "broken
/// pipe") is classified as a provider network failure, which sends the user
/// to check a network connection that is fine.
pub const DAEMON_CONNECTION_LOST: &str =
    "Lost connection to Borg's background service. Send your message again to retry.";

/// Phrases tonic, hyper and h2 put in a status when the channel to `borgd`
/// breaks (the socket is gone, refused, or reset mid-stream). An error Borg
/// itself returns never carries them.
const TRANSPORT_LOSS_PHRASES: &[&str] = &[
    "transport error",
    "connection refused",
    "connection reset",
    "broken pipe",
    "error trying to connect",
    "tcp connect error",
    "error reading a body from connection",
    "connection closed before message completed",
    "stream closed because of a broken pipe",
    "h2 protocol error",
    "no such file or directory",
];

/// Is this status the channel to `borgd` breaking, rather than an error the
/// daemon returned?
pub fn is_daemon_transport_loss(status: &tonic::Status) -> bool {
    use tonic::Code;
    if !matches!(
        status.code(),
        Code::Unavailable | Code::Unknown | Code::Internal | Code::Cancelled
    ) {
        return false;
    }
    let message = status.message().to_ascii_lowercase();
    TRANSPORT_LOSS_PHRASES.iter().any(|p| message.contains(p))
}

/// The text a turn shows for a stream error: [`DAEMON_CONNECTION_LOST`] when
/// the channel broke, the daemon's own error otherwise.
pub fn turn_stream_error_text(status: &tonic::Status) -> String {
    if is_daemon_transport_loss(status) {
        DAEMON_CONNECTION_LOST.to_string()
    } else {
        status.to_string()
    }
}

/// [`turn_stream_error_text`] for an RPC error wrapped in `anyhow` context.
pub fn rpc_error_text(error: &anyhow::Error) -> String {
    match error
        .chain()
        .find_map(|e| e.downcast_ref::<tonic::Status>())
    {
        Some(status) if is_daemon_transport_loss(status) => DAEMON_CONNECTION_LOST.to_string(),
        _ => format!("{error:#}"),
    }
}

/// Spawn a translator task that drains `stream` (gRPC events for a single
/// turn or long-lived subscription) and emits `CoreEvent`s on the returned
/// receiver. Prompt responses are forwarded back to the daemon using a clone
/// of `client`.
///
/// The receiver closes when the upstream gRPC stream ends or errors. Errors
/// from the gRPC layer are surfaced as `CoreEvent::Error(...)` so callers can
/// render them like any other turn error.
pub fn spawn_event_adapter(
    client: DaemonClient,
    session_id: String,
    mut stream: Streaming<PbEvent>,
) -> mpsc::Receiver<CoreEvent> {
    let (tx, rx) = mpsc::channel::<CoreEvent>(256);
    tokio::spawn(async move {
        loop {
            match stream.message().await {
                Ok(Some(pb)) => {
                    if let Some(core_evt) = convert_pb_event(pb, &client, &session_id, &tx) {
                        if tx.send(core_evt).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(CoreEvent::Error(turn_stream_error_text(&e))).await;
                    break;
                }
            }
        }
        // For session-Stream subscriptions the daemon side may still be
        // running; we simply drop. The render layer treats a closed channel
        // as "no more events from this stream."
        drop(client);
    });
    rx
}

/// Which of a session host's events this client has already shown.
///
/// A client sees its own turns on their `Send` stream. Turns the daemon
/// starts itself — a `/heartbeat` fire, a turn sent from another window —
/// reach it only on `Session.Stream`, which also repeats every event of its
/// own turns. An event on that stream is new only when no turn of this
/// client's own is open and its sequence number is past every one shown.
#[derive(Default)]
pub struct TurnWatch {
    own_turn: std::sync::atomic::AtomicBool,
    seen: std::sync::atomic::AtomicU64,
}

impl TurnWatch {
    /// A watch that has already shown everything up to `seq` (the host's
    /// last sequence number when the client opened it).
    pub fn starting_at(seq: u64) -> Self {
        let watch = Self::default();
        watch.saw(seq);
        watch
    }

    /// Call before sending, so the turn's events never count as external.
    pub fn begin_own_turn(&self) {
        self.own_turn
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Call once the turn's own stream has been drained.
    pub fn end_own_turn(&self) {
        self.own_turn
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn saw(&self, seq: u64) {
        self.seen
            .fetch_max(seq, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a `Session.Stream` event is one to show, recording it if so.
    pub fn take_external(&self, seq: u64) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        if self.own_turn.load(SeqCst) {
            return false;
        }
        self.seen.fetch_max(seq, SeqCst) < seq
    }
}

/// Forward the turns this client did not start, for as long as `tx` is
/// open. Re-subscribes after a dropped stream (a daemon restart), resuming
/// after the last event shown.
pub async fn watch_external_turns(
    mut client: DaemonClient,
    session_id: String,
    watch: std::sync::Arc<TurnWatch>,
    tx: mpsc::Sender<CoreEvent>,
) {
    loop {
        let since = watch.seen.load(std::sync::atomic::Ordering::SeqCst);
        match client.stream_events(&session_id, since).await {
            Ok(mut stream) => loop {
                match stream.message().await {
                    Ok(Some(pb)) => {
                        if watch.take_external(pb.event_seq)
                            && !forward_one(pb, &client, &session_id, &tx).await
                        {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!(error = %e, "session event stream dropped; re-subscribing");
                        break;
                    }
                }
            },
            Err(e) => tracing::debug!(error = %e, "session event stream unavailable; retrying"),
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Drain a `Streaming<PbEvent>` into an existing `mpsc::Sender<CoreEvent>`.
///
/// Variant of [`spawn_event_adapter`] for callers that already own the
/// receiver end (e.g. the TUI's `App::event_rx`). Reuses the same `convert()`
/// translator and the prompt-responder helpers, so prompts continue to
/// round-trip through `Session.RespondToPrompt`.
///
/// Terminates when the upstream gRPC stream ends, errors, or `tx` is closed
/// (the renderer dropped its receiver). The latter is important: a regression
/// that swallowed `mpsc::send` errors caused this forwarder to spin after the
/// renderer went away.
pub async fn forward_event_stream(
    client: DaemonClient,
    session_id: String,
    mut stream: Streaming<PbEvent>,
    tx: mpsc::Sender<CoreEvent>,
    watch: Option<&TurnWatch>,
) {
    loop {
        match stream.message().await {
            Ok(Some(pb)) => {
                if let Some(w) = watch {
                    w.saw(pb.event_seq);
                }
                if !forward_one(pb, &client, &session_id, &tx).await {
                    return;
                }
            }
            Ok(None) => break,
            Err(e) => {
                let _ = tx.send(CoreEvent::Error(turn_stream_error_text(&e))).await;
                break;
            }
        }
    }
}

/// Convert + forward a single event. Returns `false` when the receiver has
/// gone away (so the caller should stop pulling from the upstream stream).
/// Returns `true` if the event was sent OR silently skipped (unknown variant).
async fn forward_one(
    pb: PbEvent,
    client: &DaemonClient,
    session_id: &str,
    tx: &mpsc::Sender<CoreEvent>,
) -> bool {
    if let Some(core_evt) = convert_pb_event(pb, client, session_id, tx) {
        if tx.send(core_evt).await.is_err() {
            return false;
        }
    }
    true
}

/// Translate one wire event. Returns `None` for events we don't know how to
/// represent (forward-compat: a future proto variant is silently skipped
/// rather than crashing the render loop).
/// `tx` is the channel the converted events go to; a prompt reply that fails
/// to reach the daemon is reported on it, so the user sees that their answer
/// was lost.
pub(crate) fn convert_pb_event(
    pb: PbEvent,
    client: &DaemonClient,
    session_id: &str,
    tx: &mpsc::Sender<CoreEvent>,
) -> Option<CoreEvent> {
    let kind = pb.kind?;
    Some(match kind {
        Kind::TextDelta(d) => CoreEvent::TextDelta(d.text),
        Kind::TextRetracted(r) => CoreEvent::TextRetracted {
            bytes: usize::try_from(r.bytes).unwrap_or(usize::MAX),
        },
        Kind::ThinkingDelta(d) => CoreEvent::ThinkingDelta(d.text),
        Kind::ToolExecuting(t) => CoreEvent::ToolExecuting {
            tool_call_id: t.tool_call_id,
            name: t.name,
            args: t.args_json,
        },
        Kind::ToolResult(t) => CoreEvent::ToolResult {
            tool_call_id: t.tool_call_id,
            name: t.name,
            result: t.result,
            images: t
                .images
                .into_iter()
                .map(|i| cortex::agent::ToolResultImage {
                    mime_type: i.mime_type,
                    data: i.data_base64,
                })
                .collect(),
        },
        Kind::ShellConfirmation(s) => {
            let (respond_tx, respond_rx) = oneshot::channel::<bool>();
            spawn_shell_responder(
                client.clone(),
                session_id.to_string(),
                s.prompt_id,
                respond_rx,
                tx.clone(),
            );
            CoreEvent::ShellConfirmation {
                command: s.command,
                respond: respond_tx,
            }
        }
        Kind::ToolOutputDelta(t) => CoreEvent::ToolOutputDelta {
            tool_call_id: t.tool_call_id,
            name: t.name,
            delta: t.delta,
            is_stderr: t.is_stderr,
        },
        Kind::Usage(u) => CoreEvent::Usage(cortex::llm::UsageData {
            prompt_tokens: u.input_tokens,
            completion_tokens: u.output_tokens,
            total_tokens: u.input_tokens + u.output_tokens,
            cached_input_tokens: u.cache_read_tokens,
            cache_creation_tokens: u.cache_creation_tokens,
            provider: String::new(),
            model: String::new(),
            provider_cost_usd: None,
            response_id: None,
            upstream: None,
        }),
        Kind::SubAgentUpdate(s) => CoreEvent::SubAgentUpdate {
            agent_id: s.agent_id,
            nickname: s.nickname,
            status: s.status,
        },
        Kind::SteerReceived(s) => CoreEvent::SteerReceived { text: s.text },
        Kind::PlanUpdated(p) => CoreEvent::PlanUpdated {
            steps: p
                .steps
                .into_iter()
                .map(|s| PlanStep {
                    title: s.text,
                    status: parse_plan_status(&s.status),
                })
                .collect(),
        },
        Kind::UserInputRequest(u) => {
            let (respond_tx, respond_rx) = oneshot::channel::<HashMap<String, Answer>>();
            spawn_input_responder(
                client.clone(),
                session_id.to_string(),
                u.prompt_id,
                respond_rx,
                tx.clone(),
            );
            let questions: Vec<Question> = u
                .questions
                .into_iter()
                .map(|q| Question {
                    id: q.id,
                    header: q.header,
                    question: q.question,
                    multi_select: q.multi_select,
                    options: q
                        .options
                        .into_iter()
                        .map(|o| QuestionOption {
                            label: o.label,
                            description: o.description,
                        })
                        .collect(),
                })
                .collect();
            CoreEvent::UserInputRequest {
                questions,
                respond: respond_tx,
            }
        }
        Kind::Preparing(_) => CoreEvent::Preparing,
        Kind::TurnComplete(_) => CoreEvent::TurnComplete,
        Kind::HistoryCompacted(h) => CoreEvent::HistoryCompacted {
            dropped: h.dropped as usize,
            before_tokens: h.before_tokens as usize,
            after_tokens: h.after_tokens as usize,
            iterative: h.iterative,
        },
        Kind::Error(e) => CoreEvent::Error(e.message),
        Kind::SystemNotice(n) => CoreEvent::SystemNotice {
            category: n.category,
            text: n.text,
        },
    })
}

fn parse_plan_status(s: &str) -> PlanStepStatus {
    match s {
        "in_progress" => PlanStepStatus::InProgress,
        "completed" => PlanStepStatus::Completed,
        _ => PlanStepStatus::Pending,
    }
}

/// Tell the user an answer they gave never reached the daemon. The turn that
/// asked is still waiting on it, so they must know to answer again.
async fn report_lost_reply(notify: &mpsc::Sender<CoreEvent>, error: &anyhow::Error) {
    let text = lost_reply_text(error);
    if notify
        .send(CoreEvent::SystemNotice {
            category: "prompt".to_string(),
            text,
        })
        .await
        .is_err()
    {
        tracing::warn!("lost-reply notice had no listener: the view already closed");
    }
}

fn lost_reply_text(error: &anyhow::Error) -> String {
    match error
        .chain()
        .find_map(|e| e.downcast_ref::<tonic::Status>())
    {
        Some(status) if is_daemon_transport_loss(status) => {
            "Your answer did not reach Borg: the connection to its background service was lost. \
             Send your message again to retry."
                .to_string()
        }
        _ => format!("Your answer did not reach Borg ({error:#}). Send it again as a message."),
    }
}

fn spawn_shell_responder(
    mut client: DaemonClient,
    session_id: String,
    prompt_id: String,
    rx: oneshot::Receiver<bool>,
    notify: mpsc::Sender<CoreEvent>,
) {
    tokio::spawn(async move {
        match rx.await {
            Ok(approved) => {
                let value = if approved { "true" } else { "false" };
                if let Err(e) = client
                    .respond_to_prompt(&session_id, &prompt_id, value)
                    .await
                {
                    tracing::warn!(
                        session = %session_id,
                        prompt = %prompt_id,
                        error = %e,
                        "shell-confirmation reply failed",
                    );
                    report_lost_reply(&notify, &e).await;
                }
            }
            Err(_) => {
                // Renderer dropped without answering — daemon still has a
                // pending prompt; reply false so the agent doesn't hang.
                if let Err(e) = client
                    .respond_to_prompt(&session_id, &prompt_id, "false")
                    .await
                {
                    tracing::warn!(error = %e, "fallback shell-deny failed");
                }
            }
        }
    });
}

fn spawn_input_responder(
    mut client: DaemonClient,
    session_id: String,
    prompt_id: String,
    rx: oneshot::Receiver<HashMap<String, Answer>>,
    notify: mpsc::Sender<CoreEvent>,
) {
    tokio::spawn(async move {
        match rx.await {
            Ok(map) => {
                let value = serde_json::to_string(&map).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "failed to encode user-input answers; sending empty map");
                    "{}".to_string()
                });
                if let Err(e) = client
                    .respond_to_prompt(&session_id, &prompt_id, &value)
                    .await
                {
                    tracing::warn!(
                        session = %session_id,
                        prompt = %prompt_id,
                        error = %e,
                        "user-input reply failed",
                    );
                    report_lost_reply(&notify, &e).await;
                }
            }
            Err(_) => {
                // No answer — empty map keeps the agent from hanging while
                // signalling "no input." (Each question key absent => empty
                // answers list; matches `serialize_answers` fill-missing
                // behavior.)
                if let Err(e) = client
                    .respond_to_prompt(&session_id, &prompt_id, "{}")
                    .await
                {
                    tracing::warn!(error = %e, "fallback user-input cancel failed");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    //! Forwarder tests focus on `forward_one`, the per-event slice of
    //! `forward_event_stream`. This is a deliberate decision:
    //! `tonic::Streaming` has no public constructor, so a "real" forwarder
    //! test would have to stand up a full gRPC server. `forward_one` is the
    //! only piece with non-trivial behavior (convert + send + detect closed
    //! receiver); the wrapper loop is mechanical.
    //!
    //! Regression guard: a previous version swallowed `mpsc::send` errors
    //! and spun after the renderer dropped its receiver. The closed-receiver
    //! test below would catch that recurring.
    use super::*;
    use protocols::session::{
        agent_event::Kind as PbKind, AgentEvent as PbEvent, TextDelta, ToolExecuting, TurnComplete,
    };

    fn pb(kind: PbKind) -> PbEvent {
        PbEvent {
            kind: Some(kind),
            event_seq: 0,
        }
    }

    /// Build a DaemonClient wrapping a non-functional channel — the prompt
    /// responder paths aren't exercised by the events used here, so the
    /// channel is never actually called.
    fn dummy_client() -> DaemonClient {
        // `Channel::from_static(...).connect_lazy()` returns immediately and
        // only fails on first RPC; safe to construct in tests.
        let channel = tonic::transport::Channel::from_static("http://127.0.0.1:1").connect_lazy();
        DaemonClient::from_channel(channel)
    }

    #[tokio::test]
    async fn forwards_three_events_in_order() {
        let client = dummy_client();
        let (tx, mut rx) = mpsc::channel::<CoreEvent>(16);

        let events = vec![
            pb(PbKind::TextDelta(TextDelta {
                text: "hello".into(),
            })),
            pb(PbKind::ToolExecuting(ToolExecuting {
                tool_call_id: "call-7".into(),
                name: "shell".into(),
                args_json: "{}".into(),
            })),
            pb(PbKind::TurnComplete(TurnComplete {})),
        ];

        for ev in events {
            assert!(
                forward_one(ev, &client, "sess-1", &tx).await,
                "forward_one returned false before receiver was dropped"
            );
        }
        drop(tx);

        match rx.recv().await {
            Some(CoreEvent::TextDelta(t)) => assert_eq!(t, "hello"),
            _ => panic!("expected TextDelta"),
        }
        match rx.recv().await {
            Some(CoreEvent::ToolExecuting {
                tool_call_id, name, ..
            }) => {
                assert_eq!(tool_call_id, "call-7");
                assert_eq!(name, "shell");
            }
            _ => panic!("expected ToolExecuting"),
        }
        match rx.recv().await {
            Some(CoreEvent::TurnComplete) => {}
            _ => panic!("expected TurnComplete"),
        }
        assert!(rx.recv().await.is_none(), "stream should be closed");
    }

    /// `Session.Stream` repeats the TUI's own turns and replays from the
    /// open point; only a turn nobody here started may be shown, once.
    #[test]
    fn turn_watch_shows_only_new_external_events() {
        let w = TurnWatch::starting_at(10);
        assert!(!w.take_external(10), "already there when the TUI opened");
        assert!(w.take_external(11), "a daemon-started turn");
        assert!(!w.take_external(11), "never twice");

        w.begin_own_turn();
        w.saw(12); // the own turn's Send stream
        assert!(!w.take_external(12), "own turn, seen on Send");
        assert!(!w.take_external(13), "own turn, Stream got it first");
        w.saw(13);
        w.end_own_turn();
        assert!(!w.take_external(13), "own event arriving late on Stream");
        assert!(w.take_external(14), "the next daemon-started turn");
    }

    #[tokio::test]
    async fn closed_receiver_makes_forward_one_return_false() {
        // Real failure mode: a previous version did `let _ = tx.send(...)`,
        // so the forwarder kept pulling from a dead stream forever. This
        // asserts the close signal is propagated.
        let client = dummy_client();
        let (tx, rx) = mpsc::channel::<CoreEvent>(1);
        drop(rx);

        let proceed = forward_one(
            pb(PbKind::TextDelta(TextDelta { text: "x".into() })),
            &client,
            "sess-1",
            &tx,
        )
        .await;
        assert!(
            !proceed,
            "forward_one must return false once the receiver is dropped"
        );
    }

    /// Only a broken channel to `borgd` reads as "lost connection". An error
    /// the daemon returned itself — even with an `Unavailable` code — keeps
    /// its own text.
    #[test]
    fn transport_loss_is_told_apart_from_daemon_errors() {
        use tonic::{Code, Status};
        let cases = [
            (Status::unavailable("transport error"), true),
            (
                Status::unknown("error reading a body from connection: Connection reset by peer"),
                true,
            ),
            (
                Status::internal("h2 protocol error: stream closed because of a broken pipe"),
                true,
            ),
            (Status::unavailable("steer: no turn is running"), false),
            (Status::new(Code::FailedPrecondition, "broken pipe"), false),
            (Status::invalid_argument("message too long"), false),
        ];
        for (status, lost) in cases {
            assert_eq!(is_daemon_transport_loss(&status), lost, "{status:?}");
            let text = turn_stream_error_text(&status);
            assert_eq!(text == DAEMON_CONNECTION_LOST, lost, "{status:?}");
        }

        // A Send that fails before the stream opens arrives wrapped in
        // `anyhow` context; the status underneath still decides.
        let wrapped = anyhow::Error::new(Status::unavailable("transport error"))
            .context("Session.Send failed");
        assert_eq!(rpc_error_text(&wrapped), DAEMON_CONNECTION_LOST);
        let other =
            anyhow::Error::new(Status::invalid_argument("too big")).context("Session.Send failed");
        assert!(rpc_error_text(&other).contains("too big"));
    }

    /// The user answers a question, but the daemon is gone. The reply's
    /// failure must reach the view, not only the log: the turn that asked is
    /// still waiting on an answer that never arrived.
    #[tokio::test]
    async fn an_answer_that_never_reaches_the_daemon_is_reported() {
        use protocols::session::UserInputRequest;

        // Nothing listens on port 1, so the reply RPC fails to connect.
        let client = dummy_client();
        let (tx, mut rx) = mpsc::channel::<CoreEvent>(4);
        let request = pb(PbKind::UserInputRequest(UserInputRequest {
            prompt_id: "p-1".into(),
            ..Default::default()
        }));
        let Some(CoreEvent::UserInputRequest { respond, .. }) =
            convert_pb_event(request, &client, "sess-1", &tx)
        else {
            panic!("expected a user-input request");
        };
        respond
            .send(HashMap::new())
            .expect("responder is listening");

        let notice = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a notice within the timeout")
            .expect("channel open");
        let CoreEvent::SystemNotice { text, .. } = notice else {
            panic!("expected a system notice");
        };
        assert!(text.starts_with("Your answer did not reach Borg"), "{text}");
    }
}
