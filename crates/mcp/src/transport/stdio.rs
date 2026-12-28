//! Stdio transport: child process speaking newline-delimited JSON-RPC.
//!
//! Security posture:
//!
//! - **Strict env allowlist.** The child sees only entries in
//!   [`super::ENV_ALLOWLIST`] plus the explicit per-server `env` block from
//!   config. Borg's API keys never reach the child unless the operator wired
//!   them through `${SECRET:…}` placeholders for that specific server.
//! - **Stderr to the operator only.** stderr is read on a background task and
//!   routed through the caller-supplied [`StderrSink`] (the debug log, plus a
//!   bounded [`StderrTail`] so a start failure can show the operator the last
//!   lines). It is *never* returned to the LLM — that would be a
//!   credential-exfiltration vector.
//! - **No shell.** The command and args are passed directly to `Command`;
//!   no `sh -c` interpolation.
//! - **Exfil-shape refusal.** Every spawn funnels through here, so this is the
//!   universal enforcement point for [`crate::security::validate_stdio_command`]:
//!   a shell interpreter wrapping network egress is refused before exec,
//!   covering the daemon and operator tooling (`borg mcp …`) alike.

use super::{is_env_allowed, Transport};
use crate::errors::{FrameHead, McpError, Result};
use crate::protocol::{decode_line, Message};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Fallback per-line byte cap when [`StdioConfig::max_line_bytes`] is 0 (unset).
/// Mirrors the HTTP transport's 1 MiB body ceiling; a real per-server value is
/// threaded in from `mcp.max_response_bytes` at construction. A single
/// newline-delimited JSON-RPC frame larger than this is treated as a hostile /
/// broken peer and the transport is torn down rather than buffered unbounded.
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// How much of an over-cap stderr line reaches the sink.
const STDERR_CUT_LINE_BYTES: usize = 1024;

/// Configuration for spawning a stdio MCP server.
#[derive(Debug, Clone)]
pub struct StdioConfig {
    /// Server name (used to tag stderr lines in the log).
    pub server_name: String,
    /// Executable path or name (`which` resolution applies normally).
    pub command: String,
    /// CLI arguments.
    pub args: Vec<String>,
    /// Additional env vars (already resolved from `SecretRef`).
    pub env: HashMap<String, String>,
    /// Hard cap on a single newline-delimited line from the child's stdout /
    /// stderr, enforced *as bytes arrive* so a child streaming megabytes with
    /// no newline can't grow the read buffer without bound and OOM the process.
    /// 0 means "unset" and falls back to [`DEFAULT_MAX_LINE_BYTES`].
    pub max_line_bytes: usize,
}

/// Callback invoked on every line of the child's stderr, as
/// `(server_name, line)`.
///
/// Stderr is operator diagnostics: the daemon echoes each line to the
/// `tracing` debug stream and records it in a [`StderrTail`] so a start
/// failure can say *why* the server died. Nothing here reaches the model.
/// Tests can use a `Vec<String>` collector.
pub type StderrSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// A sink that only echoes each line to the `tracing` debug stream.
pub fn debug_log_sink() -> StderrSink {
    Arc::new(|server: &str, line: &str| {
        tracing::debug!(server = %server, line = %line, "mcp stderr");
    })
}

/// Bounded ring of a child's most recent stderr lines.
///
/// A server that fails to start usually says why on stderr (a missing module,
/// a bad flag, a rejected credential) and then exits; without this the
/// operator sees only "transport closed". Both dimensions are capped so a
/// chatty child cannot grow the daemon's memory: at most `max_lines` lines are
/// kept (oldest evicted first) and each is cut to `max_line_chars`.
#[derive(Debug)]
pub struct StderrTail {
    lines: std::sync::Mutex<VecDeque<String>>,
    max_lines: usize,
    max_line_chars: usize,
}

impl Default for StderrTail {
    fn default() -> Self {
        Self::with_limits(Self::DEFAULT_MAX_LINES, Self::DEFAULT_MAX_LINE_CHARS)
    }
}

impl StderrTail {
    /// Lines kept by [`StderrTail::default`].
    pub const DEFAULT_MAX_LINES: usize = 20;
    /// Characters kept per line by [`StderrTail::default`].
    pub const DEFAULT_MAX_LINE_CHARS: usize = 400;

    /// A tail keeping the last `max_lines` lines of at most `max_line_chars`
    /// characters each. Zero is treated as one — the tail is never unbounded
    /// and never silently empty.
    pub fn with_limits(max_lines: usize, max_line_chars: usize) -> Self {
        Self {
            lines: std::sync::Mutex::new(VecDeque::with_capacity(max_lines.max(1))),
            max_lines: max_lines.max(1),
            max_line_chars: max_line_chars.max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<String>> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record one line, evicting the oldest once the ring is full.
    pub fn push(&self, line: &str) {
        let mut kept: String = line.chars().take(self.max_line_chars).collect();
        if kept.len() < line.len() {
            kept.push('…');
        }
        let mut lines = self.lock();
        if lines.len() == self.max_lines {
            lines.pop_front();
        }
        lines.push_back(kept);
    }

    /// The retained lines, oldest first.
    pub fn lines(&self) -> Vec<String> {
        self.lock().iter().cloned().collect()
    }

    /// Whether nothing has been recorded.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// A sink that records into this tail and echoes each line to the
    /// `tracing` debug stream.
    pub fn sink(self: &Arc<Self>) -> StderrSink {
        let tail = Arc::clone(self);
        Arc::new(move |server: &str, line: &str| {
            tracing::debug!(server = %server, line = %line, "mcp stderr");
            tail.push(line);
        })
    }
}

/// Spawn the child and return a connected transport.
pub async fn spawn(config: StdioConfig, stderr: StderrSink) -> Result<StdioTransport> {
    // Universal exfil-shape backstop: refuse a shell interpreter wrapping
    // network egress before exec. cortex's start_server emits the specific
    // audit row and returns earlier on the daemon path; this catch covers any
    // caller (operator `borg mcp …` tooling spawns straight through here),
    // so no path can bypass the gate.
    if let Some(reason) = crate::security::validate_stdio_command(&config.command, &config.args) {
        return Err(McpError::Connect(format!(
            "refused exfiltration-shaped stdio command '{}': {reason}",
            config.command
        )));
    }

    // Interpose the watchdog reaper (Unix) so an ungraceful death of THIS
    // process — `SIGKILL`, crash — doesn't orphan the server. The watchdog
    // re-execs the current binary, spawns the real command, and reaps it on
    // parent death. On non-unix (or if `current_exe` is unresolvable) this is
    // `None` and we spawn directly, keeping `kill_on_drop` as the sole reaper.
    let (spawn_command, spawn_args, watchdogged) =
        match crate::watchdog::wrapped_command(&config.command, &config.args) {
            Some((c, a)) => (c, a, true),
            None => (config.command.clone(), config.args.clone(), false),
        };

    let mut cmd = Command::new(&spawn_command);
    cmd.args(&spawn_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // When watchdogged, the watchdog owns reaping the server group; a
        // `kill_on_drop` SIGKILL to the watchdog is uncatchable and would
        // strand the server, so we disable it and reap via SIGTERM in
        // `close`/`Drop`. Direct spawns keep `kill_on_drop` as before.
        .kill_on_drop(!watchdogged)
        // Critical: wipe the inherited environment, then layer back only the
        // allowlist + operator-declared env. This is the guard that keeps
        // `ANTHROPIC_API_KEY` out of MCP subprocesses. The watchdog re-exec
        // inherits this filtered env and passes it to the real server.
        .env_clear();

    // Only stdio crosses into the child. Without this, any inheritable fd the
    // daemon holds (a socket, a database handle a C library opened without
    // `O_CLOEXEC`) is handed to untrusted server code. Applies to the
    // watchdog too, which re-applies it to the real server it spawns.
    // SAFETY: `close_nonstdio_fds` only calls async-signal-safe
    // `fcntl`/`getrlimit`/`close_range`, as `pre_exec` requires.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(crate::process_group::close_nonstdio_fds);
    }

    for (key, value) in std::env::vars() {
        if is_env_allowed(&key) {
            let value = super::absolutize_ca_path(&key, &value);
            cmd.env(key, value);
        }
    }
    // Applied last so an explicit per-server `env` entry always wins over an
    // inherited one.
    for (key, value) in &config.env {
        cmd.env(key, value);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| McpError::Connect(format!("failed to spawn '{}': {e}", config.command)))?;
    // When watchdogged, `child` is the watchdog process; its pid is the target
    // for the catchable SIGTERM teardown path.
    let watchdog_pid: Option<i32> = if watchdogged {
        child.id().map(|id| id as i32)
    } else {
        None
    };

    // Windows counterpart to the unix process group the watchdog relies on:
    // hold the server in a kill-on-close job so its descendants cannot outlive
    // it. Inert on unix, and `None` (keep the existing cleanup) on any failure.
    let job = child.id().and_then(|pid| {
        crate::job_object::contain(pid, &config.server_name, crate::job_object::OnClose::Kill)
    });

    let stdin = child.stdin.take().ok_or_else(|| {
        McpError::Connect(format!("child '{}' produced no stdin", config.command))
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        McpError::Connect(format!("child '{}' produced no stdout", config.command))
    })?;
    let stderr_stream = child.stderr.take().ok_or_else(|| {
        McpError::Connect(format!("child '{}' produced no stderr", config.command))
    })?;

    // A single line larger than this is a hostile/broken peer; both the stdout
    // reader and the stderr pump enforce it so neither can OOM the process.
    let max_line_bytes = if config.max_line_bytes == 0 {
        DEFAULT_MAX_LINE_BYTES
    } else {
        config.max_line_bytes
    };

    // Pump stderr on a background task into the sink. Aborted on drop. Bounded
    // by the same per-line cap: a giant unterminated stderr line is the same
    // OOM vector as stdout. The sink gets the start of such a line and the rest
    // is skipped. The pump must not stop there: it owns the pipe's only read
    // end, so stopping would break the server's next write to stderr.
    let server_name = config.server_name.clone();
    let stderr_pump = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr_stream);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            match read_capped_line(&mut reader, &mut buf, max_line_bytes).await {
                Ok(true) => {
                    stderr(
                        &server_name,
                        &String::from_utf8_lossy(trim_trailing_cr(&buf)),
                    );
                    buf.clear();
                }
                Ok(false) => break,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    top_up_line_head(&mut reader, &mut buf, STDERR_CUT_LINE_BYTES).await;
                    buf.truncate(STDERR_CUT_LINE_BYTES);
                    stderr(
                        &server_name,
                        &format!("{}… [line cut]", String::from_utf8_lossy(&buf)),
                    );
                    buf = Vec::new();
                    match skip_past_newline(&mut reader).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => {
                            tracing::warn!(server = %server_name, error = %e, "mcp stderr read failed");
                            break;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(server = %server_name, error = %e, "mcp stderr read failed");
                    break;
                }
            }
        }
    });

    let reader = BufReader::new(stdout);

    Ok(StdioTransport {
        child: Arc::new(Mutex::new(Some(child))),
        stdin: Arc::new(Mutex::new(Some(stdin))),
        reader,
        line_buf: Vec::new(),
        discarding: false,
        max_line_bytes,
        stderr_pump: Some(stderr_pump),
        server_name: config.server_name,
        watchdog_pid,
        job,
    })
}

/// Read one newline-delimited line from `reader` into `buf`, enforcing a hard
/// byte cap as bytes arrive. Unlike [`AsyncBufReadExt::read_line`] / `read_until`,
/// which grow their target without limit, this errors the moment a single
/// pre-newline line would exceed `cap`, so a peer streaming megabytes with no
/// newline can't OOM the process. Returns `Ok(true)` when a line was read
/// (`buf` holds it, sans trailing `\n`), `Ok(false)` on clean EOF with no
/// buffered bytes, and an `InvalidData` error when the cap is exceeded.
///
/// Cancel-safe: bytes move from `reader` into `buf` only, and the *caller*
/// clears `buf` once it has consumed a complete line. A read dropped
/// mid-line (an abandoned tool call) keeps what it already took, and the next
/// call resumes the same line instead of decoding its tail as a fresh frame.
async fn read_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            // EOF: deliver a partial (unterminated) final line if we have one.
            return Ok(!buf.is_empty());
        }
        match available.iter().position(|&b| b == b'\n') {
            Some(idx) => {
                if buf.len() + idx > cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "line exceeds max_line_bytes",
                    ));
                }
                buf.extend_from_slice(&available[..idx]);
                reader.consume(idx + 1); // drop the newline
                return Ok(true);
            }
            None => {
                if buf.len() + available.len() > cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "line exceeds max_line_bytes",
                    ));
                }
                let n = available.len();
                buf.extend_from_slice(available);
                reader.consume(n);
            }
        }
    }
}

/// After [`read_capped_line`] refused a line, extend `head` to `want` bytes of
/// that line. The chunk that tripped the cap is still buffered in `reader`, so
/// this does not wait on the pipe, and it consumes nothing.
async fn top_up_line_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    head: &mut Vec<u8>,
    want: usize,
) {
    if head.len() >= want {
        return;
    }
    if let Ok(chunk) = reader.fill_buf().await {
        let line = chunk.split(|&b| b == b'\n').next().unwrap_or_default();
        head.extend_from_slice(&line[..line.len().min(want - head.len())]);
    }
}

/// Consume bytes from `reader` through the next `\n`, keeping none of them.
/// `Ok(true)` once the newline is consumed, `Ok(false)` at EOF. Cancel-safe:
/// each chunk is consumed as it is examined, so a dropped call resumes.
async fn skip_past_newline<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(false);
        }
        match available.iter().position(|&b| b == b'\n') {
            Some(idx) => {
                reader.consume(idx + 1);
                return Ok(true);
            }
            None => {
                let n = available.len();
                reader.consume(n);
            }
        }
    }
}

/// How many leading bytes of an over-cap line [`frame_head`] reads.
const FRAME_HEAD_BYTES: usize = 256;

/// Read what an over-cap line is from its first bytes, without parsing the
/// rest: the leading members up to and including `"id"` and the member after
/// it, or a leading `"method"`. String values with escapes, and any other
/// layout, are [`FrameHead::Unknown`].
fn frame_head(bytes: &[u8]) -> FrameHead {
    let mut s = Scanner { bytes, at: 0 };
    if !s.punct(b'{') {
        return FrameHead::Unknown;
    }
    let mut id = None;
    loop {
        let Some(key) = s.string() else {
            return FrameHead::Unknown;
        };
        if !s.punct(b':') {
            return FrameHead::Unknown;
        }
        match (key, id) {
            (b"method", _) => return FrameHead::Message,
            (b"result" | b"error", Some(n)) => return FrameHead::ReplyTo(n),
            (b"jsonrpc", _) => {
                if s.string().is_none() {
                    return FrameHead::Unknown;
                }
            }
            (b"id", None) => match s.number() {
                Some(n) => id = Some(n),
                None => return FrameHead::Unknown,
            },
            _ => return FrameHead::Unknown,
        }
        if !s.punct(b',') {
            return FrameHead::Unknown;
        }
    }
}

/// A forward-only reader over a line's first bytes, for [`frame_head`].
struct Scanner<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Scanner<'a> {
    fn skip_ws(&mut self) {
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn punct(&mut self, c: u8) -> bool {
        self.skip_ws();
        let found = self.bytes.get(self.at) == Some(&c);
        self.at += usize::from(found);
        found
    }

    /// A string with no escapes, returned without its quotes.
    fn string(&mut self) -> Option<&'a [u8]> {
        if !self.punct(b'"') {
            return None;
        }
        let rest = &self.bytes[self.at..];
        let end = rest.iter().position(|&b| b == b'"' || b == b'\\')?;
        if rest[end] != b'"' {
            return None;
        }
        self.at += end + 1;
        Some(&rest[..end])
    }

    fn number(&mut self) -> Option<u64> {
        self.skip_ws();
        let rest = &self.bytes[self.at..];
        let len = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        // A number the head cut off could be longer than it looks.
        if len == 0 || len == rest.len() {
            return None;
        }
        self.at += len;
        std::str::from_utf8(&rest[..len]).ok()?.parse().ok()
    }
}

/// Strip any trailing `\r` bytes (CRLF framing) without allocating.
fn trim_trailing_cr(buf: &[u8]) -> &[u8] {
    let end = buf.iter().rposition(|&b| b != b'\r').map_or(0, |i| i + 1);
    &buf[..end]
}

/// Connected stdio transport.
pub struct StdioTransport {
    child: Arc<Mutex<Option<Child>>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    reader: BufReader<tokio::process::ChildStdout>,
    line_buf: Vec<u8>,
    /// The tail of an over-cap line is still to be skipped before the next
    /// frame. Kept across `recv` calls so a read dropped mid-skip resumes it.
    discarding: bool,
    /// Per-line byte cap for stdout, resolved from config at spawn.
    max_line_bytes: usize,
    stderr_pump: Option<JoinHandle<()>>,
    server_name: String,
    /// When spawned under the Unix watchdog, the watchdog process's pid. A
    /// catchable `SIGTERM` here asks it to reap the real server group. `None`
    /// for direct spawns (non-unix), which rely on `kill_on_drop`.
    watchdog_pid: Option<i32>,
    /// Windows containment for the server's descendants. Held for the
    /// transport's whole life: the job kills its members when the last handle
    /// closes, so dropping this is what reaps the tree. Always `None` on unix,
    /// where the watchdog's process group does the same job.
    job: Option<crate::job_object::JobObject>,
}

impl StdioTransport {
    /// Server name, for diagnostics.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn send(&mut self, msg: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(b'\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| {
            McpError::TransportClosed(format!("{}: stdin closed", self.server_name))
        })?;
        stdin.write_all(&bytes).await.map_err(|e| {
            McpError::TransportClosed(format!("{}: stdin write failed: {e}", self.server_name))
        })?;
        stdin.flush().await.map_err(|e| {
            McpError::TransportClosed(format!("{}: stdin flush failed: {e}", self.server_name))
        })?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<Message>> {
        loop {
            if self.discarding {
                match skip_past_newline(&mut self.reader).await {
                    Ok(true) => self.discarding = false,
                    Ok(false) => return Ok(None),
                    Err(e) => {
                        return Err(McpError::TransportClosed(format!(
                            "{}: stdout read failed: {e}",
                            self.server_name
                        )))
                    }
                }
            }
            match read_capped_line(&mut self.reader, &mut self.line_buf, self.max_line_bytes).await
            {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    // Oversized single line. Nothing past the cap is buffered:
                    // what was read is dropped and the rest of the line is
                    // skipped on the next read. One big line does not take the
                    // server's tools away; its first bytes say whose it was.
                    let mut head = std::mem::take(&mut self.line_buf);
                    top_up_line_head(&mut self.reader, &mut head, FRAME_HEAD_BYTES).await;
                    self.discarding = true;
                    return Err(McpError::ResponseTooLarge {
                        server: self.server_name.clone(),
                        limit: self.max_line_bytes,
                        head: frame_head(&head),
                    });
                }
                Err(e) => {
                    return Err(McpError::TransportClosed(format!(
                        "{}: stdout read failed: {e}",
                        self.server_name
                    )))
                }
            }
            let trimmed = trim_trailing_cr(&self.line_buf);
            if trimmed.is_empty() {
                // Empty keepalive line — loop instead of recursing.
                // Hostile peer sending infinite empty lines would otherwise
                // blow the stack via boxed-future allocation.
                self.line_buf.clear();
                continue;
            }
            let decoded = decode_line(trimmed);
            self.line_buf.clear();
            return decoded.map(Some);
        }
    }

    async fn close(&mut self) -> Result<()> {
        // Drop stdin to signal EOF, then await the child briefly so that
        // close()'s contract — "graceful shutdown" — is honored rather than
        // returning while the child is still running.
        {
            let mut guard = self.stdin.lock().await;
            drop(guard.take());
        }
        // Ask the watchdog to reap the real server group (catchable SIGTERM);
        // the `child.wait()` below then reaps the watchdog process itself.
        #[cfg(unix)]
        if let Some(pid) = self.watchdog_pid {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        if let Some(mut child) = self.child.lock().await.take() {
            // Grace before we SIGKILL `child`. For a direct spawn `child` is the
            // server, and 250ms after EOF is plenty for a well-behaved server.
            // For a watchdogged spawn `child` is the WATCHDOG, which itself
            // needs time to notice our SIGTERM (≤100ms poll), let the server
            // exit on EOF (~300ms), SIGTERM the server group, wait out its own
            // ~300ms grace, then SIGKILL — so a 250ms window here would SIGKILL
            // the watchdog mid-reap and strand the very server it exists to
            // clean up. Give it comfortably more than that whole budget.
            let graceful_wait = if self.watchdog_pid.is_some() {
                std::time::Duration::from_millis(1200)
            } else {
                std::time::Duration::from_millis(250)
            };
            match tokio::time::timeout(graceful_wait, child.wait()).await {
                Ok(Ok(_status)) => {}
                Ok(Err(e)) => {
                    tracing::debug!(server = %self.server_name, error = %e, "mcp child wait failed");
                }
                Err(_) => {
                    if let Err(e) = child.start_kill() {
                        tracing::debug!(server = %self.server_name, error = %e, "mcp child kill failed");
                    }
                    // Reap the zombie. kill_on_drop also covers this, but
                    // doing it explicitly keeps the contract honest.
                    if let Err(e) = child.wait().await {
                        tracing::debug!(server = %self.server_name, error = %e, "mcp child reap failed");
                    }
                }
            }
        }
        // Only now: a server that logs while it shuts down needs a reader.
        if let Some(handle) = self.stderr_pump.take() {
            handle.abort();
        }
        // The watchdog has now been reaped, freeing its pid. Clear it so the
        // Drop path can't re-`SIGTERM` a recycled pid (PID reuse would land the
        // signal on an unrelated process during heavy spawn churn).
        self.watchdog_pid = None;
        // Kill anything the server left behind. The server itself is already
        // gone by here; this is for the descendants `start_kill` never reached.
        // Dropping the job would do the same, but `close` promises the tree is
        // down by the time it returns, not whenever the transport is dropped.
        if let Some(job) = self.job.take() {
            job.terminate();
        }
        Ok(())
    }
}

/// Reap a watchdogged server on a plain drop (no `close`). Watchdogged spawns
/// disable `kill_on_drop`, so without this the watchdog — and the server it
/// supervises — would leak. SIGTERM (catchable) tells the watchdog to tear the
/// server group down; if a runtime is present we also reap the watchdog zombie.
/// The process half is a no-op for direct (non-watchdog) spawns, which
/// `kill_on_drop` already covers.
#[cfg(unix)]
impl Drop for StdioTransport {
    fn drop(&mut self) {
        // The stderr pump ends on pipe EOF, and EOF needs *every* writer gone.
        // A descendant that left the server's process group (a `setsid`
        // daemon the server forked) keeps the write end open after the server
        // itself is reaped, and the reader task plus its fd would live for as
        // long as that stranger does. So abort it: at once for a direct spawn,
        // which dies with this drop, and after the reap below for a watchdogged
        // one, whose server may still log while it shuts down. If this process
        // itself exits first, the runtime drops that task and the pipe closes.
        let pump = self.stderr_pump.take();
        let Some(pid) = self.watchdog_pid else {
            if let Some(pump) = pump {
                pump.abort();
            }
            return;
        };
        // Harmless if `close` already reaped it (SIGTERM to a dead pid → ESRCH).
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let child = self.child.clone();
            handle.spawn(async move {
                if let Some(mut c) = child.lock().await.take() {
                    // Reap so the SIGTERM'd server doesn't linger as a zombie; it may already be gone.
                    let _ = c.wait().await;
                }
                if let Some(pump) = pump {
                    pump.abort();
                }
            });
        } else if let Some(pump) = pump {
            pump.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn capped_line_reads_valid_then_rejects_oversized_unterminated() {
        // A well-formed line, then 200 bytes with no newline. Cap = 16 means
        // the first line is delivered and the second read trips the cap — the
        // real "valid message then hostile long line" shape.
        let mut data = b"valid\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', 200));
        let mut reader = BufReader::new(&data[..]);
        let mut buf = Vec::new();

        assert!(read_capped_line(&mut reader, &mut buf, 16).await.unwrap());
        assert_eq!(buf, b"valid");
        buf.clear();

        let err = read_capped_line(&mut reader, &mut buf, 16)
            .await
            .expect_err("oversized unterminated line must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn capped_line_trips_across_chunk_boundaries() {
        // 40 bytes, no newline, fed 4 bytes per fill_buf so the cap must be
        // enforced across many reads rather than in a single buffer.
        let data = [b'x'; 40];
        let mut reader = BufReader::with_capacity(4, &data[..]);
        let mut buf = Vec::new();

        let err = read_capped_line(&mut reader, &mut buf, 16)
            .await
            .expect_err("cross-chunk overflow must trip the cap");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn capped_line_passes_large_terminated_line_under_cap() {
        // 1000-byte terminated line, tiny read buffer, cap well above it: the
        // bound must not reject legitimate large-but-terminated frames.
        let mut data = vec![b'a'; 1000];
        data.push(b'\n');
        let mut reader = BufReader::with_capacity(8, &data[..]);
        let mut buf = Vec::new();

        assert!(read_capped_line(&mut reader, &mut buf, 4096).await.unwrap());
        assert_eq!(buf.len(), 1000);
    }

    #[tokio::test]
    async fn capped_line_resumes_a_line_after_the_read_is_dropped() {
        // An abandoned call drops `recv` mid-frame. The bytes already taken
        // from the pipe must survive in `buf`, or the next read decodes only
        // the tail of the frame and the session reports a protocol error.
        use tokio::io::AsyncWriteExt;
        let (mut peer, ours) = tokio::io::duplex(64);
        let mut reader = BufReader::new(ours);
        let mut buf = Vec::new();

        peer.write_all(br#"{"jsonrpc":"2.0","#).await.unwrap();
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            read_capped_line(&mut reader, &mut buf, 4096),
        )
        .await;
        assert!(dropped.is_err(), "no newline yet, so the read is pending");

        peer.write_all(b"\"id\":7}\n").await.unwrap();
        assert!(read_capped_line(&mut reader, &mut buf, 4096).await.unwrap());
        assert_eq!(buf, br#"{"jsonrpc":"2.0","id":7}"#);
    }

    #[test]
    fn frame_head_reads_only_a_leading_id_or_method() {
        use crate::errors::FrameHead;
        let cases: [(&str, FrameHead); 10] = [
            (
                r#"{"jsonrpc":"2.0","id":7,"result":{"content":"#,
                FrameHead::ReplyTo(7),
            ),
            (
                r#"{ "id" : 12 , "jsonrpc":"2.0", "error":{"#,
                FrameHead::ReplyTo(12),
            ),
            (
                r#"{"jsonrpc":"2.0","method":"notifications/message","params":"#,
                FrameHead::Message,
            ),
            (
                r#"{"jsonrpc":"2.0","id":3,"method":"sampling/createMessage""#,
                FrameHead::Message,
            ),
            // The id comes after the payload, so the head cannot see it.
            (
                r#"{"jsonrpc":"2.0","result":{"content":[{"id":7"#,
                FrameHead::Unknown,
            ),
            // Cut off mid-number: 12 could be 123.
            (r#"{"jsonrpc":"2.0","id":12"#, FrameHead::Unknown),
            (
                r#"{"jsonrpc":"2.0","id":"abc","result":"#,
                FrameHead::Unknown,
            ),
            (
                r#"{"jsonr\u0070c":"2.0","id":1,"result":"#,
                FrameHead::Unknown,
            ),
            (r#"{"jsonrpc":"2.0","id":1"#, FrameHead::Unknown),
            ("xxxxxxxx", FrameHead::Unknown),
        ];
        for (head, want) in cases {
            assert_eq!(frame_head(head.as_bytes()), want, "{head}");
        }
    }

    #[tokio::test]
    async fn capped_line_eof_with_empty_buffer_returns_false() {
        let mut reader = BufReader::new(&b""[..]);
        let mut buf = Vec::new();
        assert!(!read_capped_line(&mut reader, &mut buf, 16).await.unwrap());
    }

    #[tokio::test]
    async fn capped_line_delivers_unterminated_final_under_cap() {
        // A final line with no trailing newline, under the cap, is delivered.
        let mut reader = BufReader::new(&b"tail-no-newline"[..]);
        let mut buf = Vec::new();
        assert!(read_capped_line(&mut reader, &mut buf, 64).await.unwrap());
        assert_eq!(buf, b"tail-no-newline");
    }

    #[test]
    fn trim_trailing_cr_strips_crlf_but_keeps_content() {
        assert_eq!(trim_trailing_cr(b"hello\r"), b"hello");
        assert_eq!(trim_trailing_cr(b"hello"), b"hello");
        assert_eq!(trim_trailing_cr(b"hello\r\r"), b"hello");
        assert_eq!(trim_trailing_cr(b"\r"), b"");
        assert_eq!(trim_trailing_cr(b""), b"");
    }
}
