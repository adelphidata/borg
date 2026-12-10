//! Integration tests for the four `/goal` Admin RPCs added in the Ralph-loop
//! E2E port: `GetGoal`, `SetGoal`, `ClearGoal`, `PauseGoalOnInterrupt`.
//!
//! Each test seeds a temp BORG_HOME, spins a borgd over a UDS, and drives
//! the tonic-generated client against it. Tests share process state
//! (BORG_HOME is read at every `Database::open()`) so they are serialized
//! through `SERIAL`. We bundle positive AND negative cases per RPC into the
//! same test body — the harness setup cost dwarfs the assertions.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::type_complexity,
    clippy::await_holding_lock
)]

use borgd::daemon::bind_uds;
use borgd::goal_bus::GoalEventBus;
use borgd::grpc::admin::AdminSvc;
use borgd::session::SessionRegistry;
use cortex::db::Database;
use protocols::admin::admin_client::AdminClient;
use protocols::admin::admin_server::AdminServer;
use protocols::admin::{goal_mutation::Op as GoalOp, GoalMutation, GoalRef};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

static SERIAL: Mutex<()> = Mutex::new(());

struct Harness {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    _shutdown: oneshot::Sender<()>,
}

async fn start_harness() -> Harness {
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: tests in this binary are serialized via SERIAL.
    unsafe {
        std::env::set_var("BORG_HOME", tmp.path());
    }
    // Force the DB to materialize and run migrations now so the test body
    // can seed sessions/goals through the same file the handlers reopen.
    let _ = Database::open().await.expect("seed DB open");

    let socket = tmp.path().join("borgd.sock");
    let listener = bind_uds(&socket).expect("bind_uds");
    let stream = UnixListenerStream::new(listener);
    let registry = SessionRegistry::new();
    let bus = GoalEventBus::new();
    let admin = AdminSvc::new(registry).with_goal_bus(bus);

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
        if started.elapsed() > Duration::from_secs(2) {
            panic!("daemon UDS never became connectable");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Harness {
        _tmp: tmp,
        socket,
        _shutdown: tx,
    }
}

async fn channel(socket: &Path) -> Channel {
    let p = socket.to_path_buf();
    Endpoint::try_from(protocols::TONIC_UDS_PLACEHOLDER_URL)
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let p = p.clone();
            async move {
                let s = UnixStream::connect(&p).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(s))
            }
        }))
        .await
        .unwrap()
}

/// Seed a session row (`goals` rows have FK → `sessions.id`).
async fn seed_session(id: &str) {
    let db = Database::open().await.expect("db");
    db.upsert_session(id, 0, 0, 0, "test-model", "test")
        .await
        .expect("seed session");
}

/// Positive: empty session_id resolves to the latest session and returns its
/// current goal. Negative: GetGoal on a session with no goal row returns
/// `present=false`, NOT an error.
#[tokio::test]
async fn get_goal_resolves_latest_and_reports_absence() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    // Negative: no sessions exist at all → present=false.
    let resp = admin
        .get_goal(GoalRef {
            session_id: String::new(),
        })
        .await
        .expect("get_goal call")
        .into_inner();
    assert!(
        !resp.present,
        "with no sessions, empty session_id must report absence (got: {resp:?})"
    );

    // Seed a session + goal, then ask for "latest" → must return that row.
    seed_session("sess-latest").await;
    {
        let db = Database::open().await.unwrap();
        db.insert_goal(
            "sess-latest",
            "ship it",
            cortex::goals::GoalStatus::Active,
            Some(5000),
        )
        .await
        .expect("insert")
        .expect("returned");
    }
    let resp = admin
        .get_goal(GoalRef {
            session_id: String::new(),
        })
        .await
        .expect("get_goal latest")
        .into_inner();
    assert!(resp.present, "latest goal must surface, got: {resp:?}");
    assert_eq!(resp.session_id, "sess-latest");
    assert_eq!(resp.objective, "ship it");
    assert_eq!(resp.status, "active");
    assert!(resp.token_budget_present);
    assert_eq!(resp.token_budget, 5000);

    // Negative: explicit session_id that has no goal row.
    seed_session("sess-without-goal").await;
    let resp = admin
        .get_goal(GoalRef {
            session_id: "sess-without-goal".into(),
        })
        .await
        .expect("get_goal explicit")
        .into_inner();
    assert!(
        !resp.present,
        "session with no goal row must report absence, got: {resp:?}"
    );
}

/// Positive: SetGoal{Create} inserts a new row.
/// Negative: a second SetGoal{Create} on the same session is rejected as
/// AlreadyExists so the client can branch into a Replace flow without
/// parsing the error message.
#[tokio::test]
async fn set_goal_create_rejects_duplicate() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-create").await;
    let detail = admin
        .set_goal(GoalMutation {
            session_id: "sess-create".into(),
            op: GoalOp::Create as i32,
            objective: "first".into(),
            token_budget_present: true,
            token_budget: 1000,
            status: String::new(),
        })
        .await
        .expect("create first")
        .into_inner();
    assert!(detail.present);
    assert_eq!(detail.objective, "first");
    assert_eq!(detail.status, "active");

    let err = admin
        .set_goal(GoalMutation {
            session_id: "sess-create".into(),
            op: GoalOp::Create as i32,
            objective: "second".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect_err("duplicate create must fail");
    assert_eq!(
        err.code(),
        tonic::Code::AlreadyExists,
        "duplicate create must surface as AlreadyExists, got code={:?}, msg={}",
        err.code(),
        err.message()
    );
    assert!(
        err.message().to_lowercase().contains("already exists"),
        "error message should explain the duplicate, got: {}",
        err.message()
    );
}

/// Positive: SetGoal{Replace} with an empty session_id on a fresh DB
/// autocreates a session row and inserts the goal against it. Regression
/// for the `/goal: set failed — Admin.SetGoal{Replace} failed` failure
/// users hit on a freshly-launched TUI before any turn had run.
#[tokio::test]
async fn set_goal_replace_autocreates_session_when_none_exists() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    // Pre-condition: no sessions exist in the fresh DB.
    let pre = Database::open().await.unwrap();
    assert_eq!(
        pre.list_sessions(10).await.unwrap().len(),
        0,
        "harness must start with no sessions"
    );

    // Act: Replace with empty session_id — used to fail with
    // failed_precondition "no active session — start a turn first".
    let detail = admin
        .set_goal(GoalMutation {
            session_id: String::new(),
            op: GoalOp::Replace as i32,
            objective: "ship the goal indicator".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("Replace on empty session_id must succeed")
        .into_inner();

    assert!(detail.present, "returned goal must be present");
    assert_eq!(detail.objective, "ship the goal indicator");
    assert_eq!(detail.status, "active");
    assert!(
        !detail.session_id.is_empty(),
        "daemon must return the autocreated session_id, got: {detail:?}"
    );

    // A `sessions` row now exists, with the same id the goal points at.
    let post = Database::open().await.unwrap();
    let sessions = post.list_sessions(10).await.unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "exactly one autocreated session, got: {sessions:?}"
    );
    assert_eq!(
        sessions[0].id, detail.session_id,
        "autocreated session id must match the goal's session_id"
    );

    // A follow-up GetGoal with empty session_id resolves to the same row.
    let fetched = admin
        .get_goal(GoalRef {
            session_id: String::new(),
        })
        .await
        .expect("get_goal must surface the autocreated row")
        .into_inner();
    assert!(fetched.present);
    assert_eq!(fetched.session_id, detail.session_id);
    assert_eq!(fetched.objective, "ship the goal indicator");
}

/// Positive: SetGoal{Replace} regenerates `goal_id` even when a row already
/// exists, and resets accounting. Also tests the "create on empty" branch.
#[tokio::test]
async fn set_goal_replace_regenerates_goal_id() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-replace").await;
    let first = admin
        .set_goal(GoalMutation {
            session_id: "sess-replace".into(),
            op: GoalOp::Replace as i32,
            objective: "v1".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("replace#1")
        .into_inner();
    let first_id = first.goal_id.clone();
    assert!(!first_id.is_empty());

    let second = admin
        .set_goal(GoalMutation {
            session_id: "sess-replace".into(),
            op: GoalOp::Replace as i32,
            objective: "v2".into(),
            token_budget_present: true,
            token_budget: 7777,
            status: String::new(),
        })
        .await
        .expect("replace#2")
        .into_inner();
    assert_eq!(second.objective, "v2");
    assert_eq!(second.token_budget, 7777);
    assert_eq!(second.status, "active");
    assert_ne!(
        second.goal_id, first_id,
        "Replace must regenerate goal_id so accounting can detect the swap"
    );
    assert_eq!(second.tokens_used, 0, "Replace must reset tokens_used to 0");
}

/// Positive: `set_goal{SetBudget}` changes the budget in place — the objective,
/// goal_id, and accumulated accounting all survive (unlike Replace, which
/// resets them). Also covers clearing the budget back to unbounded.
/// Negative: SetBudget on a session with no goal is a precondition failure.
#[tokio::test]
async fn set_goal_budget_changes_in_place_and_preserves_accounting() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-budget").await;
    let created = admin
        .set_goal(GoalMutation {
            session_id: "sess-budget".into(),
            op: GoalOp::Create as i32,
            objective: "ship it".into(),
            token_budget_present: true,
            token_budget: 1000,
            status: String::new(),
        })
        .await
        .expect("create")
        .into_inner();
    let original_id = created.goal_id.clone();

    // Charge some usage directly against the DB (same BORG_HOME the
    // handler reopens) so we can prove SetBudget preserves it.
    {
        let db = Database::open().await.expect("open db");
        db.account_goal_usage("sess-budget", 250, 5, None)
            .await
            .expect("charge usage");
    }

    // Raise the budget in place.
    let updated = admin
        .set_goal(GoalMutation {
            session_id: "sess-budget".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: true,
            token_budget: 4096,
            status: String::new(),
        })
        .await
        .expect("set budget")
        .into_inner();
    assert_eq!(updated.token_budget, 4096, "budget must be updated");
    assert!(updated.token_budget_present);
    assert_eq!(
        updated.goal_id, original_id,
        "SetBudget must NOT regenerate goal_id (in-place, not a replace)"
    );
    assert_eq!(updated.objective, "ship it", "objective must survive");
    assert_eq!(
        updated.tokens_used, 250,
        "accumulated accounting must survive a budget change"
    );
    assert_eq!(updated.status, "active");

    // Clearing the budget (token_budget_present=false) makes it unbounded.
    let cleared = admin
        .set_goal(GoalMutation {
            session_id: "sess-budget".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("clear budget")
        .into_inner();
    assert!(
        !cleared.token_budget_present,
        "cleared budget must report unbounded"
    );
    assert_eq!(cleared.tokens_used, 250, "clearing must not reset usage");
    assert_eq!(
        cleared.goal_id, original_id,
        "clearing the budget must stay in place (no goal_id regen)"
    );
    assert_eq!(
        cleared.objective, "ship it",
        "clearing the budget must preserve the objective"
    );

    // Negative: SetBudget with no goal set is a precondition failure.
    seed_session("sess-nobudget").await;
    let err = admin
        .set_goal(GoalMutation {
            session_id: "sess-nobudget".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: true,
            token_budget: 100,
            status: String::new(),
        })
        .await
        .expect_err("SetBudget without a goal must fail");
    assert_eq!(
        err.code(),
        tonic::Code::FailedPrecondition,
        "missing goal must be FailedPrecondition, got {:?}",
        err.code()
    );
}

/// A budget change re-evaluates the budget-limit invariant so it can resume a
/// BudgetLimited goal (the only way — SetStatus has no BudgetLimited->Active
/// edge) or re-limit an Active goal pushed over its new cap. Covers: raise cap
/// above usage → resume; lower cap below usage → re-limit; clear cap → resume.
#[tokio::test]
async fn set_goal_budget_reevaluates_limit_status() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-resume").await;
    admin
        .set_goal(GoalMutation {
            session_id: "sess-resume".into(),
            op: GoalOp::Create as i32,
            objective: "grind".into(),
            token_budget_present: true,
            token_budget: 100,
            status: String::new(),
        })
        .await
        .expect("create");

    // Exhaust the budget so the goal flips to BudgetLimited.
    {
        let db = Database::open().await.expect("open db");
        db.account_goal_usage("sess-resume", 150, 1, None)
            .await
            .expect("charge past budget");
    }
    let limited = admin
        .get_goal(GoalRef {
            session_id: "sess-resume".into(),
        })
        .await
        .expect("get")
        .into_inner();
    assert_eq!(
        limited.status, "budget_limited",
        "precondition: the goal is budget-limited after overspending"
    );

    // Raising the cap above usage must RESUME the goal (BudgetLimited->Active).
    let resumed = admin
        .set_goal(GoalMutation {
            session_id: "sess-resume".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: true,
            token_budget: 5000,
            status: String::new(),
        })
        .await
        .expect("raise budget")
        .into_inner();
    assert_eq!(
        resumed.status, "active",
        "raising the cap above usage must resume, not silently leave it stuck"
    );
    assert_eq!(resumed.token_budget, 5000);
    assert_eq!(resumed.tokens_used, 150, "usage preserved across resume");

    // Lowering the cap below current usage on an Active goal must re-limit it.
    let relimited = admin
        .set_goal(GoalMutation {
            session_id: "sess-resume".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: true,
            token_budget: 50,
            status: String::new(),
        })
        .await
        .expect("lower budget")
        .into_inner();
    assert_eq!(
        relimited.status, "budget_limited",
        "lowering the cap below usage must re-limit an Active goal"
    );

    // Clearing the cap (unbounded) must resume a budget-limited goal.
    let unbounded = admin
        .set_goal(GoalMutation {
            session_id: "sess-resume".into(),
            op: GoalOp::SetBudget as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("clear budget")
        .into_inner();
    assert_eq!(
        unbounded.status, "active",
        "clearing the cap (unbounded) must resume a budget-limited goal"
    );
    assert!(!unbounded.token_budget_present);
}

/// Negative: `set_goal{SetStatus}` rejects an illegal transition like
/// Complete -> Active.
/// Negative: BudgetLimited cannot be set via RPC at all (system-only).
#[tokio::test]
async fn set_goal_status_rejects_illegal_transitions() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-status").await;
    admin
        .set_goal(GoalMutation {
            session_id: "sess-status".into(),
            op: GoalOp::Create as i32,
            objective: "x".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("create");
    // Active -> Complete is allowed.
    admin
        .set_goal(GoalMutation {
            session_id: "sess-status".into(),
            op: GoalOp::SetStatus as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: "complete".into(),
        })
        .await
        .expect("active->complete");

    // Negative: Complete -> Active is forbidden.
    let err = admin
        .set_goal(GoalMutation {
            session_id: "sess-status".into(),
            op: GoalOp::SetStatus as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: "active".into(),
        })
        .await
        .expect_err("complete->active must fail");
    assert_eq!(
        err.code(),
        tonic::Code::InvalidArgument,
        "illegal transition must be InvalidArgument, got code={:?}",
        err.code()
    );
    assert!(
        err.message().contains("illegal transition"),
        "expected illegal-transition error, got: {}",
        err.message()
    );

    // Negative: budget_limited is system-only.
    let err = admin
        .set_goal(GoalMutation {
            session_id: "sess-status".into(),
            op: GoalOp::SetStatus as i32,
            objective: String::new(),
            token_budget_present: false,
            token_budget: 0,
            status: "budget_limited".into(),
        })
        .await
        .expect_err("budget_limited via RPC must be rejected");
    assert_eq!(
        err.code(),
        tonic::Code::InvalidArgument,
        "system-only status must be InvalidArgument, got code={:?}",
        err.code()
    );
    assert!(
        err.message().to_lowercase().contains("system-only"),
        "expected system-only rejection, got: {}",
        err.message()
    );
}

/// Positive: PauseGoalOnInterrupt flips an Active goal to Paused.
/// Negative: when no Active goal exists, it must be a no-op (present=false),
/// NOT an error — `/cancel` must succeed even with no goal.
#[tokio::test]
async fn pause_goal_on_interrupt_is_idempotent_noop_when_absent() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    // Negative: no sessions at all — empty session_id → absence, no error.
    let resp = admin
        .pause_goal_on_interrupt(GoalRef {
            session_id: String::new(),
        })
        .await
        .expect("pause-when-no-sessions must succeed")
        .into_inner();
    assert!(!resp.present, "no sessions → absence, got: {resp:?}");

    // Negative: session with no goal — also absence.
    seed_session("sess-pause").await;
    let resp = admin
        .pause_goal_on_interrupt(GoalRef {
            session_id: "sess-pause".into(),
        })
        .await
        .expect("pause without goal must succeed")
        .into_inner();
    assert!(
        !resp.present,
        "session with no goal must report absence, got: {resp:?}"
    );

    // Positive: Active goal → pause flips it to Paused.
    admin
        .set_goal(GoalMutation {
            session_id: "sess-pause".into(),
            op: GoalOp::Create as i32,
            objective: "do thing".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("create active");
    let resp = admin
        .pause_goal_on_interrupt(GoalRef {
            session_id: "sess-pause".into(),
        })
        .await
        .expect("pause active")
        .into_inner();
    assert!(resp.present);
    assert_eq!(
        resp.status, "paused",
        "Active goal must transition to Paused on interrupt, got: {resp:?}"
    );

    // Negative: a second pause on the now-Paused goal is a no-op
    // (`pause_active_goal` only acts on Active rows).
    let resp = admin
        .pause_goal_on_interrupt(GoalRef {
            session_id: "sess-pause".into(),
        })
        .await
        .expect("pause already-paused")
        .into_inner();
    assert!(
        !resp.present,
        "already-paused goal must NOT re-emit a pause result (got: {resp:?})"
    );
}

/// Positive: ClearGoal removes the row and a subsequent GetGoal reports
/// absence. Negative: clearing a session that has no goal is a silent no-op.
#[tokio::test]
async fn clear_goal_removes_row_and_is_noop_when_absent() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    let chan = channel(&h.socket).await;
    let mut admin = AdminClient::new(chan);

    seed_session("sess-clear").await;

    // Negative: clearing with no row must succeed silently.
    admin
        .clear_goal(GoalRef {
            session_id: "sess-clear".into(),
        })
        .await
        .expect("clear-without-row must succeed");

    // Positive: create then clear → GetGoal reports absence.
    admin
        .set_goal(GoalMutation {
            session_id: "sess-clear".into(),
            op: GoalOp::Create as i32,
            objective: "delete me".into(),
            token_budget_present: false,
            token_budget: 0,
            status: String::new(),
        })
        .await
        .expect("create");
    let before = admin
        .get_goal(GoalRef {
            session_id: "sess-clear".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(before.present, "row must exist before clear");

    admin
        .clear_goal(GoalRef {
            session_id: "sess-clear".into(),
        })
        .await
        .expect("clear existing");
    let after = admin
        .get_goal(GoalRef {
            session_id: "sess-clear".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(
        !after.present,
        "ClearGoal must remove the row, got: {after:?}"
    );
}

/// `--freeze` is read by the daemon, so this is the whole path from the text
/// the user typed to the stored digest: a relative path is looked up in the
/// session's folder, the list shows what was typed, and a spec that cannot be
/// frozen says why and stores no gate at all.
#[tokio::test]
async fn adding_a_gate_freezes_paths_in_the_session_folder() {
    let _g = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let h = start_harness().await;
    seed_session("s").await;
    let folder = tempfile::tempdir().expect("session folder");
    std::fs::write(folder.path().join("check.sh"), "exit 0").unwrap();
    let db = Database::open().await.expect("db");
    db.set_session_workspace("s", &folder.path().to_string_lossy(), None)
        .await
        .unwrap();

    let mut admin = AdminClient::new(channel(&h.socket).await);
    for (spec, report, stored) in [
        ("--freeze gone.sh sh gone.sh", "cannot freeze gone.sh", 0),
        ("--freeze check.sh", "gate command must not be empty", 0),
        (
            "--freeze check.sh sh check.sh",
            "gate 1 added: --freeze check.sh sh check.sh",
            1,
        ),
    ] {
        let list = admin
            .mutate_goal_gates(protocols::admin::GoalGateMutation {
                session_id: "s".into(),
                op: protocols::admin::goal_gate_mutation::Op::Add as i32,
                command: spec.into(),
                ..Default::default()
            })
            .await
            .expect("a bad spec is a report, not a failed call")
            .into_inner();
        assert!(list.report.contains(report), "{spec}: {}", list.report);
        assert_eq!(list.gates.len(), stored, "{spec}");
    }

    let gates = db.list_goal_gates("s").await.unwrap();
    assert_eq!(gates[0].command, "sh check.sh");
    assert_eq!(gates[0].frozen[0].path, folder.path().join("check.sh"));
}
