use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex, Semaphore};
use tracing::{info, warn};

/// How long a per-session consumer stays alive without messages before exiting.
const IDLE_TIMEOUT: Duration = Duration::from_secs(cortex::constants::SESSION_IDLE_TIMEOUT_SECS);

/// Maximum buffered messages per session before backpressure kicks in.
const QUEUE_CAPACITY: usize = cortex::constants::SESSION_QUEUE_CAPACITY;

/// Maximum number of concurrent session consumers to prevent memory exhaustion.
const MAX_ACTIVE_SESSIONS: usize = cortex::constants::MAX_ACTIVE_SESSIONS;

/// Maximum sessions a single sender can create across all channels/threads.
const MAX_SESSIONS_PER_SENDER: usize = cortex::constants::MAX_SESSIONS_PER_SENDER;

/// Brief window to coalesce rapid-fire messages from the same session.
const COALESCE_WINDOW: Duration =
    Duration::from_millis(cortex::constants::SESSION_COALESCE_WINDOW_MS);

/// The sender segment of a session key.
///
/// Keys are `channel:sender` or `channel:sender:sub` depending on the channel,
/// so the sender is always the second `:`-delimited field. Returns `None` for
/// a key with no second field.
fn sender_segment(session_key: &str) -> Option<&str> {
    session_key.split(':').nth(1)
}

/// A unit of work to be processed sequentially within a session.
pub type WorkFn = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Per-session sequential work queue.
///
/// Ensures work items targeting the same session key are processed in order,
/// while different sessions can be processed concurrently (up to semaphore limit).
pub struct SessionQueue {
    senders: Arc<Senders>,
    semaphore: Arc<Semaphore>,
    /// Most live consumers one sender may hold at once.
    max_sessions_per_sender: usize,
}

impl SessionQueue {
    /// Build a queue capped at `max_concurrent` simultaneously-executing agent turns.
    pub fn new(max_concurrent: usize) -> Self {
        Self::with_sender_limit(max_concurrent, MAX_SESSIONS_PER_SENDER)
    }

    /// [`SessionQueue::new`] with a custom per-sender consumer cap. The
    /// webhook default assumes a few threads per sender; a transport whose
    /// key is per sender *per group* (Signal) needs room for every group the
    /// sender is in, or a chatty member of many groups is silently dropped.
    pub fn with_sender_limit(max_concurrent: usize, max_sessions_per_sender: usize) -> Self {
        Self {
            senders: Arc::new(Mutex::new(HashMap::new())),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            max_sessions_per_sender: max_sessions_per_sender.max(1),
        }
    }

    /// Enqueue a unit of work for sequential processing within its session.
    /// Spawns a new consumer task if this is the first message for the session.
    /// Returns `false` if the queue is at capacity and the work was dropped.
    pub async fn enqueue(&self, session_key: String, work: WorkFn) -> bool {
        // Fast path: try to send to an existing consumer without holding the lock during send
        let existing_tx = {
            let senders = self.senders.lock().await;
            senders.get(&session_key).cloned()
        };
        if let Some(tx) = existing_tx {
            match tx.send(work).await {
                Ok(()) => return true,
                Err(send_err) => {
                    // Channel closed — consumer exited, remove stale sender and fall through
                    remove_if_same(&mut *self.senders.lock().await, &session_key, &tx);
                    return self.spawn_new_consumer(session_key, send_err.0).await;
                }
            }
        }

        self.spawn_new_consumer(session_key, work).await
    }

    /// [`SessionQueue::enqueue`] for a caller that must not wait: a full
    /// session queue returns `false` at once instead of parking the caller
    /// until the consumer catches up. An HTTP handler uses it to answer "try
    /// again later" while the request is still open.
    pub async fn try_enqueue(&self, session_key: String, work: WorkFn) -> bool {
        let mut senders = self.senders.lock().await;
        let work = match senders.get(&session_key).cloned() {
            Some(tx) => match tx.try_send(work) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    warn!("Session queue for '{session_key}' is full, refusing work");
                    return false;
                }
                // Consumer exited: drop its sender and start a new one.
                Err(mpsc::error::TrySendError::Closed(work)) => {
                    remove_if_same(&mut senders, &session_key, &tx);
                    work
                }
            },
            None => work,
        };
        self.do_spawn(&mut senders, session_key, work).await
    }

    /// Validate capacity limits and spawn a new session consumer.
    async fn spawn_new_consumer(&self, session_key: String, work: WorkFn) -> bool {
        let mut senders = self.senders.lock().await;

        // Re-check: another task may have created a consumer while we waited for the lock
        if let Some(tx) = senders.get(&session_key).cloned() {
            drop(senders);
            match tx.send(work).await {
                Ok(()) => return true,
                Err(send_err) => {
                    // Consumer exited between get and send — clean up and spawn fresh
                    let mut senders = self.senders.lock().await;
                    remove_if_same(&mut senders, &session_key, &tx);
                    // Another enqueue may have installed a live consumer in
                    // the meantime; a second one would run two turns for
                    // this session at once.
                    if let Some(live) = senders.get(&session_key).cloned() {
                        drop(senders);
                        return live.send(send_err.0).await.is_ok();
                    }
                    return self.do_spawn(&mut senders, session_key, send_err.0).await;
                }
            }
        }

        self.do_spawn(&mut senders, session_key, work).await
    }

    /// Check capacity limits and spawn a consumer. Caller must hold the lock.
    async fn do_spawn(
        &self,
        senders: &mut HashMap<String, mpsc::Sender<WorkFn>>,
        session_key: String,
        work: WorkFn,
    ) -> bool {
        if senders.len() >= MAX_ACTIVE_SESSIONS {
            warn!(
                "Session queue at capacity ({MAX_ACTIVE_SESSIONS}), dropping work for '{session_key}'"
            );
            return false;
        }

        // Enforce the per-sender session limit by comparing the sender segment
        // of each key. The previous `contains(":{sender}:")` probe required a
        // trailing colon, so it silently never matched two-segment keys
        // (Twilio SMS/WhatsApp emit `channel:sender`) — one SMS sender could
        // occupy the whole pool. Segment equality is also exact, so
        // `+15551234` no longer counts against `+915551234`.
        if let Some(sender_id) = sender_segment(&session_key) {
            let sender_count = senders
                .keys()
                .filter(|k| sender_segment(k) == Some(sender_id))
                .count();
            if sender_count >= self.max_sessions_per_sender {
                warn!(
                    "Sender '{sender_id}' at session limit ({}), dropping work for '{session_key}'",
                    self.max_sessions_per_sender
                );
                return false;
            }
        }

        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let semaphore = self.semaphore.clone();
        let cleanup_senders = self.senders.clone();
        let key = session_key.clone();

        if tx.send(work).await.is_err() {
            warn!("Failed to enqueue first work item for session '{session_key}'");
            return false;
        }

        let tx_for_cleanup = tx.clone();
        senders.insert(session_key, tx);

        tokio::spawn(async move {
            session_consumer(&key, rx, semaphore, &cleanup_senders, &tx_for_cleanup).await;
            // Only our own sender. An enqueue that saw the closed channel may
            // already have installed a replacement consumer; removing its
            // sender would let a third one start and run two turns for one
            // session at once.
            remove_if_same(&mut *cleanup_senders.lock().await, &key, &tx_for_cleanup);
            info!("Session queue for '{key}' cleaned up after idle timeout");
        });

        true
    }

    /// Number of live session consumers — lets handler tests observe whether
    /// a request started a turn.
    #[cfg(test)]
    pub(crate) async fn active_sessions(&self) -> usize {
        self.senders.lock().await.len()
    }
}

/// Remove `session_key`'s sender only when it is `tx`'s channel, so a stale
/// handle never removes the live consumer that replaced it.
fn remove_if_same(
    senders: &mut HashMap<String, mpsc::Sender<WorkFn>>,
    session_key: &str,
    tx: &mpsc::Sender<WorkFn>,
) {
    if senders
        .get(session_key)
        .is_some_and(|current| current.same_channel(tx))
    {
        senders.remove(session_key);
    }
}

/// The map of live consumers: session key → the sender of its queue.
type Senders = Mutex<HashMap<String, mpsc::Sender<WorkFn>>>;

/// Process work items for a single session sequentially.
/// Acquires a semaphore permit before each work item to respect global concurrency limits.
/// Exits after IDLE_TIMEOUT of inactivity.
async fn session_consumer(
    session_key: &str,
    mut rx: mpsc::Receiver<WorkFn>,
    semaphore: Arc<Semaphore>,
    senders: &Senders,
    own_tx: &mpsc::Sender<WorkFn>,
) {
    loop {
        let first_work = match tokio::time::timeout(IDLE_TIMEOUT, rx.recv()).await {
            Ok(Some(work)) => work,
            Ok(None) => break,
            Err(_) => match take_or_retire(session_key, &mut rx, senders, own_tx).await {
                Some(work) => work,
                None => break,
            },
        };

        // Coalesce: collect additional work items that arrive within the window.
        // This handles rapid-fire messages (e.g. 10 Slack messages in 1 second).
        let mut batch: Vec<WorkFn> = vec![first_work];
        let deadline = tokio::time::Instant::now() + COALESCE_WINDOW;
        while let Ok(Some(work)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            batch.push(work);
        }

        // Acquire global concurrency permit
        let _permit = match semaphore.acquire().await {
            Ok(p) => p,
            Err(_) => {
                warn!("Session queue semaphore closed for '{session_key}'");
                break;
            }
        };

        for work in batch {
            work.await;
        }
    }
    // Closed by `take_or_retire`, or never to be read again. A caller that
    // took its handle before the consumer left the map can still have sent:
    // that work was accepted, so it runs.
    rx.close();
    while let Ok(work) = rx.try_recv() {
        match semaphore.acquire().await {
            Ok(_permit) => work.await,
            Err(_) => break,
        }
    }
    info!("Session consumer for '{session_key}' exiting");
}

/// An idle consumer's exit, decided under the map lock: the work that
/// arrived at the last moment, or `None` once the consumer has left the map
/// and closed its queue.
///
/// A sender that got work in between the idle timer and the exit was told
/// the work is queued. Without the lock that work would be dropped with the
/// queue; with it, a caller either finds this consumer still taking work or
/// finds none and starts a new one.
async fn take_or_retire(
    session_key: &str,
    rx: &mut mpsc::Receiver<WorkFn>,
    senders: &Senders,
    own_tx: &mpsc::Sender<WorkFn>,
) -> Option<WorkFn> {
    let mut senders = senders.lock().await;
    if let Ok(work) = rx.try_recv() {
        return Some(work);
    }
    remove_if_same(&mut senders, session_key, own_tx);
    rx.close();
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn sender_segment_matches_two_and_three_segment_keys() {
        // Regression: the per-sender cap probed for the substring
        // ":{sender}:", which needs a trailing colon. Twilio SMS/WhatsApp emit
        // the two-segment `channel:sender`, so the probe never matched its own
        // key, `sender_count` was always 0, and MAX_SESSIONS_PER_SENDER was
        // never enforced — one SMS sender could starve the whole pool.
        assert_eq!(sender_segment("sms:+15551234"), Some("+15551234"));
        assert_eq!(sender_segment("slack:U123:C456"), Some("U123"));
        assert_eq!(sender_segment("nocolon"), None);

        // Exact segment equality, so one sender is not counted against another
        // whose id merely contains it.
        assert_ne!(
            sender_segment("sms:+15551234"),
            sender_segment("sms:+915551234")
        );
    }

    #[tokio::test]
    async fn processes_work_sequentially_per_session() {
        let counter = Arc::new(AtomicU32::new(0));

        let queue = SessionQueue::new(10);

        for i in 0..5 {
            let c = counter.clone();
            queue
                .enqueue(
                    "session-1".to_string(),
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        let _ = i;
                    }),
                )
                .await;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn different_sessions_get_separate_queues() {
        let counter = Arc::new(AtomicU32::new(0));

        let queue = SessionQueue::new(10);

        for key in &["session-a", "session-b", "session-c"] {
            let c = counter.clone();
            queue
                .enqueue(
                    key.to_string(),
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                    }),
                )
                .await;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(counter.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn respects_concurrency_limit() {
        let active = Arc::new(AtomicU32::new(0));
        let max_seen = Arc::new(AtomicU32::new(0));

        let queue = SessionQueue::new(2); // Only 2 concurrent

        for i in 0..4 {
            let a = active.clone();
            let m = max_seen.clone();
            queue
                .enqueue(
                    format!("session-{i}"),
                    Box::pin(async move {
                        let current = a.fetch_add(1, Ordering::SeqCst) + 1;
                        m.fetch_max(current, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        a.fetch_sub(1, Ordering::SeqCst);
                    }),
                )
                .await;
        }

        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(max_seen.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test]
    async fn processes_in_strict_fifo_order_per_session() {
        // The count-only existing test passes even if work is reordered.
        // This one pins ordering: every item appends its index to a shared vec
        // and yields, so a non-sequential consumer would interleave indices.
        let observed = Arc::new(Mutex::new(Vec::<u32>::new()));

        let queue = SessionQueue::new(10);

        for i in 0..5u32 {
            let obs = observed.clone();
            queue
                .enqueue(
                    "channel:user:thread".to_string(),
                    Box::pin(async move {
                        // Yield so a concurrent consumer would have a chance to interleave.
                        tokio::task::yield_now().await;
                        obs.lock().await.push(i);
                    }),
                )
                .await;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
        let final_order = observed.lock().await.clone();
        assert_eq!(final_order, vec![0, 1, 2, 3, 4]);
    }

    /// A queue built with a larger per-sender cap keeps accepting one
    /// sender's keys past the webhook default, and still stops at its own
    /// cap — Signal keys per sender per group and must not go silent on a
    /// member of many groups.
    #[tokio::test]
    async fn with_sender_limit_raises_the_per_sender_cap() {
        let cap = MAX_SESSIONS_PER_SENDER + 5;
        let queue = SessionQueue::with_sender_limit(10, cap);
        let gate = Arc::new(tokio::sync::Notify::new());

        for i in 0..cap {
            let g = gate.clone();
            let accepted = queue
                .enqueue(
                    format!("signal:alice:{i}"),
                    Box::pin(async move {
                        g.notified().await;
                    }),
                )
                .await;
            assert!(
                accepted,
                "conversation #{i} for alice must be accepted under a cap of {cap}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let past_cap = queue
            .enqueue(format!("signal:alice:{cap}"), Box::pin(async {}))
            .await;
        assert!(!past_cap, "the raised cap is still a cap");

        gate.notify_waiters();
    }

    #[tokio::test]
    async fn enqueue_returns_false_when_per_sender_quota_hit() {
        // Session keys use the format "channel:sender:sub". The per-sender cap
        // looks for the `:sender:` substring in any registered key.
        let queue = SessionQueue::new(10);

        // Block every consumer so the senders map stays at MAX_SESSIONS_PER_SENDER.
        let gate = Arc::new(tokio::sync::Notify::new());

        for i in 0..MAX_SESSIONS_PER_SENDER {
            let g = gate.clone();
            let accepted = queue
                .enqueue(
                    format!("chan:alice:{i}"),
                    Box::pin(async move {
                        g.notified().await;
                    }),
                )
                .await;
            assert!(accepted, "session #{i} for alice must be accepted");
        }

        // Give the spawned consumers a tick to actually register & block on the gate.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Alice's next session must be dropped.
        let dropped = queue
            .enqueue(
                format!("chan:alice:{MAX_SESSIONS_PER_SENDER}"),
                Box::pin(async {}),
            )
            .await;
        assert!(
            !dropped,
            "alice past quota must be rejected, got accepted=true"
        );

        // A different sender is unaffected (proves the cap is per-sender, not global).
        let bob = queue
            .enqueue("chan:bob:0".to_string(), Box::pin(async {}))
            .await;
        assert!(bob, "bob's first session must be accepted");

        // Release the blocked consumers so they can clean up before the test ends.
        for _ in 0..MAX_SESSIONS_PER_SENDER {
            gate.notify_one();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn coalesce_window_delays_batch_start_until_window_elapses() {
        // The coalesce deadline is `now + COALESCE_WINDOW`: after the first
        // item arrives the consumer holds it open for the window so rapid
        // follow-ups join the same batch. A deadline in the past would run
        // each item immediately and defeat coalescing entirely.
        let queue = SessionQueue::new(10);
        let ran = Arc::new(AtomicU32::new(0));

        let c = ran.clone();
        queue
            .enqueue(
                "chan:sender".to_string(),
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .await;

        // Let the consumer task pick up the item without advancing the clock.
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "work must not execute before the coalesce window closes"
        );

        tokio::time::advance(COALESCE_WINDOW + Duration::from_millis(1)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            ran.load(Ordering::SeqCst),
            1,
            "work must execute once the coalesce window elapses"
        );
    }

    #[tokio::test]
    async fn coalesces_rapid_messages() {
        let call_count = Arc::new(AtomicU32::new(0));

        let queue = SessionQueue::new(10);

        // Send 5 messages rapidly to the same session — they should be batched
        // into a single coalesce window
        for _ in 0..5 {
            let c = call_count.clone();
            queue
                .enqueue(
                    "session-1".to_string(),
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                    }),
                )
                .await;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
        // All 5 should have been processed (coalescing groups them but still runs each)
        assert_eq!(call_count.load(Ordering::SeqCst), 5);
    }

    /// Work that arrives as the idle timer fires was accepted, so it must
    /// run: the consumer takes it and stays. With nothing waiting it leaves
    /// the map and closes the queue, and a later sender is told so.
    #[tokio::test]
    async fn an_idle_consumer_takes_late_work_before_it_retires() {
        let senders: Senders = Mutex::new(HashMap::new());
        let (tx, mut rx) = mpsc::channel::<WorkFn>(4);
        senders
            .lock()
            .await
            .insert("chan:s".to_string(), tx.clone());
        let ran = Arc::new(AtomicU32::new(0));
        let counted = ran.clone();
        tx.try_send(Box::pin(async move {
            counted.fetch_add(1, Ordering::SeqCst);
        }))
        .unwrap_or_else(|_| panic!("queue has room"));

        let late = take_or_retire("chan:s", &mut rx, &senders, &tx)
            .await
            .expect("late work must be taken, not dropped");
        late.await;
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert!(
            senders.lock().await.contains_key("chan:s"),
            "a consumer with work stays in the map"
        );

        assert!(take_or_retire("chan:s", &mut rx, &senders, &tx)
            .await
            .is_none());
        assert!(senders.lock().await.is_empty(), "retired: out of the map");
        assert!(
            matches!(
                tx.try_send(Box::pin(async {})),
                Err(mpsc::error::TrySendError::Closed(_))
            ),
            "a retired consumer's queue must refuse work, not accept and drop it"
        );
    }

    /// End to end: work sent on a handle taken before the consumer retired
    /// still runs, and work after an idle exit starts a new consumer.
    #[tokio::test(start_paused = true)]
    async fn work_after_an_idle_exit_still_runs() {
        let queue = SessionQueue::new(4);
        let ran = Arc::new(AtomicU32::new(0));
        for _ in 0..2 {
            let counted = ran.clone();
            assert!(
                queue
                    .try_enqueue(
                        "chan:s".to_string(),
                        Box::pin(async move {
                            counted.fetch_add(1, Ordering::SeqCst);
                        }),
                    )
                    .await
            );
            // Past the idle timeout: the consumer retires in between.
            tokio::time::sleep(IDLE_TIMEOUT + Duration::from_secs(1)).await;
            assert_eq!(queue.active_sessions().await, 0, "idle consumer left");
        }
        assert_eq!(ran.load(Ordering::SeqCst), 2);
    }

    /// A consumer that exits after its replacement is installed must not
    /// remove the replacement's sender: the next enqueue would then start a
    /// third consumer beside it.
    #[tokio::test]
    async fn a_stale_sender_does_not_remove_its_replacement() {
        let mut senders: HashMap<String, mpsc::Sender<WorkFn>> = HashMap::new();
        let (old_tx, _old_rx) = mpsc::channel::<WorkFn>(1);
        let (new_tx, _new_rx) = mpsc::channel::<WorkFn>(1);
        senders.insert("chan:sender".to_string(), new_tx.clone());

        remove_if_same(&mut senders, "chan:sender", &old_tx);
        assert!(
            senders
                .get("chan:sender")
                .is_some_and(|tx| tx.same_channel(&new_tx)),
            "the stale handle removed the live sender"
        );

        remove_if_same(&mut senders, "chan:sender", &new_tx);
        assert!(senders.is_empty(), "a consumer removes its own sender");
    }

    #[tokio::test]
    async fn try_enqueue_refuses_a_full_session_and_keeps_the_others_open() {
        let queue = SessionQueue::new(10);
        let gate = Arc::new(tokio::sync::Notify::new());
        let ran = Arc::new(AtomicU32::new(0));
        let blocked = |gate: Arc<tokio::sync::Notify>, ran: Arc<AtomicU32>| -> WorkFn {
            Box::pin(async move {
                gate.notified().await;
                ran.fetch_add(1, Ordering::SeqCst);
            })
        };

        // The first item is taken by the consumer and blocks it; the channel
        // then holds QUEUE_CAPACITY more.
        assert!(
            queue
                .try_enqueue("hook:a".into(), blocked(gate.clone(), ran.clone()))
                .await
        );
        tokio::time::sleep(COALESCE_WINDOW + Duration::from_millis(100)).await;
        let mut accepted = 0;
        for _ in 0..QUEUE_CAPACITY + 8 {
            if queue
                .try_enqueue("hook:a".into(), blocked(gate.clone(), ran.clone()))
                .await
            {
                accepted += 1;
            }
        }
        assert_eq!(accepted, QUEUE_CAPACITY, "a full session refuses more work");
        assert!(
            queue.try_enqueue("hook:b".into(), Box::pin(async {})).await,
            "another session is not affected"
        );
        assert_eq!(queue.active_sessions().await, 2);

        // Release the blocked items so the consumer can finish.
        for _ in 0..=QUEUE_CAPACITY {
            gate.notify_one();
            tokio::task::yield_now().await;
        }
    }
}
