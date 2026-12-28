# Borg

AI personal assistant agent in Rust, security-first by default. The agent writes its own tools at runtime. Single binary, all integrations compiled in. Data dir: `~/.borg/`.

## Architecture

Cargo workspace, no-prefix crate names:

| Crate | Purpose |
|-------|---------|
| `interface` | Binary `borg`: REPL, TUI, clap, onboarding |
| `cortex` | Agent loop, LLM, memory, identity, config, tools, skills |
| `heartbeat` | Proactive scheduler |
| `sandbox` | macOS Seatbelt + Linux Bubblewrap |
| `coding` | Patch DSL parser + applicator |
| `gateway` | Webhook gateway, native channel integrations (daemon-internal sub-library) |
| `plugins` | Marketplace catalog + installer |
| `protocols` | tonic gRPC schema |
| `identity` | Internal CA, cert lifecycle, OS keychain wrapping |
| `borgd` | Long-running gRPC daemon |

iMessage is macOS-only via `#[cfg(target_os = "macos")]`. Smaller crates (apply-patch, sandbox, heartbeat, plugins) enforce `#![warn(missing_docs)]`.

### Web surfaces (TypeScript)

A Bun workspace alongside the crates. **Package manager is Bun**, not npm/yarn/pnpm.

| Package | Purpose |
|---------|---------|
| `apps/desktop` | Electron shell. Main process holds the gRPC channel to borgd's unix socket; the renderer reaches it over a typed IPC bridge |
| `apps/web` | Browser SPA. Served by the gateway at `/ui/`, embedded into `borgd` via rust-embed |
| `packages/app` | The product: routes, feature pages, providers. Shared verbatim by both apps |
| `packages/ui` | Design system. Presentational only — every component takes data via props |
| `packages/client` | Generated gRPC client + the `BorgTransport` seam, with a node (UDS) and a web (gRPC-Web) implementation |

Both apps are thin shells: they build a transport, name their platform, and mount `<BorgApp/>`. A feature is written once in `packages/app` and appears on both.

**The transport seam is the invariant.** Feature code calls `createBorgClient(transport)` and never learns which surface it is on. Desktop goes IPC → unix socket (authenticated by file permissions); the browser goes gRPC-Web → the gateway's `/grpc` mount (authenticated by a client token). Adding a second hand-written client is the failure mode to avoid.

## Build & Test

```sh
cargo build
cargo fmt --check
cargo clippy -- -D warnings
cargo test --workspace --lib --bins 2>&1 | tee /tmp/borg-test.log
```

**Dev cadence.** Per-edit: `cargo build` + targeted `cargo test -p <crate> <new_test_name>` only. Skip `fmt --check`, `clippy`, full `--workspace` until ship-time (`/ship` runs them). CI re-runs everything. Investigation that needs >3 reads/greps → Explore subagent. Batch independent tool calls in one message.

**Run tests once.** `tee` to a log, then grep/tail. Use `--lib --bins` for feedback; full `--workspace` only for ship checks. Coverage: `just coverage`. Complexity: `just complexity` (lizard via uvx, warns on CCN > 15). CI gates via `cargo llvm-cov --fail-under-lines <n>`, a ratchet set to today's number — raise it as tests land, never lower it.

**Coverage.** The standard is line coverage above 90%. All new or modified code must have corresponding test coverage — no exceptions. The workspace sits below that today, so CI's `--fail-under-lines` is a ratchet at the current number: it stops regressions, and every coverage push raises it. Raising the ratchet is part of the work, not a follow-up.

**Autofixing lints.** Prefer `cargo fixit` over `cargo clippy --fix` — it's a drop-in replacement and dramatically faster (up to ~120x on large workspaces). Install with `cargo install cargo-fixit`; it's a local convenience, not wired into CI or the `justfile`. The maintainer is a contributor to it, so bug reports and rough edges are worth surfacing rather than working around.

**Live-LLM/live-MCP lanes (real network) are opt-in** — see `crates/cortex/tests/live_network_integration.rs`, `crates/cortex/tests/live_decision.rs` and `crates/mcp/tests/live_mcp.rs`. Default `cargo test` stays hermetic.

### Web surfaces

```sh
just web-install     # bun install (workspace)
just gen             # regenerate packages/client/src/gen from crates/protocols/proto
just gen-check       # fail if the committed client drifted from the protos
just web-lint        # prettier --check + typecheck every package
just web-test        # vitest across every package, with the 90% coverage gate
just web-build       # build apps/web (REQUIRED before cargo build — borgd embeds it)
just web-dev         # SPA dev server on :5174, proxies /grpc to a local borgd
just desktop-dev     # Vite + Electron with hot reload
just web-ci          # everything CI runs for the web side
just pbt-web         # Bombadil explores the SPA at random against a scratch borgd (packages/pbt)
just pbt-desktop     # the same for the Electron app, through its remote debugger
```

**Generated code is committed.** `packages/client/src/gen` comes from the same protos `crates/protocols/build.rs` compiles for Rust. Change a proto → run `just gen` → commit both sides. The codegen drift step in CI's Web surfaces job fails otherwise.

**Build order matters for releases.** `borgd` embeds `apps/web/dist` at compile time, so `just web-build` must run before `cargo build --release`. `apps/web/dist/.gitkeep` is committed so a clean checkout still compiles; an empty dist serves a "web UI not bundled" page instead of failing.

**One release train.** `.github/workflows/release.yml` builds a `vX.Y.Z` release with the `borg`/`borgd` archives (SPA embedded) and the desktop installers together. Run it from Actions → Release → Run workflow (`mode: artifacts` builds without publishing) or push a `v*` tag. Bump the `[workspace.package]` version in `Cargo.toml` and `apps/desktop/package.json` first; the workflow refuses a mismatch and a commit whose CI has not passed.

**Desktop installers carry `borgd`.** The release packs the same `borgd` the CLI archive ships as `Contents/Resources/bin/borgd` (`extraResources`); locally `just desktop-bundle-borgd` does the same before `pack`/`dist`.

**Windows has no daemon socket.** `borgd` serves an owner-only named pipe there and writes its name into `borgd.sock` (`protocols::pipe`). Clients connect through `protocols::connect_local` (Rust) or `localAddress` (`@borg/client/node`), never by treating the path as a socket. The Windows CI job runs the pipe tests and compiles `borg` + `borgd`.

**Provider and model lists come from the daemon.** `Admin.GetSetupStatus` serves `cortex::llm::provider_catalog::ONBOARDABLE` + the model catalog + what `credential_detect` found on the machine. The TUI wizard, `packages/app` onboarding, settings pickers, and the composer's model pill all read that one list — never add a provider or model constant in TypeScript. Keys saved by the GUI (`SetApiKey` literal → `credentials.{provider}` row) reach the LLM because `Config::load_from_db` folds that row into `llm.api_key`; `borgd` also loads `~/.borg/.env` at startup.

LLM credentials: one of Anthropic, OpenAI, Gemini, Bedrock, xAI, Azure OpenAI, or Ollama.

## Critical Invariants

### Error Handling — No Silent Swallowing

**NEVER silently discard errors with `let _ = ...` or `.ok()` on operations that matter.**

- Propagate with `?` when caller returns `Result`.
- Log + continue in fire-and-forget contexts; always `tracing::warn!` on the error path.
- `let _ = ...` ONLY for truly best-effort ops (typing indicators, terminal cleanup in Drop, temp file removal).
- If we report success to the user, it MUST actually succeed.

### UX — Ask Before Changes

**Reading never asks; a change asks once, in the conversation.** With `security.ask_before_changes` on (the default) the agent loop stops before a tool call that writes, deletes or updates and waits for Allow / Allow in this chat / Deny. Off, the agent just executes. One classifier decides (`crates/cortex/src/approval.rs`) and one gate asks (`approval_gate` in `agent/tool_execution.rs`): a tool never raises its own dialog, and a surface never decides what needs asking. A new tool asks by default — add it to the read-only or internal lists only when it changes nothing a person would care about. Where nobody can answer (scheduled work, channels, `borg ask`) the action does not run. Approval is not a security boundary: sandboxing, the deny list and rate limiting are, and they apply either way. See `docs/approvals.md`.

### UX — Progressive Disclosure

**Non-technical user first, on every surface (TUI, web, desktop).** Power users come second, never at the first pass's cost. Think Apple: minimal, opinionated, depth available but not at the door.

Default view shows the smallest control set that finishes the job; the rest sits one deliberate step deeper (collapsed "Advanced", secondary panel, or `borg settings`).

- Good default beats a knob — a `define_settings!` row is not a mandate to ship UI for it.
- Label by outcome ("Let Borg act on its own"), not subsystem (`heartbeat.min_interval_secs`).
- Errors name the next action in plain words, never a raw code.
- Two controls, one outcome → delete one.
- A fresh install reaches a working conversation with credentials as the only input, no docs.
- **No filler copy.** Don't add text that narrates the UI or restates the obvious ("Meetings you take notes in show up here", "Your X will appear here", "Borg notices Y on a Mac"). It reads as tacky and talks down to the user. An empty list renders nothing (or one control that acts); a line of copy earns its place only when the user needs it to act or to understand a failure.

### Mouse Interaction — Hard Invariant

**Native click+drag text selection MUST work in the transcript with no modifier keys.** Has regressed multiple times.

**Strategy:** inline viewport via `custom_terminal::Terminal::with_options` + `tui_lifecycle::Tui::insert_history_lines`. Trackpad/wheel scrolls the terminal pane natively. xterm Alternate Scroll Mode (`?1007h`) enabled on alt-screen surfaces. Teardown resets it and then re-emits `?1007h` after `?1049l` only when the startup probe saw the terminal had it on (`query_initial_alternate_scroll`). Ctrl+T opens transcript pager for full-text search.

**FORBIDDEN (will regress text selection):** `?1000h`, `?1002h`, `?1003h`, `?1006h`, crossterm `EnableMouseCapture`/`DisableMouseCapture`/`Event::Mouse`/`App::handle_mouse`/`MouseEventKind`, scrollbar click/drag. Guard tests in `crates/interface/src/tui/mod.rs` and `app.rs` use `include_str!` to detect reintroduced patterns — do not weaken.

### Tool Conservation

Every tool's JSON schema is sent every turn (~5KB+). Prefer adding actions/parameters to existing tools. If achievable via `run_shell` or an existing tool, don't create a new one.

### Test Quality — No Fluff Tests

**Tests must encode expected/spec behavior, not rubber-stamp current implementation.** Start from the spec/invariant; if the implementation is wrong, the test should fail.

**Every test must be able to fail for a real-world reason.** Reject:
- **Tautological** — asserting on values the test set, on `Default`/`Clone` output, or compile-time constants.
- **Over-mocked** — mock returns canned data; test asserts on canned data.
- **Smoke-only** — `.is_ok()` / `.is_some()` / "didn't panic" with no meaningful assertion.
- **Enum-variant-exists** — `assert!(matches!(x, Event::Foo { .. }))` is compiler-checked.
- **Source-grep tests** — only acceptable for invariants types can't express (prompt-cache and TUI mouse guards are exceptions, not templates).
- **Near-duplicate per-variant tests** — collapse into table-driven.

Every behavior-changing commit/PR includes tests. Bug fixes need a regression test.

### Patch DSL

`+` added, ` ` (space) context, `-` removed. Omitting the prefix is a common mistake. Anchor ambiguous hunks with `@@ method_name` (or `@@ class Foo`); stack anchors for nested scopes. Full grammar/examples: `docs/patch-dsl.md`.

### mTLS — TCP Listener

`borgd --listen <addr>` requires mutual TLS. UDS is plaintext (filesystem perms 0600 own isolation).

- `build_server_tls_config` MUST be applied to any `tonic::Server` bound to a network socket. `auth_interceptor` MUST come from `auth::build_verifier` — never construct `TofuVerifier` inline.
- Clients connect via `daemon_client::connect_tcp`, loading three keychain PEMs (`CLIENT_CERT_KEY_ACCOUNT`, `CLIENT_KEY_KEY_ACCOUNT`, `CA_CERT_ACCOUNT`). Missing PEMs surface "run `borg device pair` first".

Server cert SAN is `localhost` — exposing beyond loopback needs operator's hostname added first. Guard tests in `crates/borgd/tests/mtls_handshake_e2e.rs`.

### Security — Blocked Paths

`[security] blocked_paths` defaults: directories `.ssh`, `.aws`, `.gnupg`, `.config/gh`, `.config/gcloud`, `.azure`, `.kube`, `.docker` (`sandbox::constants::CREDENTIAL_HOME_PATHS`, also audited by `host_audit`; the sandbox backends deny only the `SENSITIVE_HOME_PATHS` subset `.ssh`, `.aws`, `.gnupg`, `.config/gh` so `kubectl`/`docker`/`gcloud`/`az` still run), the agent CLI login files `.codex/auth.json` and `.claude/.credentials.json` (`AGENT_CLI_LOGIN_FILES`: always in the effective list, also over a stored one, and denied by the sandbox under `$HOME` only so a project's `.claude/` stays usable) plus files `.env`, `.envrc`, `credentials`, `private_key`, `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`. Filtered from `fs_read`/`fs_write` and checked in `list_dir`. Matching is per path-component with **dotted-family** coverage on the final component: a `.env`/`private_key`/`credentials` entry also blocks `.env.local`, `private_key.pem`, `credentials.json` (component-suffix `entry.` — not substring, so `.environment`/`.sshrc` are not over-blocked).

**Borg's own control-plane data is read-denied on top of that, and not configurable.** Every in-process reader whose bytes reach the model or leave the machine (`read_file`, `list_dir` and its child entries, `@path` mentions, `transcribe_audio`, browser `upload`, `[MEDIA:]` attachments, project instruction files, every `apply_patch` target, `borg memory write --file`) applies the gate in `is_read_denied` (`tool_handlers/filesystem/blocked.rs`): the blocklist plus, under the data dir, the `borg.db` family (`borg.db`, then `-` or `.` and anything: WAL/SHM, a quarantined copy), `secrets/`, `checkpoints/`, `hooks.json`, `.credentials.json`, `.scripts_key`, `.env`, `backups/` and `editor/` — also where such an entry is a link to another volume, and in the `<data dir>.bak.<time>` copy a forced restore sets aside. `allowed_paths` cannot lift it. The sandbox deny-read list for `~/.borg` (`BORG_DIR_DENY_READ` in `crates/sandbox/src/policy.rs`) names the same secret stores, so a sandboxed shell reads no more than the file tools; add a new store to both. On Linux, bwrap binds the data dir as a view built from what may be read (`bind_view_without_denied` in `crates/sandbox/src/bubblewrap.rs`), never as the whole directory with a mask on each denied file: SQLite makes and removes `borg.db-wal`, bwrap cannot mount over a name that is gone, and a mask does not follow a file that is made again. A new tool that opens a user-named file calls `is_read_denied` (or `ReadGate` for many paths), never `is_blocked_path` alone, and sends only regular files off the machine; its test aims the gate at a scratch data dir with `test_home::scoped`, never by setting `BORG_HOME`.

**Wire logs have a level ceiling `RUST_LOG` cannot lift.** `chromiumoxide::conn` (every CDP command and reply, typed text included) stays at ERROR and `tungstenite` (frame payloads, handshake headers) at INFO, children included — `WIRE_LOG_CEILINGS` in `crates/cortex/src/telemetry.rs`. A log sink is built through `install_subscriber` or `with_wire_log_ceiling`, never from a bare `EnvFilter`. The ceiling only removes events; do not replace it with an `EnvFilter` directive, which would enable its level under a quieter `RUST_LOG`.

### KEK Backend — Headless VPS Default

`security.kek_backend` (`auto` | `os_keychain` | `file`, default `auto`). On `Auto`, probes OS keychain; falls back to `FileKekStore` (passphrase-encrypted at `~/.borg/secrets/kek.enc`, passphrase from `BORG_KEK_PASSPHRASE`). File backend posts as `Reduced` (×0.85 XP); `borg service install --secure` upgrades on Debian/Ubuntu. Agent always boots.

### Subsystem Supervision

**Bare `tokio::spawn` for new long-running daemon subsystems is forbidden** — use `spawn_supervised` from `crates/borgd/src/supervisor.rs`. Panic-catching, exponential backoff respawn, degraded-state cap (5 restarts in 10min → Fail). Heartbeat scheduler loop is panic-isolated per-iteration with a 60s liveness counter.

### Hooks Can Never Break the Agent

`PreToolUse` non-zero exit aborts the tool call. On exit 0 a `PreToolUse` hook may rewrite the call's arguments by printing `{"action":"modify","args":{…}}` (or the Claude Code `{"decision":"modify","tool_input":{…}}`) on stdout — shallow-merged over the original, applied before plan mode, the repeat guard, and the rate limiter. Block beats modify; unparseable stdout warns and runs the call unchanged. All other hook failures log + continue. User scripts at `~/.borg/hooks.json` (Claude Code-compatible).

## Systems Reference (file pointers — read the code for detail)

| System | Lives in | Notable gotcha |
|---|---|---|
| Tools | `crates/cortex/src/tool/definitions.rs` + `tool_handlers/` | `schedule.create` `pre_run_command` injects stdout as `<preprocessed_context>` before LLM; `schedule` `continuity` (opt-in, prompt tasks only) replays the last 3 runs' results as prior turns; silence markers (`[SILENT]`/`<SILENT>`/`HEARTBEAT_OK`) detected via `cortex::agent::silence` — autonomous lanes suppress on first/last marker line, interactive lanes only on marker-only replies |
| Goals | `crates/cortex/src/goals/` | Per-session Ralph loop; `goals` row is source of truth; sub-agents do NOT inherit parent goal. **Quality gates** (`goals/gates.rs`, `goal_gates` table): shell commands that must exit 0 before the goal completes — run at the turn boundary *before* the continuation, failure output becomes the continuation prompt, every gate runs at every turn boundary (a recorded failure is never replayed), a failure counts against the retry cap only when neither the workspace fingerprint nor the exit code changed, retry exhaustion pauses the goal. `/goal gate add --freeze <path> <cmd>` (`goals/freeze.rs`) digests the files the check reads; an edited, added or missing one fails the gate without running it and is named to the agent, so the agent cannot pass by editing the test |
| Multi-Agent | `crates/cortex/src/multi_agent/` | `toolsets: []` ≠ None (means "no tools"); orchestrator role requires `agents.orchestrator_enabled` + depth check; Plan-mode children stay read-only even at orchestrator role; stall watchdog cancels a child after 450s no-progress + 120s grace (terminal `Errored{stalled: …}`). An in-flight tool call holds the idle counter for a *bounded* `agents.tool_stale_cycles` (60 x 30s) so a quiet build is not killed — the bound is what keeps a wedged tool killable |
| Config | `crates/cortex/src/config/` | DB-only, no config.toml; add fields to `<section>.rs` + `define_settings!` in `settings_table.rs` |
| Memory | `crates/cortex/src/memory/` | Two-tier (session + `memory_entries`); `write_memory` enforces 20k-token cap + prompt-injection scan; `memory.provider` (default `native`) selects backend; external impls fall back to native with one-shot warn |
| Skills | `crates/cortex/skills/` + `crates/cortex/src/skills.rs` | SKILL.md + YAML frontmatter; three tiers, built-in > project (`<workspace>/.borg/skills/`, `.agents/skills/`, gated by `skills.project_discovery`) > user (`~/.borg/skills/<name>/`). Project tier needs an explicit workspace — `borgd`'s cwd is never used. Same-name shadows of built-ins are ignored by the loader (embedded copy wins), but a skill dir's `scripts/` executes from disk — skill patches refuse built-in names |
| Channels | `crates/gateway/src/<name>/` | Per-channel/sender LLM routing via `[[gateway.bindings]]`; thread-scoped session key `{sender_id}:{thread_id}` |
| Approvals | `crates/cortex/src/approval.rs` + `approval_gate` in `crates/cortex/src/agent/tool_execution.rs` | `security.ask_before_changes` (default on). Runs after the hook, Plan-mode, repeat, budget and rate gates, on the sequential AND the parallel path. Shell commands are split quote-aware; a part the splitter cannot follow (substitution, heredoc, subshell) asks and offers no standing grant. Grants ("allow in this chat") live on the `Agent`, in memory only, and are dropped when the agent starts or loads another conversation; destructive verbs, redirects, shells, interpreters, `xargs` and commands with a leading variable assignment are never grantable. Sub-agents ask through the parent's turn (`ApprovalRelay`), awaited inline so the stall watchdog does not count a person's thinking time. A turn started inside the daemon (channel, webhook, scheduled run) goes through `bridge_turn` (`crates/borgd/src/session/executor.rs`), which answers `unavailable` when no window has the conversation open and still forwards a `prompt_request:approval` notice: scheduled tasks and subscription runs finish and list what was skipped (`SkippedActions` in `crates/borgd/src/task_runner.rs`), heartbeat runs stop; `borg ask` and `borg send` answer `Unavailable` themselves; `borg acp` asks through the editor's `session/request_permission`. Wire: `AgentEvent.approval_request`, answered via `RespondToPrompt` with `true` / `always` / `false`; the daemon then pushes `prompt_resolved` to every subscriber, and `Session.Stream` re-sends a still-open request to a client whose cursor is past it (dedupe on `prompt_id`). See `docs/approvals.md` |
| Collaboration Modes | `crates/cortex/templates/collaboration_mode/` | Execute (default) + Plan (read-only); "Default" mode removed — `"default"` is a `FromStr` legacy alias only |
| Agent Loop | `crates/cortex/src/agent/` | `<internal>` tags stripped real-time; loop safety: `ToolCallRepeatTracker` (Allow→Backoff→Block, cap `loop_guard.identical_call_max=3`), `UnknownToolTracker` (soft error then terminal at `unknown_tool_max_per_name=2`) |
| Heartbeat | `crates/heartbeat/` + `crates/borgd/src/heartbeat.rs` | Two schedulers: `heartbeat::scheduler` is tick generator only, `borgd::scheduler` is the dispatcher — don't merge. `heartbeat.min_interval_secs=60` in production. Skips cleanly when `llm.provider` unset (`SkipReason::NoLlmProvider`). **Not** the same thing as a *session* heartbeat (below) — two systems, one word |
| Session Heartbeat | `crates/borgd/src/session_heartbeat.rs` + `crates/cortex/src/db/session_heartbeat.rs` | `/heartbeat every <interval> <prompt>` (alias `/hb`): a recurring prompt injected as a plain user turn into **this** conversation when the session is live and idle. In-process and session-scoped; the `heartbeat` crate above is the durable isolated-job lane. Missed ticks coalesce (re-anchors on fire, never a backlog), 60s floor, never interrupts a running turn |
| Meetings | `crates/cortex/src/meetings/` + `crates/borgd/src/meetings/` + `crates/borgd/src/grpc/meetings.rs` + `packages/app/src/features/meetings/` + `apps/desktop/electron/meetings.ts` | Nothing joins the call: the **desktop app** captures mic ("Me") + system audio ("Them") and `PushAudio`s 25 s WAV chunks; `borgd` transcribes with `audio.models` via `AudioTranscriber::from_models` (dictation's `audio.enabled` gate does not apply). `PushAudio` is idempotent per `(meeting, track, seq)` and orders by `offset_ms` — `seq` may skip after a panel reload. The detector (`meetings-detector`) is macOS 14+ only (CoreAudio process objects, all `unsafe` in `detector/macos.rs`), stands aside while a meeting records, and never emits while `meetings.enabled` is off; auto-start is daemon-side. `meetings-finalizer` writes summaries (aux LLM, usage logged) and stops recordings quiet for 5 min. One calendar at a time (Google OAuth with the user's own client, or ICS); the Google sign-in lives in `meetings.calendar.google`, **not** `credentials.*` (those rows are LLM/speech keys). The `meetings` tool is advertised only when enabled. See `docs/meetings.md` |
| Views | `crates/cortex/src/artifacts/` + `crates/cortex/src/tool/artifact.rs` + `crates/cortex/skills/generative-ui/` + `crates/borgd/src/grpc/artifacts.rs` + `crates/gateway/src/artifacts.rs` + `apps/web/src/viewer/` + `packages/ui/src/view/` + `packages/app/src/features/artifacts/` | The agent builds an interactive view (charts, tables, numbers, forms) with the `artifact` tool; the user-facing word is **Views**, the code says artifact. A view is data and a layout from a closed catalog, never code: the catalog exists once in `artifacts/spec.rs` and `packages/ui/src/view/catalog.json` is a tested copy. The apps learn of a view from the tool's JSON text answer (`{"artifact": {...}}`), live and from history alike, so `saved_reply` is a contract. Filters and sums run in the renderer, not the daemon. Versions are immutable (newest 30 kept). The tool is offered only while `artifacts.enabled` is on and asks no approval. A **page** (`kind: "page"`) is HTML the model wrote and is shown as untrusted content: `PageFrame` (sandboxed `srcdoc` frame, no origin) with the policy from `artifacts::page::policy` in front of it, and `frame-src 'none'` on both `index.html` files plus `will-frame-navigate` in `harden.ts` so the frame cannot go to an address. Never show a page any other way, never write a policy in TypeScript, and add a host only through `artifacts.page_allowed_hosts`. A view with no `widgets` is laid out by `artifacts/planner.rs`: fixed rules, or the answers of a decision model (`crates/cortex/src/decision/`, `decision.provider`, off by default) composed by the same code. A decision model only moves numbers the planner holds to thresholds; it never writes a layout, never sees rows, and a failure falls back to the rules. Add a provider as a row in `cortex::decision`, never in TypeScript. **Sharing is an owner action, never a tool.** A share link (`/a/<token>`, only the token's hash stored) and "Save as a file" give the same one file from `artifacts/document.rs`: content, the viewer script and a policy, nothing fetched afterwards. Every dead link gets the same 404. `/a/o/<id>` answers this machine only: it refuses proxy headers and a foreign `Host`, and answers nobody while the Borg can be reached from outside. The file for a page sets its base address to `about:srcdoc` so the page cannot read the link it was opened by; do not remove it. A hosted Borg serves neither route. The checks before a share (`artifacts/checks.rs`) warn; the policy holds. A link can ask for a password (a form of ours first, no content before the right one; only a stretched hash is stored). **A stranger never reaches the agent.** A link its owner made for it (`artifacts.viewer_requests_enabled`, off by default, and a decision model) takes a few words at `POST /a/<token>/plan` and answers another layout of the data the file already holds (`artifacts/requests.rs`): the decision model and the planner only, no chat model, no tool, nothing saved, a ticket from a served file, and a limit per link. Do not give that route a chat model or a tool. See `docs/views.md` |
| Subscriptions | `crates/cortex/src/subscriptions/` + `crates/gateway/src/subscriptions/` + `crates/borgd/src/subscriptions/` | Source + filter + instruction + delivery; an event wakes a tool-using turn in `subscription:{id}`. `subscription_events` **is** the queue (producers insert + `wake::poke()`, never pass the payload). Storm control is layered (in-memory gate, burst 429, dedup, storm breaker, pending cap, one digest run per subscription, hourly/daily budgets, failure breaker, `max_steps` on the root session); inside a run `subscriptions::run_refusal` blocks schedule/goal/subscribe mutations. Test events (`kind = 'test'`) run alone and never count toward limits. See `docs/subscriptions.md` |
| Database | `crates/cortex/src/db/` | libsql (NOT rusqlite/turso) at `~/.borg/borg.db`. **Cleartext at rest today** — SQLCipher lane (`open_encrypted`) exists but is **dormant** (needs a migration). Confidentiality rests on `~/.borg` 0700 perms + sandbox deny-read, not encryption. Don't describe as encrypted until `open_encrypted` ships |
| Sandboxing | `crates/sandbox/` | macOS `sandbox-exec` Seatbelt (deny-all default); Linux `bwrap` namespace |
| MCP Client | `crates/mcp/` + `crates/cortex/src/mcp_clients.rs` | Borg consumes external MCP. It also serves a fixed read-only tool set to MCP clients (`borg mcp stdio`, `POST /mcp`; `crates/gateway/src/mcp/`) — never a mutating tool. Protocol version is negotiated at `initialize` and echoed as `MCP-Protocol-Version` on every later request; a streamable-HTTP `404` (or one of two exact `400` lost-session refusals) re-handshakes and retries once rather than tearing the session down. Stdio children get `ENV_ALLOWLIST` only, credentials via `${SECRET:NAME}`. HTTPS-only. Plan-mode default-blocks MCP tools (server `readOnlyHint` NOT trusted). See `docs/mcp.md` for session/audit/limits detail |
| WASM Plugins | `crates/plugins/src/wasm.rs` | Tool-only (channels/hooks/onboarding stay native). Install gauntlet: manifest → SHA-256 pin → Ed25519 sig → static walk → HMAC seal. Runtime `wasmtime` with fuel/memory/output/wall-clock caps. No WASI/sockets/subprocesses/FS. A seal that fails to verify quarantines the plugin |
| Vitals & Posture | `crates/cortex/src/vitals/` | 5 stats from HMAC-verified events; Posture v2: Reduced ×0.85, Default ×1.00, Boosted ×1.10; replay reads chain only |
| Lifecycle Hooks | `crates/cortex/src/hooks.rs` | 9 `HookPoint` variants; compiled: Vitals/Activity/Bond/Evolution/Budget |
| LLM Resilience | `crates/cortex/src/llm/` | Credential pool (per-key cooldown via `Retry-After`, 401/403 permanent removal — but a 403 that names a region or an edge block is `AccessBlocked` (key kept, fallback tried) and one that names a reset window is a rate limit; 402 disambiguation) + `llm.fallback` chain + `llm.aux` background client. OAuth sources first-class |
| Self-Healing | `crates/cortex/src/maintenance/` | Daily 02:00 — prune logs, evict embeddings, heal stalled tasks. No LLM call. Sweep also runs `PRAGMA wal_checkpoint(TRUNCATE)` always + conditional `VACUUM` (fragmentation >15% AND `maintenance.vacuum_interval_days=7` elapsed). Mutating actions capped by `maintenance.heal_action_budget=1000` |
| Prompt Injection | various | 5 layers: input sanitization, XML trust boundaries, prompt hardening, rate limiting, secret redaction |
| Git Utilities | `crates/cortex/src/git.rs` | Every git child goes through the hardened runners (no hooks, filters, fsmonitor, credential helpers) |
| Checkpoints | `crates/cortex/src/git/checkpoints.rs` (+ `checkpoints/restore.rs`, `prune.rs`) + `crates/cortex/src/agent/checkpoint.rs` + `agent/rollback.rs` + `crates/cortex/src/db/session_snapshots.rs` | Undo points for file changes. A Borg-owned bare store at `~/.borg/checkpoints/store` — **never** the project's `.git` (no objects, refs or index entries land there). Taken once per turn, lazily, before the first tool call that can change workspace files; sub-agents never snapshot (the parent did at spawn). A snapshot that fails or times out is logged and the tool still runs; after a timeout the session stops trying for that directory, and a stopped turn does not wait for one. Nested repositories and files over 10 MiB are recorded as *uncovered*, not silently dropped. The store is control-plane data: read- and write-denied to tools, deny-read in the sandbox, left out of `borg backup`. **Restore** (`/rollback`, `Session.Rollback`) first records the files as they are, then touches only the paths that differ between that record and the target — never "make the folder look like this commit" — so ignored files, oversize files and nested repositories are out of reach by construction, and a rollback is itself undoable. The target's `.gitignore` files go back first and decide what "ignored" means, so a turn that rewrote the rules cannot expose the files they hid. `/rollback` with no number stays in the session's current directory. Looking (`/rollback list`) stages into a scratch copy of the index, never the workspace's own. It is refused while a turn or a sub-agent runs. Files only: `/undo` rewinds the conversation, `/rollback` the files. A session's folder comes from `Session.Open`: `workspace_*` (confined: ACP, `--worktree`), else `working_dir` (unconfined: `borg`/`borg ask` send the directory they ran in), else the folder a resumed web or desktop session last worked in, else the `conversation.default_folder` setting (`default_execution_context` in `crates/borgd/src/session/backend.rs`; channel, scheduled-task and heartbeat sessions take the setting only), else the daemon's own directory. `OpenResponse.working_dir` reports the folder the session really has — a session that is still live keeps its own, and a `working_dir` that is no folder on the daemon's machine falls back — so a client reads it there and never assumes its own. A folder the store calls too broad (`/`, the home directory or above, one that holds the store) gets no undo points. Pruning runs in the daily sweep (7 days since last *filed* or handed out, 20 per workspace, fewer over 500 MB) under the workspace's snapshot lock, and repacks with a one-day grace for unreachable objects — never `--prune=now`, which would race a snapshot between its objects and its ref. See `docs/undo-points.md` |
| Worktrees | `crates/cortex/src/worktree.rs` + `crates/interface/src/commands/worktree.rs` | Isolated checkouts under `~/.borg-worktrees/<repo>/<name>` — a **sibling** of the data dir, never inside it (sandbox denies writes to all of `~/.borg`, and `borg backup` tars it). **Git is the source of truth — no DB table**; "managed" is a path-prefix test. `remove` never touches the main checkout at any force level. `borg --worktree <name>` must both chdir the client *and* send the dir as the session's workspace at `Session.Open` — `borgd` is long-lived, so skipping the second half silently edits the main tree. See `docs/worktrees.md` |

## Debugging

Logs at `~/.borg/logs/`: `tui.log`, `daemon.log`/`daemon.err`, `{date}.jsonl`. Settings in `~/.borg/borg.db` settings table (inspect via `borg settings get/set/unset` — no config.toml). `RUST_LOG=debug` for module-level control.

## Adding New Things

### New Setting

1. Add Rust field + default to `crates/cortex/src/config/<section>.rs`.
2. Add line to `define_settings!` in `crates/cortex/src/config/settings_table.rs` (macro generates registry + `apply_setting()` arm + TUI popup row).

For `/settings` popup: add to `tui_settings { … }` block: `"my.setting" => "Label", Bool, "Category";`. Kinds: `Bool`, `Float`, `Uint`, `Select`.

### New Tool

Strongly prefer extending an existing tool. If you must add:
- Definition: `crates/cortex/src/tool/definitions.rs` (name in `tool/names.rs`, dispatch in `tool/mod.rs`)
- Handler: `crates/cortex/src/tool_handlers/<name>.rs`
- Group: `crates/cortex/src/tool/catalog.rs` (`tool_group()`)
- Plan mode: defaults blocked — add to allowlist in `agent.rs` if non-mutating

### New Skill

`crates/cortex/skills/<name>/SKILL.md` with YAML frontmatter (name, description, requires.bins, requires.env). Register `include_str!` in `crates/cortex/src/skills.rs`.

### New Native Channel

`crates/gateway/src/<name>/` with types/parse/api/verify modules. Register in `crates/gateway/src/server.rs` and `crates/gateway/src/channel/channel_init.rs`.
