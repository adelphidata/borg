//! A turn and whatever else holds the agent when it starts.
//!
//! Seen live: a subscription run that started the instant the run before it
//! ended failed with "Another turn is still running", because a window with
//! the conversation open was reading it at that moment. A short reader is not
//! a turn; only a real overlap is refused.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use borgd::session::backend::{AgentBackend, SessionBackend};
use cortex::agent::AgentEvent;
use cortex::config::Config;
use cortex::telemetry::BorgMetrics;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const OVERLAP: &str =
    "Another turn is still running in this session. Wait for it to finish, or stop it first.";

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_waits_out_a_short_call_that_holds_the_agent() {
    let (backend, _tmp, _guard) = backend().await;
    let held = hold_agent(&backend, "sleep 0.4");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!held.is_finished(), "the command must still hold the agent");

    let errors = turn_errors(&backend).await;
    assert!(
        held.is_finished(),
        "the turn started before the agent was free"
    );
    assert!(
        !errors.iter().any(|e| e == OVERLAP),
        "a short reader was taken for a second turn: {errors:?}"
    );
    held.await.expect("join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_is_refused_soon_when_the_agent_stays_held() {
    let (backend, _tmp, _guard) = backend().await;
    let held = hold_agent(&backend, "sleep 3");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let started = Instant::now();
    let errors = turn_errors(&backend).await;
    assert!(!held.is_finished(), "the command must still hold the agent");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(errors, [OVERLAP]);
    held.await.expect("join");
}
