//! Signalling a child's process group, with a per-member fallback.
//!
//! Borg's whole process-tree cleanup story — hook timeouts, git timeouts,
//! persistent shell sessions, and the stdio MCP watchdog — rests on `killpg`.
//! On macOS `killpg` can return `EPERM` even for a group we lead, and the
//! failure is silent: the call returns, the caller's `wait` reaps only the
//! direct child, and every descendant survives. macOS is Borg's primary
//! platform, so that is a live leak rather than a theoretical one.
//!
//! This module is the one place that handles it. On `EPERM` it enumerates the
//! group's processes, re-checks each one's process group, and signals the
//! members individually.
//!
//! Lives in `sandbox` — the crate that owns process containment — so the
//! script runner, the stdio MCP watchdog, and `cortex`'s shell/git/hook paths
//! all share one implementation rather than each growing their own. `mcp`
//! re-exports it for its existing callers.

#[cfg(unix)]
mod imp {
    /// `pre_exec` hook that makes the child a session leader, detached from the
    /// parent's controlling terminal.
    ///
    /// This replaces a plain `process_group(0)`, which leaves the child in a
    /// *background* process group of our own terminal session. A background
    /// process that touches `/dev/tty` — a `stty` guard in the operator's
    /// `.bashrc`, a tool probing terminal width — takes `SIGTTIN`/`SIGTTOU` and
    /// **stops**. From our side the child simply never exits: the command hangs
    /// until its timeout fires and we kill it. `setsid` removes the controlling
    /// terminal entirely, so the same `/dev/tty` open fails fast with `ENXIO`
    /// and the command runs to completion.
    ///
    /// The PGID == PID invariant every `killpg` here relies on is preserved:
    /// `setsid` puts the caller in a new session *and* a new process group it
    /// leads.
    ///
    /// The `EPERM` fallback guards one narrow case. `setsid` refuses when the
    /// caller already leads a process group, which a freshly forked child
    /// normally cannot: it inherits the parent's PGID, and that names a
    /// *different* live process. It becomes possible only when the inherited
    /// PGID is stale (its leader exited) and this child's fresh PID is recycled
    /// onto exactly that number. Then PID == PGID already holds, `setpgid(0, 0)`
    /// succeeds as a no-op, and containment survives — we just keep the
    /// controlling terminal. Aborting the spawn over a PID collision would be
    /// the worse trade.
    ///
    /// # Safety
    ///
    /// Called between `fork` and `exec`, so it must only use async-signal-safe
    /// calls. `setsid` and `setpgid` are both on the POSIX list.
    pub fn detach_from_tty() -> std::io::Result<()> {
        // SAFETY: FFI call taking no pointers. In the forked child this either
        // creates a new session or fails; it cannot affect the parent.
        if unsafe { libc::setsid() } != -1 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(err);
        }
        // SAFETY: FFI call taking no pointers. `(0, 0)` names the calling
        // process and makes it its own group leader.
        if unsafe { libc::setpgid(0, 0) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// `pre_exec` hook that stops every descriptor above stderr from reaching
    /// the exec'd program.
    ///
    /// Rust opens its own descriptors with `O_CLOEXEC`, but a C library, a
    /// dependency, or a descriptor inherited from our own parent can still be
    /// inheritable. Without this hook an untrusted child (a stdio MCP server)
    /// would receive those descriptors — a database handle, a listening
    /// socket, a keychain pipe — and could read or write through them.
    ///
    /// The descriptors are marked close-on-exec rather than closed on the
    /// spot. The spawn machinery keeps its own `O_CLOEXEC` pipe open across
    /// this hook to report an `exec` failure back to the parent; closing it
    /// here would turn every "command not found" into a silent success. With
    /// the flag set, the kernel closes everything at the `exec` itself.
    ///
    /// # Safety
    ///
    /// Called between `fork` and `exec`, so it must only use async-signal-safe
    /// calls. `fcntl`, `getrlimit`, and the raw `close_range` syscall qualify;
    /// nothing here allocates or locks.
    pub fn close_nonstdio_fds() -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            /// `CLOSE_RANGE_CLOEXEC` from `<linux/close_range.h>`.
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
            // SAFETY: raw syscall taking only integers. On kernels without
            // `close_range` (< 5.9) or without the CLOEXEC flag (< 5.11) it
            // fails with ENOSYS/EINVAL and we fall back to the loop below.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    CLOSE_RANGE_CLOEXEC,
                )
            };
            if rc == 0 {
                return Ok(());
            }
        }
        for fd in 3..fd_upper_bound() {
            // SAFETY: FFI calls taking only integers. An fd that is not open
            // fails with EBADF, which is the common case and harmless.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                // SAFETY: as above; sets a flag on an fd we just saw open.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
        }
        Ok(())
    }

    /// One past the highest descriptor number the process can hold.
    ///
    /// The soft `RLIMIT_NOFILE` bounds new descriptors. An unlimited or huge
    /// limit is clamped so a spawn never spends seconds walking empty slots;
    /// the clamp sits well above any per-process table macOS or Linux allow
    /// by default.
    fn fd_upper_bound() -> libc::c_int {
        const CLAMP: libc::c_int = 1 << 20;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: FFI call writing into a local we own.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return CLAMP;
        }
        if limit.rlim_cur == libc::RLIM_INFINITY || limit.rlim_cur > CLAMP as libc::rlim_t {
            CLAMP
        } else {
            limit.rlim_cur as libc::c_int
        }
    }

    /// Send `sig` to every process in `pgid`, falling back to per-member
    /// signalling when the group call is refused.
    ///
    /// Best-effort by contract, like the `killpg` it replaces: `ESRCH` (the
    /// group is already gone) and any failure of the fallback are ignored. The
    /// caller's `wait` is still what reaps the direct child.
    ///
    /// A non-positive `pgid` is rejected outright. `killpg(0, …)` signals the
    /// *caller's own* group, and a negative value is not a group at all — either
    /// would turn a cleanup into self-termination.
    pub fn signal_group_or_members(pgid: i32, sig: i32) {
        if pgid <= 0 {
            tracing::warn!(pgid, "refusing to signal a non-positive process group");
            return;
        }

        // SAFETY: FFI call to `killpg`. `pgid` is positive (checked above) and
        // belongs to a child group the caller created via `spawn_in_own_group`,
        // so we never signal an unrelated group.
        let failed = unsafe { libc::killpg(pgid, sig) } == -1;
        if !failed {
            return;
        }

        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            // The group is already gone. Nothing to clean up.
            return;
        }
        if err.raw_os_error() != Some(libc::EPERM) {
            tracing::warn!(pgid, sig, error = %err, "killpg failed");
            return;
        }

        let members = group_members(pgid);
        tracing::debug!(
            pgid,
            sig,
            members = members.len(),
            "killpg returned EPERM; signalling group members individually"
        );
        for pid in members {
            // SAFETY: FFI call to `kill`. `pid` was just confirmed to report
            // `pgid` as its process group, so this cannot reach a process
            // outside the group we were asked to signal.
            if unsafe { libc::kill(pid, sig) } == -1 {
                let err = std::io::Error::last_os_error();
                // The member exiting between the enumeration and the signal is
                // the ordinary case, not a fault. Anything else is a member we
                // failed to reap, and this fallback exists precisely because a
                // silently-dropped signal result hid a process leak before.
                if err.raw_os_error() != Some(libc::ESRCH) {
                    tracing::debug!(pid, sig, error = %err, "could not signal group member");
                }
            }
        }
    }

    /// PIDs that currently report `pgid` as their process group.
    ///
    /// The `getpgid` re-check is the safety property, not an optimisation: PIDs
    /// are recycled, so a stale list could otherwise carry a signal to an
    /// unrelated process that happened to inherit the number.
    pub fn group_members(pgid: i32) -> Vec<i32> {
        all_pids()
            .into_iter()
            .filter(|&pid| {
                // Never signal ourselves even if we somehow share the group.
                // SAFETY: FFI call to `getpgid`; a failure returns -1, which
                // cannot equal a positive `pgid`.
                pid != std::process::id() as i32 && unsafe { libc::getpgid(pid) } == pgid
            })
            .collect()
    }

    /// Every PID visible to this process.
    #[cfg(target_os = "macos")]
    fn all_pids() -> Vec<i32> {
        // `proc_listallpids(NULL, 0)` reports how many slots are needed. Ask
        // for extra headroom because processes can appear between the two
        // calls; the second call's return value is what bounds the slice.
        const HEADROOM: i32 = 64;
        // SAFETY: FFI call. A null buffer with zero size is the documented way
        // to query the required capacity.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return Vec::new();
        }

        let capacity = count + HEADROOM;
        let mut pids = vec![0i32; capacity as usize];
        let bytes = capacity * std::mem::size_of::<i32>() as i32;
        // SAFETY: FFI call. `pids` has `capacity` i32 slots and `bytes` is the
        // matching byte length, so the kernel cannot write past the end.
        let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if written <= 0 {
            return Vec::new();
        }
        pids.truncate(written as usize);
        pids
    }

    /// Every PID visible to this process, read from `/proc`.
    #[cfg(not(target_os = "macos"))]
    fn all_pids() -> Vec<i32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::sync::{Arc, Mutex};

        /// Run `f` with a subscriber that captures everything at DEBUG and
        /// above, returning the rendered log text. The signalling contract is
        /// best-effort by design, so *what it logs* is the observable spec
        /// for its error paths.
        fn capture_logs(f: impl FnOnce()) -> String {
            #[derive(Clone)]
            struct Buf(Arc<Mutex<Vec<u8>>>);
            impl std::io::Write for Buf {
                fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                    self.0
                        .lock()
                        .expect("log buffer poisoned")
                        .extend_from_slice(data);
                    Ok(data.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
                type Writer = Buf;
                fn make_writer(&'a self) -> Buf {
                    self.clone()
                }
            }
            let buf = Buf(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(buf.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, f);
            let bytes = buf.0.lock().expect("log buffer poisoned");
            String::from_utf8_lossy(&bytes).into_owned()
        }

        /// A child leading its own process group, for signalling tests.
        fn spawn_group_leader() -> std::process::Child {
            Command::new("sleep")
                .arg("30")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("spawn sleep")
        }

        /// Spec: `detach_from_tty` must still establish the PGID == PID
        /// invariant when `setsid` is refused, rather than failing the spawn.
        ///
        /// The refusal happens when the caller already leads a process group.
        /// That is reached here deliberately — `setpgid(0, 0)` in the forked
        /// child before the call — because in production it needs a PID
        /// recycled onto a stale inherited PGID. Without the fallback the
        /// child exits non-zero and, at a real call site, `pre_exec` would
        /// abort the spawn outright.
        #[test]
        fn detach_falls_back_to_setpgid_when_setsid_is_refused() {
            // SAFETY: FFI call. The child below touches only async-signal-safe
            // calls (`setpgid`, `setsid`, `_exit`) before exiting, so forking
            // from a threaded test process is sound.
            let pid = unsafe { libc::fork() };
            assert_ne!(pid, -1, "fork failed: {}", std::io::Error::last_os_error());

            // The child checks the invariant itself and reports through its exit
            // code. A parent-side `getpgid` would race the child's `setpgid`,
            // and after `waitpid` there is no live process left to query.
            const SETUP_FAILED: i32 = 2;
            const DETACH_ERRORED: i32 = 3;
            const NOT_GROUP_LEADER: i32 = 4;

            if pid == 0 {
                // SAFETY: FFI calls taking no pointers, in a forked child that
                // never returns to the test harness.
                unsafe {
                    // Become a group leader so `setsid` is guaranteed to fail
                    // with EPERM, which is the branch under test.
                    if libc::setpgid(0, 0) == -1 {
                        libc::_exit(SETUP_FAILED);
                    }
                    if super::detach_from_tty().is_err() {
                        libc::_exit(DETACH_ERRORED);
                    }
                    if libc::getpgid(0) != libc::getpid() {
                        libc::_exit(NOT_GROUP_LEADER);
                    }
                    libc::_exit(0);
                }
            }

            let mut status = 0;
            // SAFETY: FFI call writing the exit status into a local we own.
            unsafe { libc::waitpid(pid, &mut status, 0) };
            assert!(libc::WIFEXITED(status), "child did not exit normally");

            match libc::WEXITSTATUS(status) {
                0 => {}
                SETUP_FAILED => panic!("test setup: the child could not become a group leader"),
                DETACH_ERRORED => {
                    panic!("detach_from_tty returned Err instead of falling back to setpgid")
                }
                NOT_GROUP_LEADER => {
                    panic!("the fallback left the child outside its own group, breaking killpg")
                }
                other => panic!("unexpected child exit code {other}"),
            }
        }

        /// Spec: a `killpg` failure that is neither ESRCH (group already
        /// gone) nor EPERM (fall back per-member) must be *warned about and
        /// stopped at* — not silently swallowed (the leak this module exists
        /// to close) and not misrouted into the EPERM member walk.
        ///
        /// An out-of-range signal number gives a deterministic EINVAL.
        #[test]
        fn an_unexpected_killpg_failure_is_warned_not_swallowed() {
            let mut child = spawn_group_leader();
            let pgid = child.id() as i32;
            // Not a valid signal on any unix; killpg fails with EINVAL.
            const BAD_SIGNAL: i32 = 999;

            let logs = capture_logs(|| signal_group_or_members(pgid, BAD_SIGNAL));
            assert!(
                logs.contains("killpg failed"),
                "an EINVAL from killpg must be surfaced as a warning: {logs:?}"
            );
            assert!(
                !logs.contains("signalling group members individually"),
                "EINVAL must not be treated as the EPERM fallback case: {logs:?}"
            );

            signal_group_or_members(pgid, libc::SIGKILL);
            child.wait().expect("wait");
        }

        /// Spec: a successful group kill needs no fallback and no complaint —
        /// the happy path is silent, and the child is actually dead.
        #[test]
        fn a_successful_group_kill_is_silent() {
            let mut child = spawn_group_leader();
            let pgid = child.id() as i32;

            let logs = capture_logs(|| signal_group_or_members(pgid, libc::SIGKILL));
            assert!(
                !logs.contains("killpg failed") && !logs.contains("EPERM"),
                "a successful killpg must not log a failure: {logs:?}"
            );

            let status = child.wait().expect("wait");
            assert!(!status.success(), "the child must have been killed");
        }

        /// Spec: the member-walk fallback is only as good as its process
        /// enumeration. The table must span old (launchd, pid 1), current
        /// (this test runner) and brand-new (a just-spawned child) processes;
        /// a truncated or padded list would let group members escape the
        /// EPERM fallback or signal garbage PIDs.
        #[cfg(target_os = "macos")]
        #[test]
        fn all_pids_spans_the_whole_process_table() {
            let mut child = spawn_group_leader();
            let child_pid = child.id() as i32;

            let pids = all_pids();
            for (pid, what) in [
                (1, "launchd"),
                (std::process::id() as i32, "the test runner"),
                (child_pid, "a freshly spawned child"),
            ] {
                assert!(
                    pids.contains(&pid),
                    "{what} (pid {pid}) missing from the {} listed pids",
                    pids.len()
                );
            }

            signal_group_or_members(child_pid, libc::SIGKILL);
            child.wait().expect("wait");
        }

        /// Spec: signalling group 0 would hit the *caller's* own process group
        /// and kill borg itself. A cleanup helper must refuse it outright.
        #[test]
        fn a_non_positive_group_is_never_signalled() {
            // Reaching `killpg` here would terminate the test runner, so
            // surviving the call is the assertion.
            signal_group_or_members(0, libc::SIGKILL);
            signal_group_or_members(-1, libc::SIGKILL);
        }

        /// Open `/dev/null` as an fd a child would inherit (no `FD_CLOEXEC`).
        fn open_inheritable_fd() -> libc::c_int {
            // SAFETY: FFI call with a NUL-terminated literal path.
            let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
            assert!(fd > 2, "open failed: {}", std::io::Error::last_os_error());
            // SAFETY: FFI calls on the fd we just opened.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                assert_ne!(
                    libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC),
                    -1
                );
            }
            fd
        }

        /// Whether a `sh` child can see descriptor `fd`, with or without the hook.
        fn child_sees_fd(fd: libc::c_int, with_hook: bool) -> bool {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(format!("[ -e /dev/fd/{fd} ]"));
            if with_hook {
                // SAFETY: `close_nonstdio_fds` is async-signal-safe.
                unsafe {
                    cmd.pre_exec(close_nonstdio_fds);
                }
            }
            cmd.status().expect("spawn sh").success()
        }

        /// Spec: a child spawned through the hook receives stdio only. The
        /// control run without the hook proves the fd really was inheritable,
        /// so the assertion cannot pass for the wrong reason.
        #[test]
        fn close_nonstdio_fds_keeps_an_inheritable_fd_out_of_the_child() {
            let fd = open_inheritable_fd();
            let leaked_without_hook = child_sees_fd(fd, false);
            let leaked_with_hook = child_sees_fd(fd, true);
            // SAFETY: closing the fd this test opened.
            unsafe { libc::close(fd) };

            assert!(leaked_without_hook, "control: the fd must be inheritable");
            assert!(
                !leaked_with_hook,
                "the hook must keep fd {fd} out of the child"
            );
        }

        /// Spec: the hook must not break exec-failure reporting. The spawn
        /// machinery reports a failed exec over its own pipe; a hook that
        /// closed that pipe would turn "command not found" into a success.
        #[test]
        fn close_nonstdio_fds_keeps_exec_failures_visible() {
            let mut cmd = Command::new("/nonexistent/borg-no-such-binary");
            // SAFETY: `close_nonstdio_fds` is async-signal-safe.
            unsafe {
                cmd.pre_exec(close_nonstdio_fds);
            }
            let err = cmd.spawn().expect_err("exec of a missing binary must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }

        /// Spec: the fallback must reach a real group member. Enumerating and
        /// re-checking `getpgid` is what makes the EPERM path work, so exercise
        /// that machinery directly against a live child.
        #[test]
        fn group_members_finds_a_live_child_and_excludes_us() {
            let mut child = Command::new("sleep")
                .arg("30")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("spawn sleep");
            let pgid = child.id() as i32;

            // The child leads its own group, so it must show up as a member.
            let members = group_members(pgid);
            assert!(
                members.contains(&pgid),
                "the group leader must be found: {members:?}"
            );
            assert!(
                !members.contains(&(std::process::id() as i32)),
                "the signalling process must never be in its own kill list"
            );

            signal_group_or_members(pgid, libc::SIGKILL);
            let status = child.wait().expect("wait");
            assert!(!status.success(), "the child must have been killed");

            // Once the group is gone the member list is empty, so a repeat
            // call is a no-op rather than a signal to a recycled PID.
            assert!(group_members(pgid).is_empty());
        }
    }
}

#[cfg(unix)]
pub use imp::close_nonstdio_fds;
#[cfg(unix)]
pub use imp::detach_from_tty;
#[cfg(unix)]
pub use imp::group_members;
#[cfg(unix)]
pub use imp::signal_group_or_members;

/// No-op on platforms without process groups. Windows containment is a job
/// object, handled at the spawn site rather than by signalling.
#[cfg(not(unix))]
pub fn signal_group_or_members(_pgid: i32, _sig: i32) {}
