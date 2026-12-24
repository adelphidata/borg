//! Production [`AdmitSink`] — hands admitted ingress to the daemon's
//! globally-installed [`crate::session_executor::SessionExecutor`] and
//! drains the resulting agent events to completion in the background.
//!
//! Generic webhooks are fire-and-forget: the route returns 202 to the
//! upstream service before the agent finishes. The sink therefore queues
//! each ingress and logs progress/errors via `tracing` rather than
//! returning them to the HTTP caller. Output delivery (if any) is the
//! agent's own responsibility — e.g. the `schedule` tool may post replies
//! to a configured channel.
//!
//! Events for one session run one after the other. A user turn cancels the
//! turn in flight on its session, so two alerts with the same sender and
//! thread, started side by side, would abort the first after its 202.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cortex::agent::AgentEvent;
use cortex::ingress::AdmittedIngress;

use super::routes::{AdmitSink, SinkBusy};
use crate::session_executor::{self, InboundTurn};
use crate::session_queue::SessionQueue;

/// Most webhook turns that run at the same time, over all sessions.
const MAX_CONCURRENT_WEBHOOK_TURNS: usize = 16;

/// Production sink backed by the daemon session executor. See
/// [`crate::openai_compat::AgentDispatcher`] for the analogous resolution
/// rules (explicit handle wins over the process-global one).
pub struct AgentSink {
    explicit: Option<session_executor::SessionExecutorHandle>,
    /// One ordered queue per session key.
    queue: SessionQueue,
    /// Longest one turn may hold its place in the queue.
    turn_limit: Duration,
}

/// Turn limit of a sink built without a configured one: the default of
/// `gateway.request_timeout_ms`.
const DEFAULT_TURN_LIMIT: Duration = Duration::from_secs(1800);

impl Default for AgentSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentSink {
    /// Build a sink that always uses the process-global executor handle.
    pub fn new() -> Self {
        Self {
            explicit: None,
            // The queue's per-sender cap reads the second field of a
            // `channel:sender` key. A webhook key is `sender[:thread]`, so
            // that field is the thread, and the cap would limit how many
            // senders may post in one thread. Only the total applies here.
            queue: SessionQueue::with_sender_limit(
                MAX_CONCURRENT_WEBHOOK_TURNS,
                cortex::constants::MAX_ACTIVE_SESSIONS,
            ),
            turn_limit: DEFAULT_TURN_LIMIT,
        }
    }

    /// Set the longest one turn may run before the sink cancels it. A turn
    /// that never ends would otherwise hold its session's queue, and one of
    /// the concurrent turn slots, for the life of the daemon.
    pub fn with_turn_limit(mut self, turn_limit: Duration) -> Self {
        self.turn_limit = turn_limit;
        self
    }

    /// Build a sink pinned to the supplied handle. Tests use this to
    /// avoid the `OnceLock`-backed `set_global` install.
    pub fn with_executor(handle: session_executor::SessionExecutorHandle) -> Self {
        Self {
            explicit: Some(handle),
            ..Self::new()
        }
    }

    fn executor(&self) -> Option<session_executor::SessionExecutorHandle> {
        self.explicit
            .clone()
            .or_else(|| session_executor::global().cloned())
    }
}

#[async_trait]
impl AdmitSink for AgentSink {
    async fn handle(&self, admitted: AdmittedIngress) -> Result<(), SinkBusy> {
        let Some(executor) = self.executor() else {
            // The daemon has not installed its executor yet (startup). The
            // upstream service retries on the 503 this becomes.
            tracing::warn!(
                source = %admitted.message.source.audit_label(),
                session_key = %admitted.session_key,
                "generic webhook admitted but no session executor installed; refusing"
            );
            return Err(SinkBusy);
        };

        let turn = InboundTurn {
            session_key: admitted.session_key.clone(),
            text: admitted.dispatch_text.clone(),
            images: vec![],
            kind: session_executor::TurnKind::User,
        };
        let session_key = admitted.session_key.clone();
        let source = admitted.message.source.audit_label();

        // The work holds its place in the session's queue until the turn is
        // over, so the next event for this session starts after it.
        let turn_limit = self.turn_limit;
        let work = Box::pin(async move {
            match executor.start_turn(turn).await {
                Ok((rx, cancel)) => {
                    let drained = drain_to_log(rx, session_key.clone(), source.clone());
                    if tokio::time::timeout(turn_limit, drained).await.is_err() {
                        tracing::warn!(
                            %session_key,
                            %source,
                            limit_secs = turn_limit.as_secs(),
                            "generic webhook turn passed its time limit; cancelling it"
                        );
                        cancel.cancel();
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        %session_key,
                        %source,
                        "generic webhook start_turn failed: {e:#}"
                    );
                }
            }
        });
        if self
            .queue
            .try_enqueue(admitted.session_key.clone(), work)
            .await
        {
            Ok(())
        } else {
            tracing::warn!(
                session_key = %admitted.session_key,
                source = %admitted.message.source.audit_label(),
                "generic webhook queue is full; refusing"
            );
            Err(SinkBusy)
        }
    }
}

async fn drain_to_log(
    mut rx: tokio::sync::mpsc::Receiver<AgentEvent>,
    session_key: String,
    source: String,
) {
    while let Some(evt) = rx.recv().await {
        match evt {
            AgentEvent::Error(e) => {
                tracing::warn!(%session_key, %source, "agent error: {e}");
            }
            AgentEvent::TurnComplete => {
                tracing::debug!(%session_key, %source, "agent turn complete");
                return;
            }
            _ => {}
        }
    }
    tracing::debug!(%session_key, %source, "agent stream closed");
}

/// Convenience constructor: `Arc<dyn AdmitSink>` ready to drop into
/// [`super::routes::WebhookState`].
pub fn arc_sink(turn_limit: Duration) -> Arc<dyn AdmitSink> {
    Arc::new(AgentSink::new().with_turn_limit(turn_limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_executor::{InboundTurn, SessionExecutor};
    use cortex::ingress::{IngressMessage, IngressSource, MessageBody, PrincipalId};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    /// Stub executor that records the turn and emits a scripted event
    /// sequence. A counter tracks `start_turn` invocations so the sink
    /// can assert dispatch happened exactly once.
    struct StubExecutor {
        turns: AtomicU32,
        last: Mutex<Option<InboundTurn>>,
        events: Mutex<Option<Vec<AgentEvent>>>,
    }

    #[async_trait]
    impl SessionExecutor for StubExecutor {
        async fn start_turn(
            &self,
            turn: InboundTurn,
        ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
            self.turns.fetch_add(1, Ordering::SeqCst);
            *self.last.lock().expect("lock") = Some(turn);
            let (tx, rx) = mpsc::channel(16);
            let evs = self.events.lock().expect("lock").take().unwrap_or_default();
            tokio::spawn(async move {
                for e in evs {
                    if tx.send(e).await.is_err() {
                        return;
                    }
                }
            });
            Ok((rx, CancellationToken::new()))
        }
        async fn cancel(&self, _key: &str) -> bool {
            false
        }
        async fn cancel_all(&self) -> usize {
            0
        }
        async fn active_turns(&self) -> usize {
            0
        }
    }

    fn admit(text: &str, sender: &str, thread: Option<&str>) -> AdmittedIngress {
        let msg = IngressMessage {
            source: IngressSource::Webhook("test".into()),
            principal: PrincipalId::new(format!("webhook:{sender}")),
            sender_id: sender.into(),
            thread_id: thread.map(str::to_string),
            body: MessageBody::text(text),
            meta: serde_json::Value::Null,
            received_at: 0,
        };
        let gate =
            cortex::ingress::IngressGate::with_noop_audit(100, std::time::Duration::from_secs(60));
        gate.admit(msg).expect("admit")
    }

    #[tokio::test]
    async fn dispatches_through_executor_with_correct_session_key() {
        // Real failure mode: a regression that mis-builds `session_key`
        // (e.g. drops the thread id) would split conversations into
        // separate sessions, losing context.
        let stub = Arc::new(StubExecutor {
            turns: AtomicU32::new(0),
            last: Mutex::new(None),
            events: Mutex::new(Some(vec![AgentEvent::TurnComplete])),
        });
        let sink = AgentSink::with_executor(stub.clone());
        sink.handle(admit("hello", "user-1", Some("thread-7")))
            .await
            .expect("queued");
        // The turn starts from the session's queue, after its coalesce
        // window, so wait for it.
        for _ in 0..500 {
            if stub.turns.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(stub.turns.load(Ordering::SeqCst), 1);
        let last = stub.last.lock().expect("lock").clone().expect("turn");
        assert_eq!(last.text, "hello");
        assert_eq!(last.session_key, "user-1:thread-7");
    }

    /// Shared in-memory writer so a scoped subscriber's output is
    /// assertable. `drain_to_log`'s only contract is what it logs and
    /// when it stops, so the log text is the observable.
    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn drain_logs_agent_errors_and_stops_at_turn_complete() {
        // Contract: every AgentEvent::Error before TurnComplete is
        // warned (the only place webhook-turn failures surface), and
        // TurnComplete ends the drain even while the sender stays open.
        let writer = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(writer.clone())
            .finish();

        let (tx, rx) = mpsc::channel::<AgentEvent>(8);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                tx.send(AgentEvent::TextDelta("ignored".into()))
                    .await
                    .expect("send");
                tx.send(AgentEvent::Error("llm exploded".into()))
                    .await
                    .expect("send");
                tx.send(AgentEvent::TurnComplete).await.expect("send");
                // `tx` stays alive: only the TurnComplete arm can end the
                // drain, so a deleted arm hangs here and trips the timeout.
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    drain_to_log(rx, "k1".into(), "webhook:test".into()),
                )
                .await
                .expect("drain must return at TurnComplete");
            });
        });
        drop(tx);

        let logs = String::from_utf8(writer.0.lock().expect("lock").clone()).expect("utf8");
        assert!(
            logs.contains("agent error") && logs.contains("llm exploded"),
            "agent errors must be warned with their message: {logs}"
        );
        assert!(
            logs.contains("agent turn complete"),
            "completion must be logged: {logs}"
        );
    }

    #[tokio::test]
    async fn no_executor_refuses_the_ingress() {
        // Real failure mode: dispatch before the daemon has installed
        // its global executor (startup race). The event cannot run, so the
        // sink must say so: a 202 here would lose it without a trace.
        let sink = AgentSink::new();
        assert_eq!(sink.handle(admit("x", "user-2", None)).await, Err(SinkBusy));
    }

    /// Executor whose turns take a moment, and that records how many were
    /// in flight at once.
    struct SlowExecutor {
        turns: AtomicU32,
        in_flight: Arc<AtomicU32>,
        most_in_flight: Arc<AtomicU32>,
        order: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SessionExecutor for SlowExecutor {
        async fn start_turn(
            &self,
            turn: InboundTurn,
        ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
            self.turns.fetch_add(1, Ordering::SeqCst);
            self.order.lock().expect("lock").push(turn.text);
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(4);
            let in_flight = self.in_flight.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(AgentEvent::TurnComplete).await;
            });
            Ok((rx, CancellationToken::new()))
        }
        async fn cancel(&self, _key: &str) -> bool {
            false
        }
        async fn cancel_all(&self) -> usize {
            0
        }
        async fn active_turns(&self) -> usize {
            0
        }
    }

    /// Two events for one session: the second turn starts only after the
    /// first is over, and in arrival order. Started side by side, the second
    /// (a user turn) cancels the first.
    #[tokio::test]
    async fn events_for_one_session_run_one_after_the_other() {
        let exec = Arc::new(SlowExecutor {
            turns: AtomicU32::new(0),
            in_flight: Arc::new(AtomicU32::new(0)),
            most_in_flight: Arc::new(AtomicU32::new(0)),
            order: Arc::new(Mutex::new(Vec::new())),
        });
        let sink = AgentSink::with_executor(exec.clone());
        for text in ["first", "second", "third"] {
            sink.handle(admit(text, "user-1", Some("thread-7")))
                .await
                .expect("queued");
        }
        for _ in 0..500 {
            if exec.turns.load(Ordering::SeqCst) == 3 && exec.in_flight.load(Ordering::SeqCst) == 0
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(exec.turns.load(Ordering::SeqCst), 3, "every event runs");
        assert_eq!(
            exec.most_in_flight.load(Ordering::SeqCst),
            1,
            "two turns of one session ran at the same time"
        );
        assert_eq!(
            *exec.order.lock().expect("lock"),
            vec!["first", "second", "third"]
        );
    }

    /// Executor whose turns never end by themselves; each hands out a token
    /// the test can watch.
    #[derive(Default)]
    struct HangingExecutor {
        cancels: Mutex<Vec<CancellationToken>>,
    }

    #[async_trait]
    impl SessionExecutor for HangingExecutor {
        async fn start_turn(
            &self,
            _turn: InboundTurn,
        ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
            let (tx, rx) = mpsc::channel(4);
            let cancel = CancellationToken::new();
            self.cancels.lock().expect("lock").push(cancel.clone());
            let held = cancel.clone();
            tokio::spawn(async move {
                held.cancelled().await;
                drop(tx);
            });
            Ok((rx, cancel))
        }
        async fn cancel(&self, _key: &str) -> bool {
            false
        }
        async fn cancel_all(&self) -> usize {
            0
        }
        async fn active_turns(&self) -> usize {
            0
        }
    }

    /// A turn that never ends must not hold its session's queue for ever:
    /// at the limit it is cancelled and the next event gets its turn.
    #[tokio::test(start_paused = true)]
    async fn a_turn_past_its_limit_is_cancelled_and_the_queue_moves_on() {
        let exec = Arc::new(HangingExecutor::default());
        let sink = AgentSink::with_executor(exec.clone()).with_turn_limit(Duration::from_secs(30));
        for text in ["wedged", "next"] {
            sink.handle(admit(text, "user-1", None))
                .await
                .expect("queued");
        }

        tokio::time::sleep(Duration::from_secs(20)).await;
        {
            let cancels = exec.cancels.lock().expect("lock");
            assert_eq!(cancels.len(), 1, "the second event waits its turn");
            assert!(!cancels[0].is_cancelled(), "inside the limit");
        }

        tokio::time::sleep(Duration::from_secs(15)).await;
        let cancels = exec.cancels.lock().expect("lock");
        assert!(
            cancels[0].is_cancelled(),
            "the wedged turn must be cancelled"
        );
        assert_eq!(cancels.len(), 2, "the next event must get its turn");
    }

    #[tokio::test]
    async fn sessions_do_not_wait_for_each_other() {
        let exec = Arc::new(SlowExecutor {
            turns: AtomicU32::new(0),
            in_flight: Arc::new(AtomicU32::new(0)),
            most_in_flight: Arc::new(AtomicU32::new(0)),
            order: Arc::new(Mutex::new(Vec::new())),
        });
        let sink = AgentSink::with_executor(exec.clone());
        sink.handle(admit("a", "user-1", None))
            .await
            .expect("queued");
        sink.handle(admit("b", "user-2", None))
            .await
            .expect("queued");
        for _ in 0..500 {
            if exec.turns.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(exec.most_in_flight.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn start_turn_failure_is_logged_not_propagated() {
        // Real failure mode: the turn starts from the queue, after the
        // route answered 202, so a failure there has no caller left to
        // tell. The only correct behavior is to log and move on. Assert
        // the call returns cleanly even when the executor errors.
        struct ErroringExecutor;
        #[async_trait]
        impl SessionExecutor for ErroringExecutor {
            async fn start_turn(
                &self,
                _turn: InboundTurn,
            ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
                anyhow::bail!("simulated executor failure")
            }
            async fn cancel(&self, _key: &str) -> bool {
                false
            }
            async fn cancel_all(&self) -> usize {
                0
            }
            async fn active_turns(&self) -> usize {
                0
            }
        }
        let sink = AgentSink::with_executor(Arc::new(ErroringExecutor));
        assert_eq!(sink.handle(admit("x", "user-3", None)).await, Ok(()));
    }
}
