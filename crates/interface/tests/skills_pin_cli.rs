#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! `borg skills pin|unpin` end to end: the real `borg` binary talks to an
//! in-process admin service over a socket in a temp home, and the pin is read
//! back from that home's database. No real `borgd` starts: the CLI is given
//! the socket, auto-start is off, and the daemon binary is a stub that exits.
//!
//! One test in this binary: the daemon side reads `BORG_HOME` from the
//! process environment.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use borgd::daemon::bind_uds;
use borgd::grpc::admin::AdminSvc;
use borgd::session::SessionRegistry;
use cortex::db::Database;
use protocols::admin::admin_server::AdminServer;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio_stream::wrappers::UnixListenerStream;

struct Home {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    stub: PathBuf,
    _shutdown: oneshot::Sender<()>,
}

async fn start_home() -> Home {
    let tmp = tempfile::tempdir().expect("tempdir");
    // SAFETY: the only test in this binary.
    unsafe {
        std::env::set_var("BORG_HOME", tmp.path());
    }
    let _ = Database::open().await.expect("seed DB open");
    let socket = tmp.path().join("borgd.sock");
    let listener = bind_uds(&socket).expect("bind_uds");
    let stream = UnixListenerStream::new(listener);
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
            "the admin socket never became connectable"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stub = tmp.path().join("stub-borgd");
    std::fs::write(&stub, "#!/bin/sh\nexit 1\n").expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    Home {
        tmp,
        socket,
        stub,
        _shutdown: tx,
    }
}

async fn borg(home: &Home, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_borg"));
    cmd.args(args)
        .env("BORG_HOME", home.tmp.path())
        .env("BORG_DAEMON_UDS", &home.socket)
        .env("BORG_DAEMON_BIN", &home.stub)
        .env("BORG_ACP_NO_AUTOSPAWN", "1")
        .env("BORG_KEK_PASSPHRASE", "skills-pin-test-passphrase")
        .stdin(Stdio::null());
    // The admin service runs on this runtime; the child must not block it.
    tokio::task::spawn_blocking(move || cmd.output().expect("run borg"))
        .await
        .expect("join")
}

async fn pinned(name: &str) -> Option<bool> {
    Database::open()
        .await
        .unwrap()
        .list_skill_audit()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.name == name)
        .map(|r| r.pinned)
}

fn write_skill(root: &Path, name: &str) {
    std::fs::create_dir_all(root.join(name)).unwrap();
    std::fs::write(
        root.join(name).join("SKILL.md"),
        format!("---\nname: {name}\ndescription: A test skill.\n---\n\nStep one.\n"),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pin_and_unpin_reach_the_daemon_and_say_what_happened() {
    let home = start_home().await;
    write_skill(&home.tmp.path().join("skills"), "trip-log");

    let out = borg(&home, &["skills", "pin", "trip-log"]).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "pin failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("trip-log: pinned."), "{stdout}");
    assert_eq!(pinned("trip-log").await, Some(true));

    let out = borg(&home, &["skills", "unpin", "trip-log"]).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "unpin failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("trip-log: unpinned."), "{stdout}");
    assert_eq!(pinned("trip-log").await, Some(false));

    // A built-in cannot be pinned: the command fails and says why.
    let out = borg(&home, &["skills", "pin", "weather"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "pinning a built-in succeeded");
    assert!(
        stderr.contains("not one of your own skills"),
        "stderr does not say why:\n{stderr}"
    );

    // A typo is an error, not a silent success.
    let out = borg(&home, &["skills", "pin", "trip-lgo"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "pinning an unknown skill succeeded");
    assert!(stderr.contains("no skill named"), "{stderr}");
    assert_eq!(pinned("trip-lgo").await, None);

    assert!(
        !home.tmp.path().join("borgd.pid").exists(),
        "a daemon pid file appeared under the temp home: a real borgd was started"
    );
}
