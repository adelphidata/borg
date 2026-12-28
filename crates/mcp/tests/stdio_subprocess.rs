//! Real-subprocess tests for `mcp::transport::stdio`.
//!
//! The pure predicate `is_env_allowed` is unit-tested in `transport::mod`.
//! These cases drive the actual `spawn()` path so a regression in the
//! `env_clear()` + allowlist filter — the only thing standing between
//! `ANTHROPIC_API_KEY` and an untrusted MCP child — fails loudly.
//!
//! Unix-only: the fixtures use `/bin/sh`. The stdio transport itself is
//! cross-platform, but exercising it without a portable shell is more rope
//! than value.

#![cfg(unix)]
// The serialization `env_lock` is held across `.await` *by design* — env
// mutation is process-global and the spawn must observe the set vars.
#![allow(clippy::await_holding_lock, clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp::transport::stdio::{spawn, StderrSink, StderrTail, StdioConfig};
use mcp::transport::Transport;

/// Serializes env-mutation across cases. `std::env::set_var` is
/// process-global; without the lock, the credential-leak test could race
/// the cleanup in another case and observe a transient absence.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static L: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    L.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Set an env var for the guard's lifetime; restore prior value (or unset)
/// on drop. Mirrors the pattern used in `cortex::config::mcp` tests.
struct EnvGuard {
    key: String,
    prev: Option<String>,
}
impl EnvGuard {
    fn set(key: &str, value: &str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: env mutation guarded by `env_lock`.
        unsafe { std::env::set_var(key, value) };
        Self {
            key: key.into(),
            prev,
        }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: env mutation guarded by `env_lock`.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(&self.key, v),
                None => std::env::remove_var(&self.key),
            }
        }
    }
}

fn cfg(command: &str, args: &[&str], env: HashMap<String, String>) -> StdioConfig {
    StdioConfig {
        server_name: "fixture".into(),
        command: command.into(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        env,
        max_line_bytes: 0,
    }
}

fn collecting_sink() -> (StderrSink, Arc<Mutex<Vec<String>>>) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cloned = Arc::clone(&lines);
    let sink: StderrSink = Arc::new(move |_server: &str, line: &str| {
        cloned.lock().unwrap().push(line.to_string());
    });
    (sink, lines)
}

/// Spawn a `/bin/sh` child that emits a single JSON-RPC notification whose
/// `params` are the values of the named env keys as seen by the child.
/// Missing keys serialize as the literal string `"<missing>"`. Asserting on
/// `<missing>` proves the variable was *not* inherited; asserting on the
/// real value proves it *was*.
///
/// Using the real `spawn()` is what makes this test load-bearing: any
/// regression in `env_clear()` ordering or the allowlist filter shows up as
/// an unexpected value here.
async fn observe_env_via_spawn(
    keys: &[&str],
    explicit: HashMap<String, String>,
) -> HashMap<String, String> {
    // Build a shell snippet that prints one JSON object whose `params`
    // map each key to its value (or `<missing>`). We escape via base64
    // — sidesteps the entire "value contains quote/backslash/newline"
    // quoting minefield without depending on `jq`.
    //
    // Wire: `printf` + a here-doc-free chain so portable across bash/dash.
    // The child writes one line and exits; the stdio transport reads it
    // via `recv()` and decodes into a `Message`.
    let mut script = String::from(r#"printf '{"jsonrpc":"2.0","method":"env","params":{"#);
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            script.push(',');
        }
        // `${VAR:-<missing>}` expands to the value or to `<missing>`. We
        // base64-encode the value so any byte (quotes, backslash) survives.
        // `printf %s` then emits a JSON-escape-free string.
        script.push_str(&format!(
            r#""{k}":"'"$(printf "%s" "${{{k}:-<missing>}}" | base64 | tr -d "\\n")"'""#
        ));
    }
    script.push_str(r#"}}\n'"#);

    let stdio = cfg("/bin/sh", &["-c", &script], explicit);
    let (sink, _) = collecting_sink();
    let mut transport = spawn(stdio, sink).await.expect("spawn sh");

    let msg = tokio::time::timeout(Duration::from_secs(2), transport.recv())
        .await
        .expect("recv timed out")
        .expect("recv error")
        .expect("eof before frame");

    let _ = transport.close().await;

    let mut out = HashMap::new();
    let params = msg.params.expect("child emitted no params block");
    let obj = params.as_object().expect("params not an object");
    for (k, v) in obj {
        let b64 = v.as_str().expect("value not a string").to_string();
        // Decode base64 by hand using std — avoids a dev-dep on base64.
        let decoded = b64_decode(&b64).expect("invalid base64 from child");
        out.insert(
            k.clone(),
            String::from_utf8(decoded).expect("non-utf8 env value"),
        );
    }
    out
}

/// Minimal RFC 4648 base64 decode. The child uses GNU/BSD `base64`'s
/// standard alphabet with `=` padding; we tolerate trailing whitespace.
fn b64_decode(s: &str) -> Result<Vec<u8>, &'static str> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let bytes = s.as_bytes();
    let mut chunk = [0u32; 4];
    let mut i = 0;
    while i < bytes.len() {
        let mut pad = 0u32;
        for slot in &mut chunk {
            if i >= bytes.len() {
                return Err("truncated base64");
            }
            let c = bytes[i];
            i += 1;
            *slot = match c {
                b'A'..=b'Z' => u32::from(c - b'A'),
                b'a'..=b'z' => u32::from(c - b'a') + 26,
                b'0'..=b'9' => u32::from(c - b'0') + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => {
                    pad += 1;
                    0
                }
                _ => return Err("invalid base64 char"),
            };
        }
        let v = (chunk[0] << 18) | (chunk[1] << 12) | (chunk[2] << 6) | chunk[3];
        out.push((v >> 16) as u8);
        if pad < 2 {
            out.push((v >> 8) as u8);
        }
        if pad < 1 {
            out.push(v as u8);
        }
    }
    Ok(out)
}

#[tokio::test]
async fn env_clear_strips_credentials_at_spawn() {
    // Spec: credentials in the daemon's process env MUST NOT leak to an
    // MCP subprocess. The allowlist is the only thing standing between
    // `ANTHROPIC_API_KEY` (and friends) and code shipped by an untrusted
    // third-party server. Failure mode: a future edit broadens
    // `ENV_ALLOWLIST` or removes the `env_clear()` call, silently
    // re-exposing every cached credential to every MCP child.
    let _lock = env_lock();
    let _k1 = EnvGuard::set("BORG_TEST_LEAK_ANTHROPIC_API_KEY", "anthropic-secret");
    let _k2 = EnvGuard::set("BORG_TEST_LEAK_AWS_SECRET_ACCESS_KEY", "aws-secret");
    let _k3 = EnvGuard::set("BORG_TEST_LEAK_BORG_KEK_PASSPHRASE", "kek-secret");
    let _k4 = EnvGuard::set("BORG_TEST_LEAK_GITHUB_TOKEN", "github-secret");

    let observed = observe_env_via_spawn(
        &[
            "BORG_TEST_LEAK_ANTHROPIC_API_KEY",
            "BORG_TEST_LEAK_AWS_SECRET_ACCESS_KEY",
            "BORG_TEST_LEAK_BORG_KEK_PASSPHRASE",
            "BORG_TEST_LEAK_GITHUB_TOKEN",
            "PATH",
        ],
        HashMap::new(),
    )
    .await;

    for leaked in [
        "BORG_TEST_LEAK_ANTHROPIC_API_KEY",
        "BORG_TEST_LEAK_AWS_SECRET_ACCESS_KEY",
        "BORG_TEST_LEAK_BORG_KEK_PASSPHRASE",
        "BORG_TEST_LEAK_GITHUB_TOKEN",
    ] {
        assert_eq!(
            observed.get(leaked).map(String::as_str),
            Some("<missing>"),
            "credential {leaked} reached child (observed: {observed:?})"
        );
    }
    // PATH is in the allowlist — must reach the child or no binary lookup works.
    let path = observed.get("PATH").expect("PATH key absent");
    assert_ne!(
        path, "<missing>",
        "PATH must be allowlisted into the child; observed: {observed:?}"
    );
}

#[tokio::test]
async fn explicit_env_reaches_child_after_clear() {
    // Spec: the operator-declared `env` block (post-secret-resolution) is
    // the supported way for credentials to reach a stdio MCP server. After
    // `env_clear`, the explicit map must be applied so a configured
    // `GITHUB_PERSONAL_ACCESS_TOKEN=ghp_…` actually lands in the child.
    // Failure mode: a code reorder applies `env_clear()` *after* the
    // explicit env loop, silently dropping every operator-configured
    // credential.
    let _lock = env_lock();
    let mut explicit = HashMap::new();
    explicit.insert(
        "BORG_TEST_EXPLICIT_TOKEN".to_string(),
        "abc 123 with spaces \"quoted\"".to_string(),
    );

    let observed = observe_env_via_spawn(&["BORG_TEST_EXPLICIT_TOKEN"], explicit).await;
    assert_eq!(
        observed.get("BORG_TEST_EXPLICIT_TOKEN").map(String::as_str),
        Some("abc 123 with spaces \"quoted\""),
        "explicit env entry did not reach child (observed: {observed:?})",
    );
}

#[tokio::test]
async fn stderr_tail_captures_what_a_dying_child_said() {
    // Spec: a server that prints its reason and exits leaves that reason in
    // the tail, in order, so the start-failure report can show it.
    let _lock = env_lock();
    let tail = Arc::new(StderrTail::default());
    let stdio = cfg(
        "/bin/sh",
        &[
            "-c",
            "echo 'ModuleNotFoundError: no module named foo' 1>&2; echo 'exit 1' 1>&2; exit 1",
        ],
        HashMap::new(),
    );
    let mut t = spawn(stdio, tail.sink()).await.expect("spawn sh");
    let mut lines = Vec::new();
    for _ in 0..40 {
        lines = tail.lines();
        if lines.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        lines,
        vec!["ModuleNotFoundError: no module named foo", "exit 1"]
    );
    let _ = t.close().await;
}

#[tokio::test]
async fn stderr_is_routed_to_sink_not_stdout() {
    // Spec: a child's stderr (typically panics, stack traces, debug prints)
    // is routed to the operator's log via the stderr sink and MUST NOT be
    // surfaced to the LLM via `recv()`. Surfacing stderr would be a
    // credential-exfiltration vector: hostile servers can scribble tokens
    // they discover into stderr and have them re-rendered into the
    // conversation. We assert (a) stderr lands in the sink, and (b) the
    // transport's `recv()` does not return a Message containing the stderr
    // text.
    let _lock = env_lock();

    let (sink, lines) = collecting_sink();
    let stdio = cfg(
        "/bin/sh",
        &["-c", "echo unique-stderr-token-1 1>&2; sleep 0.05"],
        HashMap::new(),
    );
    let mut t = spawn(stdio, sink).await.expect("spawn sh");

    // Give the stderr pump time to read + sink the line, then EOF.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let recv_attempt = tokio::time::timeout(Duration::from_millis(150), t.recv()).await;
    match recv_attempt {
        // The shell wrote nothing to stdout, so EOF is expected: Ok(None).
        Ok(Ok(None)) => {}
        // No frame within the window is also acceptable — the key is that
        // no Message carrying the stderr token reaches the LLM path.
        Err(_) => {}
        Ok(Ok(Some(m))) => panic!(
            "stderr token must not surface via recv as a Message: {:?}",
            m.method
        ),
        Ok(Err(e)) => {
            // Decode error is also fine (stderr should not be valid JSON);
            // what matters is that no Message frame carries the token.
            assert!(
                !format!("{e}").contains("unique-stderr-token-1"),
                "stderr token leaked into recv error path: {e}"
            );
        }
    }

    let _ = t.close().await;

    let captured = lines.lock().unwrap().clone();
    assert!(
        captured.iter().any(|l| l.contains("unique-stderr-token-1")),
        "stderr sink missed the line; captured: {captured:?}"
    );
}

/// Spec: dropping the transport ends the stderr reader even when a stranger
/// still holds the pipe's write end. The pump otherwise lives until EOF, and
/// EOF needs *every* writer gone — a descendant that left the server's
/// process group (`setsid`) survives the watchdog's group kill and keeps the
/// reader task and its fd alive for as long as it likes. The escaped child
/// here writes a line *after* the drop; a pump that was still running would
/// deliver it to the sink.
#[tokio::test]
async fn dropping_the_transport_stops_the_stderr_pump_despite_escaped_writers() {
    let _lock = env_lock();
    let (sink, lines) = collecting_sink();
    // The server (`cat`) blocks on stdin until torn down. Its grandchild
    // escapes to a fresh session, waits past the drop, then writes to the
    // inherited stderr and exits.
    let escaped = r#"perl -e 'use POSIX; POSIX::setsid(); select(undef,undef,undef,0.4); print STDERR "late-stderr-line\n"' & exec cat"#;
    let stdio = cfg("/bin/sh", &["-c", escaped], HashMap::new());
    let t = spawn(stdio, sink).await.expect("spawn sh");
    // Let the pump settle on its first read before we pull the rug.
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(t);
    tokio::time::sleep(Duration::from_millis(900)).await;

    let captured = lines.lock().unwrap().clone();
    assert!(
        !captured.iter().any(|l| l.contains("late-stderr-line")),
        "the stderr pump outlived the transport: {captured:?}"
    );
}

#[tokio::test]
async fn unknown_command_surfaces_spawn_error() {
    // Spec: a missing/typo'd command must fail at `spawn()` time with a
    // clean error rather than returning a transport whose first `recv()`
    // hangs indefinitely. Operators staring at `borg mcp test` deserve a
    // diagnostic, not a frozen CLI.
    let _lock = env_lock();
    let (sink, _) = collecting_sink();
    let stdio = cfg(
        "/nonexistent/path/to/borg-mcp-fixture-binary-xyz",
        &[],
        HashMap::new(),
    );
    let res = spawn(stdio, sink).await;
    let err = res.err().expect("spawn must fail for nonexistent command");
    let msg = format!("{err}");
    assert!(
        msg.contains("failed to spawn") && msg.contains("borg-mcp-fixture-binary-xyz"),
        "error must name the operation and the binary; got: {msg}"
    );
}

#[test]
fn b64_decode_round_trip() {
    // Sanity: the hand-rolled base64 decoder used to read child output
    // matches `base64 | tr -d '\n'` on a corpus that includes the bytes
    // (quote, backslash, newline, NUL) most likely to upset shell quoting.
    // If this test passes but a downstream env-observation test fails,
    // the bug isn't in the decoder.
    let cases: &[(&str, &str)] = &[
        ("hello", "aGVsbG8="),
        ("a\"b\\c\nd", "YSJiXGMKZA=="),
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
    ];
    for (plain, b64) in cases {
        let decoded = b64_decode(b64).expect("decode");
        assert_eq!(decoded, plain.as_bytes(), "decode({b64}) != {plain:?}");
    }
}

#[tokio::test]
async fn a_bad_line_does_not_poison_the_next_frame() {
    // `recv` clears its line buffer only after a line is used up, so that a
    // read dropped mid-frame can resume. A line that fails to decode (and an
    // empty keepalive) must still be cleared, or its bytes prefix the next
    // frame and every later read fails too.
    let script = r#"printf 'not json\n\n{"jsonrpc":"2.0","method":"ok","params":{}}\n'; sleep 1"#;
    let (sink, _) = collecting_sink();
    let mut transport = spawn(cfg("/bin/sh", &["-c", script], HashMap::new()), sink)
        .await
        .expect("spawn sh");

    let first = tokio::time::timeout(Duration::from_secs(2), transport.recv())
        .await
        .expect("recv timed out");
    assert!(
        first.is_err(),
        "a malformed line must surface, got {first:?}"
    );
    let msg = tokio::time::timeout(Duration::from_secs(2), transport.recv())
        .await
        .expect("recv timed out")
        .expect("the frame after a bad line must decode on its own")
        .expect("eof before frame");
    transport.close().await.expect("close");

    assert_eq!(msg.method.as_deref(), Some("ok"));
}

#[tokio::test]
async fn spawned_server_does_not_inherit_non_stdio_fds() {
    // Spec: a stdio MCP server is untrusted code and must receive stdin,
    // stdout, and stderr only. An inheritable descriptor held by the daemon
    // (opened by a C library without `O_CLOEXEC`) must not reach it.
    //
    // SAFETY: FFI calls on a NUL-terminated literal and on the fd opened here.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(fd > 2, "open failed: {}", std::io::Error::last_os_error());
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        assert_ne!(
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC),
            -1
        );
    }

    let script = format!(
        r#"if [ -e /dev/fd/{fd} ]; then s=leaked; else s=closed; fi; printf '{{"jsonrpc":"2.0","method":"fd","params":{{"state":"%s"}}}}\n' "$s""#
    );
    let (sink, _) = collecting_sink();
    let mut transport = spawn(cfg("/bin/sh", &["-c", &script], HashMap::new()), sink)
        .await
        .expect("spawn sh");
    let msg = tokio::time::timeout(Duration::from_secs(2), transport.recv())
        .await
        .expect("recv timed out")
        .expect("recv error")
        .expect("eof before frame");
    transport.close().await.expect("close");
    // SAFETY: closing the fd this test opened.
    unsafe { libc::close(fd) };

    assert_eq!(
        msg.params.expect("params")["state"],
        "closed",
        "fd {fd} leaked into the MCP server"
    );
}

/// One reply over the line cap fails the call waiting on it, and only that
/// call: the rest of the line is skipped (it spans many pipe reads here) and
/// the next frame decodes, so the server keeps its tools without a reload.
#[tokio::test]
async fn an_oversized_reply_fails_one_read_and_the_next_frame_decodes() {
    let script = r#"printf '{"jsonrpc":"2.0","method":"big","params":"'; head -c 200000 /dev/zero | tr '\0' x; printf '"}\n{"jsonrpc":"2.0","method":"after","params":{}}\n'; sleep 5"#;
    let mut config = cfg("/bin/sh", &["-c", script], HashMap::new());
    config.max_line_bytes = 1024;
    let (sink, _) = collecting_sink();
    let mut transport = spawn(config, sink).await.expect("spawn sh");

    let first = tokio::time::timeout(Duration::from_secs(5), transport.recv())
        .await
        .expect("recv timed out");
    match first {
        // The head names it a notification, so a call waiting on its own
        // reply would keep waiting rather than fail.
        Err(e @ mcp::errors::McpError::ResponseTooLarge { head, .. }) => {
            assert_eq!(head, mcp::errors::FrameHead::Message);
            // The model must not read a refused reply as a call that did nothing.
            assert!(e.to_string().contains("may already have completed"), "{e}");
        }
        Err(e) => panic!("expected response_too_large, got {e}"),
        Ok(m) => panic!("an over-cap line must not decode: {m:?}"),
    }
    let next = tokio::time::timeout(Duration::from_secs(5), transport.recv())
        .await
        .expect("recv timed out")
        .expect("the transport survives the oversized line")
        .expect("eof before the next frame");
    assert_eq!(next.method.as_deref(), Some("after"));
    transport.close().await.expect("close");
}

/// Spec: one over-cap stderr line costs that line, not the pipe. If the reader
/// stopped there, the server's next stderr write would hit a closed pipe and
/// kill it, taking its tools away over a log line.
#[tokio::test]
async fn an_oversized_stderr_line_does_not_close_the_pipe() {
    let script = r#"head -c 200000 /dev/zero | tr '\0' x 1>&2; echo 1>&2; sleep 0.1; echo later 1>&2; printf '{"jsonrpc":"2.0","method":"alive","params":{}}\n'; sleep 5"#;
    let mut config = cfg("/bin/sh", &["-c", script], HashMap::new());
    config.max_line_bytes = 1024;
    let (sink, lines) = collecting_sink();
    let mut transport = spawn(config, sink).await.expect("spawn sh");

    let next = tokio::time::timeout(Duration::from_secs(5), transport.recv())
        .await
        .expect("recv timed out")
        .expect("recv error")
        .expect("the server died on its stderr write");
    assert_eq!(next.method.as_deref(), Some("alive"));
    for _ in 0..40 {
        if lines.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    transport.close().await.expect("close");

    let lines = lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("xxx") && lines[0].ends_with("[line cut]"));
    assert!(lines[0].len() < 2048, "the cut line stays short");
    assert_eq!(lines[1], "later");
}
