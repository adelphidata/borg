//! Convert a gRPC `pb::AgentEvent` stream back into the in-process
//! `cortex::agent::AgentEvent` enum used by the TUI/REPL render layer.
//!
//! The two prompt variants (`ApprovalRequest`, `UserInputRequest`) carry
//! `oneshot::Sender` channels in the core enum; on the wire they're a
//! `prompt_id`. We bridge by creating a local oneshot, handing the receiver
//! end to a background task that forwards the answer back to the daemon via
//! `Session.RespondToPrompt`. The render layer never knows it's talking to a
//! daemon — it consumes the same enum it always has.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use cortex::agent::AgentEvent as CoreEvent;
use cortex::approval::ApprovalDecision;
use cortex::tool_handlers::user_input::{Answer, Question, QuestionOption};
use cortex::types::{PlanStep, PlanStepStatus};
use protocols::session::agent_event::Kind;
use protocols::session::AgentEvent as PbEvent;
use tokio::sync::{mpsc, oneshot};
use tonic::Streaming;

use super::DaemonClient;

/// Category of the notice that says another window answered a question this
/// client is showing. Its text is the answer on the wire (`"true"`,
/// `"always"`, `"false"`, `"unavailable"`). It is for the renderer to settle
/// its card with, not a message to print.
pub const PROMPT_ANSWERED_ELSEWHERE: &str = "prompt_resolved";

/// The questions a client has put in front of the person, by the daemon's
/// id for them. Shared by every clone of the [`DaemonClient`], because one
/// question can arrive on two streams (the turn's own and `Session.Stream`)
/// and its answer on either.
#[derive(Clone, Debug, Default)]
pub struct OpenPrompts(Arc<Mutex<PromptBook>>);

#[derive(Debug, Default)]
struct PromptBook {
    /// Every question handed to the renderer, so one the daemon sends again
    /// is shown once.
    shown: HashSet<String>,
    /// Approval questions the person has not answered yet.
    waiting: HashMap<String, Arc<WaitingApproval>>,
}

#[derive(Debug)]
struct WaitingApproval {
    /// The renderer's end of the question. Taking it out closes the
    /// renderer's sender on the spot, which is how the renderer tells which
    /// of its cards was answered somewhere else.
    answer: Mutex<Option<oneshot::Receiver<ApprovalDecision>>>,
    answered_elsewhere: tokio::sync::Notify,
}

impl WaitingApproval {
    /// The person's answer, or `None` once another window has answered.
    /// A renderer that went away without answering counts as nobody there.
    async fn decision(&self) -> Option<ApprovalDecision> {
        std::future::poll_fn(|cx| {
            let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
            match slot.as_mut() {
                None => std::task::Poll::Ready(None),
                Some(rx) => std::pin::Pin::new(rx)
                    .poll(cx)
                    .map(|sent| Some(sent.unwrap_or(ApprovalDecision::Unavailable))),
            }
        })
        .await
    }
}

impl OpenPrompts {
    fn book(&self) -> std::sync::MutexGuard<'_, PromptBook> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record that the question is being shown. False when it already was.
    fn first_showing(&self, prompt_id: &str) -> bool {
        self.book().shown.insert(prompt_id.to_string())
    }

    fn was_shown(&self, prompt_id: &str) -> bool {
        self.book().shown.contains(prompt_id)
    }

    fn wait_for(
        &self,
        prompt_id: &str,
        answer: oneshot::Receiver<ApprovalDecision>,
    ) -> Arc<WaitingApproval> {
        let waiting = Arc::new(WaitingApproval {
            answer: Mutex::new(Some(answer)),
            answered_elsewhere: tokio::sync::Notify::new(),
        });
        self.book()
            .waiting
            .insert(prompt_id.to_string(), waiting.clone());
        waiting
    }

    /// Stop waiting on a question this client is about to answer itself, so
    /// the daemon's echo of that answer is not taken for someone else's.
    fn answering(&self, prompt_id: &str) {
        self.book().waiting.remove(prompt_id);
    }

    /// Another window answered. True when this client was still showing the
    /// question; its renderer's sender is closed before this returns.
    fn answered_elsewhere(&self, prompt_id: &str) -> bool {
        let Some(waiting) = self.book().waiting.remove(prompt_id) else {
            return false;
        };
        drop(
            waiting
                .answer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        waiting.answered_elsewhere.notify_one();
        true
    }
}

/// The id of the question an event asks, if it asks one.
fn asked_prompt_id(pb: &PbEvent) -> Option<&str> {
    match pb.kind.as_ref()? {
        Kind::ApprovalRequest(a) => Some(&a.prompt_id),
        Kind::UserInputRequest(u) => Some(&u.prompt_id),
        _ => None,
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
                    if let Some(core_evt) = convert_pb_event(pb, &client, &session_id) {
                        if tx.send(core_evt).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(CoreEvent::Error(e.to_string())).await;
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

    /// Whether an event the cursor is already past is a question still
    /// waiting that this client never showed. The daemon sends those again
    /// to a client that opens a conversation parked on one; going by the
    /// sequence number alone would leave the turn waiting on a question no
    /// one here can see.
    fn is_question_not_shown(&self, pb: &PbEvent, prompts: &OpenPrompts) -> bool {
        !self.own_turn.load(std::sync::atomic::Ordering::SeqCst)
            && asked_prompt_id(pb).is_some_and(|id| !prompts.was_shown(id))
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
                        let show = watch.take_external(pb.event_seq)
                            || watch.is_question_not_shown(&pb, &client.prompts);
                        if show && !forward_one(pb, &client, &session_id, &tx).await {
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
                let _ = tx.send(CoreEvent::Error(e.to_string())).await;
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
    if let Some(core_evt) = convert_pb_event(pb, client, session_id) {
        if tx.send(core_evt).await.is_err() {
            return false;
        }
    }
    true
}

/// Translate one wire event. Returns `None` for events we don't know how to
/// represent (forward-compat: a future proto variant is silently skipped
/// rather than crashing the render loop).
pub(crate) fn convert_pb_event(
    pb: PbEvent,
    client: &DaemonClient,
    session_id: &str,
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
        Kind::ApprovalRequest(a) => {
            if !client.prompts.first_showing(&a.prompt_id) {
                return None;
            }
            let (respond_tx, respond_rx) = oneshot::channel();
            let waiting = client.prompts.wait_for(&a.prompt_id, respond_rx);
            spawn_approval_responder(client.clone(), session_id.to_string(), a.prompt_id, waiting);
            CoreEvent::ApprovalRequest {
                request: cortex::approval::ApprovalRequest {
                    tool: a.tool,
                    title: a.title,
                    detail: a.detail,
                    session_scope: Some(a.session_scope).filter(|s| !s.is_empty()),
                    destructive: a.destructive,
                },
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
            request_id: None,
            duration_ms: None,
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
            if !client.prompts.first_showing(&u.prompt_id) {
                return None;
            }
            let (respond_tx, respond_rx) = oneshot::channel::<HashMap<String, Answer>>();
            spawn_input_responder(
                client.clone(),
                session_id.to_string(),
                u.prompt_id,
                respond_rx,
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
        // The echo of this client's own answer says nothing new. Someone
        // else's answer does: the question here is no longer open.
        Kind::PromptResolved(r) => {
            if !client.prompts.answered_elsewhere(&r.prompt_id) {
                return None;
            }
            CoreEvent::SystemNotice {
                category: PROMPT_ANSWERED_ELSEWHERE.to_string(),
                text: r.value,
            }
        }
    })
}

fn parse_plan_status(s: &str) -> PlanStepStatus {
    match s {
        "in_progress" => PlanStepStatus::InProgress,
        "completed" => PlanStepStatus::Completed,
        _ => PlanStepStatus::Pending,
    }
}

fn spawn_approval_responder(
    mut client: DaemonClient,
    session_id: String,
    prompt_id: String,
    waiting: Arc<WaitingApproval>,
) {
    tokio::spawn(async move {
        // A renderer that dropped without answering leaves the daemon with a
        // pending prompt; say nobody is there so the agent doesn't hang.
        let decision = tokio::select! {
            biased;
            () = waiting.answered_elsewhere.notified() => None,
            decision = waiting.decision() => decision,
        };
        // Answered in another window: the daemon already has its answer.
        let Some(decision) = decision else { return };
        client.prompts.answering(&prompt_id);
        if let Err(e) = client
            .respond_to_prompt(&session_id, &prompt_id, decision.as_wire())
            .await
        {
            tracing::warn!(
                session = %session_id,
                prompt = %prompt_id,
                error = %e,
                "approval reply failed",
            );
        }
    });
}

fn spawn_input_responder(
    mut client: DaemonClient,
    session_id: String,
    prompt_id: String,
    rx: oneshot::Receiver<HashMap<String, Answer>>,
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

    fn asks(prompt_id: &str, seq: u64) -> PbEvent {
        PbEvent {
            kind: Some(PbKind::ApprovalRequest(
                protocols::session::ApprovalRequest {
                    prompt_id: prompt_id.into(),
                    tool: "run_shell".into(),
                    title: "Run a command".into(),
                    detail: "rm -rf build".into(),
                    session_scope: String::new(),
                    destructive: true,
                },
            )),
            event_seq: seq,
        }
    }

    fn resolved(prompt_id: &str, value: &str) -> PbEvent {
        pb(PbKind::PromptResolved(protocols::session::PromptResolved {
            prompt_id: prompt_id.into(),
            value: value.into(),
        }))
    }

    fn shown_question(client: &DaemonClient, event: PbEvent) -> oneshot::Sender<ApprovalDecision> {
        match convert_pb_event(event, client, "sess-1") {
            Some(CoreEvent::ApprovalRequest { respond, .. }) => respond,
            _ => panic!("the question reaches the renderer"),
        }
    }

    /// The renderer finds the card another window answered by its closed
    /// sender, so the sender must be closed by the time the notice exists.
    #[tokio::test]
    async fn an_answer_from_another_window_closes_the_question_and_says_what_it_was() {
        let client = dummy_client();
        let respond = shown_question(&client, asks("p-1", 3));
        assert!(!respond.is_closed());

        match convert_pb_event(resolved("p-1", "false"), &client, "sess-1") {
            Some(CoreEvent::SystemNotice { category, text }) => {
                assert_eq!(category, PROMPT_ANSWERED_ELSEWHERE);
                assert_eq!(text, "false");
            }
            _ => panic!("the renderer is told"),
        }
        assert!(respond.is_closed(), "the card here can no longer answer");
        assert!(
            convert_pb_event(resolved("p-1", "false"), &client, "sess-1").is_none(),
            "told once"
        );
    }

    #[tokio::test]
    async fn the_echo_of_this_clients_own_answer_is_not_someone_elses() {
        let client = dummy_client();
        let respond = shown_question(&client, asks("p-1", 3));
        respond.send(ApprovalDecision::Allow).expect("still asked");
        // The responder gives the question up before it calls the daemon.
        for _ in 0..200 {
            if !client.prompts.book().waiting.contains_key("p-1") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(convert_pb_event(resolved("p-1", "true"), &client, "sess-1").is_none());
    }

    /// A question open when the client attaches comes with a sequence number
    /// the cursor is already past; a question of the client's own turn comes
    /// on two streams. Either way it is one card.
    #[tokio::test]
    async fn a_question_already_waiting_is_shown_once() {
        let client = dummy_client();
        let w = TurnWatch::starting_at(10);
        let waiting = asks("p-old", 7);
        assert!(!w.take_external(waiting.event_seq), "behind the cursor");
        assert!(w.is_question_not_shown(&waiting, &client.prompts));
        let _respond = shown_question(&client, waiting);

        let again = asks("p-old", 7);
        assert!(!w.is_question_not_shown(&again, &client.prompts));
        assert!(
            convert_pb_event(again, &client, "sess-1").is_none(),
            "a second copy is not a second card"
        );

        // Text behind the cursor stays behind it.
        let text = PbEvent {
            kind: Some(PbKind::TextDelta(TextDelta { text: "old".into() })),
            event_seq: 8,
        };
        assert!(!w.is_question_not_shown(&text, &client.prompts));

        // While a turn of this client's own runs, its questions come on that
        // turn's stream.
        w.begin_own_turn();
        assert!(!w.is_question_not_shown(&asks("p-own", 12), &client.prompts));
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
}
