//! A turn and whatever else holds the agent when it starts.
//!
//! Seen live: a subscription run that started the instant the run before it
//! ended failed with "Another turn is still running", because a window with
//! the conversation open was reading it at that moment. A short reader is not
//! a turn; only a real overlap is refused.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use borgd::session::backend::{AgentBackend, SessionBackend, TURN_OVERLAP};
use cortex::agent::AgentEvent;
use cortex::config::Config;
use cortex::telemetry::BorgMetrics;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// `BORG_HOME` is process-global; the guard is held across `.await` points.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn backend() -> (
    Arc<AgentBackend>,
    tempfile::TempDir,
    tokio::sync::MutexGuard<'static, ()>,
) {
    let guard = ENV_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: serialized by `ENV_LOCK`; read during backend construction.
    unsafe { std::env::set_var("BORG_HOME", tmp.path()) };
    let backend = AgentBackend::new(
        Config::default(),
        BorgMetrics::default(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("backend builds without an LLM provider");
    (backend, tmp, guard)
}

/// Run a turn to its end and return the errors it reported.
async fn turn_errors(backend: &AgentBackend) -> Vec<String> {
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
    backend
        .run_turn(
            "hello".to_string(),
            Vec::new(),
            tx,
            CancellationToken::new(),
            None,
        )
        .await;
    let mut errors = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Error(e) = event {
            errors.push(e);
        }
    }
    errors
}

/// The shell command stands in for any call that holds the agent.
fn hold_agent(backend: &Arc<AgentBackend>, command: &'static str) -> tokio::task::JoinHandle<()> {
    let holder = backend.clone();
    tokio::spawn(async move {
        holder
            .exec_shell(command, 10_000)
            .await
            .expect("exec_shell");
    })
}

/// The wait itself is tested on a paused clock beside the code. Here: the
/// turn goes through it. Whatever the machine's load does to the timing, a
/// turn is never refused at once while a short call holds the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_is_not_refused_at_once_by_a_short_call_that_holds_the_agent() {
    let (backend, _tmp, _guard) = backend().await;
    let held = hold_agent(&backend, "sleep 0.4");
    tokio::time::sleep(Duration::from_millis(150)).await;

    let started = Instant::now();
    let errors = turn_errors(&backend).await;
    let waited = started.elapsed();
    if errors.iter().any(|e| e == TURN_OVERLAP) {
        assert!(
            waited >= Duration::from_millis(700),
            "refused after {waited:?}, with no wait for the call to end"
        );
    }
    held.await.expect("join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_is_refused_soon_when_the_agent_stays_held() {
    let (backend, _tmp, _guard) = backend().await;
    let held = hold_agent(&backend, "sleep 5");
    tokio::time::sleep(Duration::from_millis(1_000)).await;

    let errors = turn_errors(&backend).await;
    assert_eq!(errors, [TURN_OVERLAP]);
    assert!(!held.is_finished(), "refused, not queued behind the call");
    held.await.expect("join");
}
