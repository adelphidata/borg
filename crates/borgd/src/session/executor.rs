//! Production [`SessionExecutor`] implementation.
//!
//! Looks up or creates a [`SessionHost`] per `session_key`
//! (the gateway computes that as `{sender_id}:{thread_id}`), drives
//! `start_turn` on it, and forwards the host's broadcast events into a fresh
//! `mpsc::Receiver<AgentEvent>` returned to the gateway. This is the
//! replacement for the gateway's old per-message `Agent::new(...)` path —
//! everything routes through the daemon's single-writer-per-session
//! [`SessionRegistry`] now.

use crate::goal_bus::GoalEventBus;
use crate::session::{backend::AgentBackend, convert, SessionHost, SessionRegistry};
use async_trait::async_trait;
use cortex::agent::AgentEvent;
use cortex::config::Config;
use cortex::llm::CostEventSink;
use cortex::telemetry::BorgMetrics;
use gateway::{InboundTurn, SessionExecutor, TurnKind};
use std::sync::Arc;
use tokio::sync::watch;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// Daemon-side [`SessionExecutor`]. Cheap-to-clone via `Arc` from the gateway
/// caller; holds a [`SessionRegistry`] handle plus the bits needed to mint a
/// fresh [`AgentBackend`] when a new `session_key` shows up.
pub struct DaemonSessionExecutor {
    registry: SessionRegistry,
    config: Config,
    metrics: BorgMetrics,
    config_rx: Option<watch::Receiver<Config>>,
    cost_event_sink: Option<Arc<dyn CostEventSink>>,
    goal_bus: Option<GoalEventBus>,
}

impl DaemonSessionExecutor {
    /// Build an executor wrapping `registry`. `config` and `metrics` are used
    /// only when a new [`SessionHost`] needs to be constructed; resumed hosts
    /// from the registry already carry their own `Agent`.
    ///
    /// `goal_bus`, when provided, is the same broadcast bus
    /// `Admin.SubscribeGoalEvents` reads from. The agent loop publishes
    /// `goal_created` / `goal_completed` / `goal_budget_limited` lifecycle
    /// events into it so TUI footers update in real time.
    pub fn new(
        registry: SessionRegistry,
        config: Config,
        metrics: BorgMetrics,
        config_rx: Option<watch::Receiver<Config>>,
        cost_event_sink: Option<Arc<dyn CostEventSink>>,
        goal_bus: Option<GoalEventBus>,
    ) -> Self {
        Self {
            registry,
            config,
            metrics,
            config_rx,
            cost_event_sink,
            goal_bus,
        }
    }

    /// Whether a turn is in flight in `session_key`. A peek: asking must not
    /// keep an idle session resident.
    pub fn is_session_busy(&self, session_key: &str) -> bool {
        self.registry
            .peek(session_key)
            .is_some_and(|host| host.is_busy())
    }

    fn current_config(&self) -> Config {
        self.config_rx
            .as_ref()
            .map(|rx| rx.borrow().clone())
            .unwrap_or_else(|| self.config.clone())
    }

    async fn ensure_host(&self, session_key: &str) -> anyhow::Result<SessionHost> {
        // Today the AgentBackend dispatches all tool calls to daemon-side
        // handlers. The CapabilityRouter is wired and tested in
        // capability_routing.rs but its output is not consumed by the agent
        // loop yet, so terminal.exec / clipboard.read always run on the
        // daemon host even when a client advertises them. Wiring it up is
        // tracked separately and changes routing semantics — leave alone
        // unless updating the routing rules in `protocols::capabilities`.
        if let Some(host) = self.registry.get(session_key) {
            return Ok(host);
        }
        // Resume the per-channel session by passing `session_key` as the
        // resume_id — `Agent::load_session` falls back to a fresh session
        // when the id is unknown, which is the right behavior for the
        // first-ever inbound from this `(sender, thread)`.
        // Nobody names a folder for these sessions (a channel, a scheduled
        // task, the heartbeat), so they work in the configured default. They
        // follow the setting rather than a folder stored for the session:
        // none was ever chosen for it.
        let config = self.current_config();
        let execution_context =
            crate::session::backend::default_execution_context(&config, None).await;
        let backend = AgentBackend::new(
            config,
            self.metrics.clone(),
            Some(session_key),
            self.config_rx.clone(),
            self.cost_event_sink.clone(),
            execution_context,
            self.goal_bus.clone(),
        )
        .await?;
        let host = SessionHost::new(backend);
        self.registry.insert(host.clone());
        Ok(host)
    }

    /// Append an assistant-role message to the session identified by
    /// `session_key`, preferring a live in-memory host (which updates both its
    /// working history and the DB) and falling back to a direct DB append when
    /// no host is live. Used to mirror a proactive/scheduled delivery into the
    /// originating chat transcript so the agent remembers what it said and a
    /// later user reply continues coherently.
    ///
    /// A live host is required for correctness when one exists: it answers off
    /// its in-memory `history`, so a DB-only write would be invisible to it
    /// until the session reloads. The DB fallback covers the common cron case
    /// where no host is live. Does **not** create a session — if no channel
    /// session exists for `session_key` (e.g. a non-default binding whose key
    /// prefix this reconstruction doesn't carry), it is a logged no-op.
    ///
    /// `session_key` is the gateway routing key (`{sender_id}:{thread_id}`,
    /// optionally binding-prefixed). The `channel_sessions` table maps that key
    /// to the actual `session_id` (a UUID), which is what both the
    /// [`SessionRegistry`] and the transcript are keyed by. We therefore resolve
    /// the UUID first, then prefer the live host under it, falling back to a
    /// direct DB append under the same UUID.
    pub async fn append_assistant_message(
        &self,
        channel: &str,
        session_key: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        let db = cortex::db::Database::open().await?;
        let Some(session_id) = db.lookup_channel_session(channel, session_key).await? else {
            tracing::debug!(
                session_key,
                channel,
                "no existing channel session to mirror delivery into; skipping"
            );
            return Ok(());
        };
        if let Some(host) = self.registry.get(&session_id) {
            return host.append_assistant_message(text).await;
        }
        db.insert_message(&session_id, "assistant", Some(text), None, None, None, None)
            .await?;
        Ok(())
    }
}

/// The notice for a turn rejected by the emergency stop (`borg pause`), or
/// `None` when new turns may run. Reads the settings DB directly (not the
/// cached config watch) so a pause written by the CLI in another process gates
/// the very next turn, and so a corrupt flag fails safe to paused. A DB that
/// cannot even be opened is "unreadable" for the same fail-safe purpose —
/// nothing downstream would work anyway.
pub(crate) async fn emergency_pause_notice() -> Option<String> {
    // Read-only: this runs on every turn, and the check only reads, so it
    // must not run the migration check or contend for the writer lock.
    let reason = match cortex::db::Database::open_readonly().await {
        Ok(db) => {
            if !cortex::emergency_pause::is_engaged(&db).await {
                return None;
            }
            cortex::emergency_pause::details(&db).await.0
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "emergency-pause check could not open DB — failing safe to paused"
            );
            None
        }
    };
    Some(cortex::emergency_pause::paused_notice(reason.as_deref()))
}

/// Build the short-circuit stream returned instead of running a turn while
/// the emergency pause is engaged. User turns get the paused notice as a
/// single `TextDelta` before the channel closes (the gateway's collect loop
/// treats channel-close as turn completion, so the notice is delivered like
/// a normal one-line reply). Internal turns (heartbeat, greeting, proactive
/// delivery) are deferred silently — same shape as the busy-session defer —
/// so a pause never posts notices into channels on the agent's own cadence.
/// The token is pre-cancelled because no live turn sits behind it.
fn paused_turn_stream(
    kind: TurnKind,
    notice: String,
) -> (mpsc::Receiver<AgentEvent>, CancellationToken) {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let (tx, rx) = mpsc::channel::<AgentEvent>(1);
    if matches!(kind, TurnKind::User) {
        // Capacity 1 and nothing else in flight: try_send cannot fail here,
        // but a full/closed channel would only drop the courtesy notice.
        if tx.try_send(AgentEvent::TextDelta(notice)).is_err() {
            tracing::warn!("paused-turn notice could not be enqueued");
        }
    }
    drop(tx);
    (rx, cancelled)
}

impl DaemonSessionExecutor {
    /// [`SessionExecutor::start_turn`], with `pin` laid over the config for
    /// this turn only — a scheduled task running on its own model.
    pub async fn start_turn_pinned(
        &self,
        turn: InboundTurn,
        pin: Option<cortex::agent::ConfigPin>,
    ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
        // Emergency stop (`borg pause`): reject NEW turns before any host is
        // created or any in-flight turn is cancelled.
        if let Some(notice) = emergency_pause_notice().await {
            tracing::info!(
                session_key = %turn.session_key,
                kind = ?turn.kind,
                "turn rejected: emergency pause engaged (`borg resume` to continue)"
            );
            return Ok(paused_turn_stream(turn.kind, notice));
        }

        let host = self.ensure_host(&turn.session_key).await?;

        match turn.kind {
            TurnKind::User => {
                // A new user message replaces a stalled in-flight reply.
                // Matches today's gateway semantics: the underlying
                // `AgentBackend::run_turn` `try_lock` rejects genuinely-
                // overlapping turns, but cancellation here lets the prior
                // backend turn unblock its mutex before our new turn grabs it.
                host.cancel_turn().await;
            }
            TurnKind::Internal => {
                // Internal/system turns (heartbeat, greeting, proactive
                // delivery, async sub-agent completion) must NEVER abort a live
                // turn. If the session is busy, defer: hand back an
                // immediately-closed stream so the caller winds down cleanly
                // without interrupting. The internal source re-fires on its own
                // cadence (heartbeats tick again; greet sessions are never busy).
                //
                // The `is_busy()` gate is best-effort: it's a read outside the
                // turn-state lock and the user's primary turns enter via gRPC
                // `Send` (host.start_turn) directly, not through this executor.
                // That's sufficient today because every internal turn runs on an
                // isolated session key (`heartbeat:*`, `greet:*`) that no user
                // turn shares. Race-free deferral on a *shared* session — and an
                // explicit "deferred" outcome the caller can distinguish from
                // "ran, produced nothing" — lands with async sub-agent re-entry.
                if host.is_busy() {
                    tracing::debug!(
                        session_key = %turn.session_key,
                        "internal turn deferred: session busy — not interrupting in-flight turn"
                    );
                    // Pre-cancelled token: there is no live turn behind it, so a
                    // caller that calls `.cancel()`/`.cancelled()` sees an
                    // already-finished turn rather than a token wired to nothing.
                    let cancelled = CancellationToken::new();
                    cancelled.cancel();
                    let (tx, rx) = mpsc::channel::<AgentEvent>(1);
                    drop(tx);
                    return Ok((rx, cancelled));
                }
                // Idle: no cancel needed; fall through and run normally.
            }
        }

        if let Some(pin) = pin {
            host.pin_next_turn(pin);
        }
        // Subscribe BEFORE start_turn so we can't miss the first event.
        let sub = host.subscribe();
        let (cancel, baseline) = host.start_turn(turn.text, turn.images, None, None).await;
        let (tx, rx) = mpsc::channel::<AgentEvent>(64);

        // Bridge proto broadcast events back to core AgentEvents for the
        // gateway. Closes when:
        //   - the broadcast channel sees a terminal event (TurnComplete /
        //     Error — including the Error emitted by the backend after
        //     cancel),
        //   - the receiver `rx` is dropped (gateway gave up),
        //   - the broadcast channel itself closes (host dropped).
        //
        // We deliberately do NOT short-circuit on the cancel token here:
        // cancellation flows through the backend, which emits a terminal
        // Error event, which we MUST forward to the gateway so its
        // `collect_agent_response` loop can wind down cleanly. Watching
        // `cancel` ourselves would race against that final event and
        // deliver an empty / partial response.
        tokio::spawn(bridge_turn(host, sub, baseline, tx));

        Ok((rx, cancel))
    }

    /// How many event streams are attached to `session_key`'s live host; 0
    /// when none is live. A turn this executor started holds one of them.
    pub fn watchers(&self, session_key: &str) -> usize {
        self.registry
            .peek(session_key)
            .map_or(0, |host| host.subscriber_count())
    }
}

/// Forwards one turn's events from `host` to the surface that started it,
/// until the turn ends or that surface stops listening.
pub(super) async fn bridge_turn(
    host: SessionHost,
    mut sub: broadcast::Receiver<protocols::session::AgentEvent>,
    baseline: u64,
    tx: mpsc::Sender<AgentEvent>,
) {
    loop {
        match sub.recv().await {
            Ok(pb) => {
                if pb.event_seq <= baseline {
                    continue;
                }
                answer_approval_nobody_can_see(&host, &pb);
                let is_terminal = convert::is_terminal(&pb);
                if let Some(core_evt) = convert::from_proto(pb) {
                    if tx.send(core_evt).await.is_err() {
                        break;
                    }
                }
                if is_terminal {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(skipped = n, "executor bridge lagged on broadcast channel");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// The surfaces that start a turn here cannot show an approval card: a
/// channel has no buttons and a scheduled run has no reader. When no window
/// has the conversation open either, the question is answered "nobody here"
/// at once. The agent skips that one action and says so in its reply; left
/// open, the turn would sit until a timeout ended it with no reply at all.
///
/// The bridge's own subscription is the one watcher that is always there.
fn answer_approval_nobody_can_see(host: &SessionHost, event: &protocols::session::AgentEvent) {
    use protocols::session::agent_event::Kind;
    let Some(Kind::ApprovalRequest(request)) = &event.kind else {
        return;
    };
    if host.subscriber_count() > 1 {
        return;
    }
    let nobody = cortex::approval::ApprovalDecision::Unavailable.as_wire();
    match host.respond_to_prompt(&request.prompt_id, nobody) {
        Ok(()) => tracing::info!(
            tool = %request.tool,
            "approval unavailable: no window has this conversation open"
        ),
        // Answered or retired in the meantime; the turn is not waiting on it.
        Err(e) => tracing::debug!("approval not answered for an unwatched turn: {e:#}"),
    }
}

#[async_trait]
impl SessionExecutor for DaemonSessionExecutor {
    async fn start_turn(
        &self,
        turn: InboundTurn,
    ) -> anyhow::Result<(mpsc::Receiver<AgentEvent>, CancellationToken)> {
        self.start_turn_pinned(turn, None).await
    }

    async fn cancel(&self, session_key: &str) -> bool {
        // The gateway's `/stop`: an explicit stop ends the session's
        // sub-agents as well as the turn.
        if let Some(host) = self.registry.get(session_key) {
            host.stop().await;
            true
        } else {
            false
        }
    }

    async fn cancel_all(&self) -> usize {
        let ids = self.registry.live_ids();
        let mut count = 0usize;
        for id in &ids {
            if let Some(host) = self.registry.get(id) {
                host.cancel_turn().await;
                count += 1;
            }
        }
        count
    }

    async fn active_turns(&self) -> usize {
        // `peek`: a status poll must not refresh last-activity, or idle
        // sessions would never hit their eviction TTL.
        self.registry
            .live_ids()
            .iter()
            .filter_map(|id| self.registry.peek(id))
            .filter(super::SessionHost::is_busy)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_config_prefers_live_watcher_value_for_new_sessions() {
        let mut startup = Config::default();
        startup.llm.model = "startup-model".to_string();

        let mut live = startup.clone();
        live.llm.model = "live-model".to_string();

        let (tx, rx) = watch::channel(startup.clone());
        tx.send_replace(live.clone());

        // Simulate an operator update that happened after executor startup.
        // New hosts must see the watcher's current value immediately rather
        // than waiting for a later has_changed() edge inside Agent.
        let executor = DaemonSessionExecutor::new(
            SessionRegistry::new(),
            startup,
            BorgMetrics::noop(),
            Some(rx),
            None,
            None,
        );

        assert_eq!(executor.current_config().llm.model, live.llm.model);
    }

    #[tokio::test]
    async fn paused_user_turn_delivers_the_notice_then_ends_the_turn() {
        // Spec: while `borg pause` is engaged, an interactive/gateway turn
        // must come back as a brief notice — not silence (the user would
        // think the agent is broken) and not a hung stream (the gateway's
        // collect loop would wait out its full timeout).
        let (mut rx, cancel) = paused_turn_stream(
            TurnKind::User,
            cortex::emergency_pause::paused_notice(Some("incident response")),
        );
        let first = rx.recv().await;
        match first {
            Some(AgentEvent::TextDelta(text)) => {
                assert!(
                    text.contains("borg is paused") && text.contains("borg resume"),
                    "notice must name the resume command: {text}"
                );
                assert!(
                    text.contains("incident response"),
                    "operator reason must ride along: {text}"
                );
            }
            Some(_) => panic!("expected the paused notice as a text delta, got another event"),
            None => panic!("stream closed without delivering the paused notice"),
        }
        assert!(
            rx.recv().await.is_none(),
            "the stream must close after the notice so the turn terminates"
        );
        assert!(
            cancel.is_cancelled(),
            "no live turn backs the token; it must read as already finished"
        );
    }

    #[tokio::test]
    async fn paused_internal_turn_defers_silently() {
        // Heartbeats/greetings re-fire on their own cadence — a pause must
        // defer them without posting pause notices into channels.
        let (mut rx, cancel) = paused_turn_stream(
            TurnKind::Internal,
            cortex::emergency_pause::paused_notice(None),
        );
        assert!(
            rx.recv().await.is_none(),
            "internal turns must produce no output while paused"
        );
        assert!(cancel.is_cancelled());
    }
}
