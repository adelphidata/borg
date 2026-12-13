# Hosted Borg

A hosted Borg is one an organization runs for one person on its own
infrastructure. The person opens a URL, signs in with the organization's
single sign-on and lands in their own Borg. They have no terminal and no
desktop app, and nothing is installed. This page is the contract between
`borgd` and the platform that runs it.

## Shape

- **One `borgd` per person.** Borg is single-user by design: one database, one
  memory, one set of settings. A hosted Borg is the same daemon, run for one
  owner.
- **Reached only through its web UI.** The gateway serves `/ui`, `/grpc`,
  `/healthz` and `/readyz`, and nothing else: no `/internal` control routes,
  no webhooks, no OpenAI-compatible or MCP endpoints.
- **Behind the organization's sign-in.** The platform authenticates the person
  and forwards each request with a header naming them. `borgd` serves a request
  only when that header names its owner. The SPA asks for no token.
- **Locked where the organization decides.** Managed settings override the
  database, and a write that would change one is refused. The owner changes
  only their own preferences (conversation, profile, model choice, thinking,
  proactive check-ins); every other setting is refused to them as if it were
  managed, so a setting the managed config forgets is still closed.
- **No processes on the host.** `security.host_commands=false` refuses
  `run_shell`, the `!` shell mode, scheduled `command` tasks, every
  `pre_run_command`, goal gates, agent-written scripts, `hooks.json` hooks and
  stdio MCP servers. Every action goes through the organization's gateway as
  an MCP tool.
- **Its home lives on the platform.** The pod's disk is a cache. At start the
  Borg restores its latest snapshot; while it runs it uploads a new snapshot
  when its home's content has changed, and once more when it stops.

## The image

`deploy/Dockerfile` builds it. Base images are build arguments (`BUN_IMAGE`,
`RUST_IMAGE`, `RUNTIME_IMAGE`), so a platform can build on its own mirrors.
CI (`.github/workflows/hosted-image.yml`) publishes
`ghcr.io/adelphidata/borg-hosted:<commit sha>` for every commit to `main` that
changes the daemon; a platform copies it by digest into its own registry and
signs it there.

| | |
| --- | --- |
| Process | `/usr/local/bin/borgd`, as uid 65532 |
| Root filesystem | read-only |
| Volumes | `/data` (the home is `/data/home`), `/tmp` |
| Port | `7842`, plain HTTP inside the pod; the mesh carries TLS |
| Probes | `GET /healthz` (alive), `GET /readyz` (database open and a provider configured) |
| Stop | `SIGTERM`: the daemon drains turns for up to 35 s, then takes a final snapshot for up to 60 s. Give the pod a termination grace of at least 100 s |

## Configuration

Two environment variables, and no secret in either:

| Variable | |
| --- | --- |
| `BORG_MANAGED_CONFIG` | Path to the managed config, one file shared by every hosted Borg of a class |
| `BORG_HOSTED_OWNER` | The owner's identity: the value the platform puts in the owner header |

The managed config:

```json
{
  "version": 1,
  "hosted": {
    "owner_header": "x-borg-owner",
    "platform": {
      "url": "http://adelphi-control.adelphi-platform.svc.cluster.local:8001",
      "token_file": "/var/run/secrets/adelphi/token",
      "snapshot_interval_secs": 60
    }
  },
  "settings": {
    "security.host_commands": false,
    "security.kek_backend": "file",
    "gateway.host": "0.0.0.0",
    "gateway.port": 7842,
    "provider": "custom",
    "model": "claude-sonnet-5-5",
    "llm.base_url": "http://adelphi-gateway.adelphi-platform.svc.cluster.local:8000/v1/chat/completions",
    "tools.policy.profile": "minimal",
    "ui.shell_mode_enabled": false,
    "browser.enabled": false,
    "web.enabled": false,
    "onboarded": true
  }
}
```

Every key in `settings` is a registry setting, and every value passes the
same validation a write does: an unknown key or a bad value stops the start.
A named file that is missing or unreadable is an error, never a silent
fallback to an unmanaged Borg.

## The platform API

`borgd` calls two endpoints on `hosted.platform.url`, each a `POST` whose
JSON body is `{"token": "…"}`: the pod's projected ServiceAccount token, which
the platform reviews to learn which agent is calling. It is evidence, not a
session credential, so it is never sent as an `Authorization` header. The
token file is read again for every call, because the kubelet rotates it.

`POST /v1/agents/self/bootstrap`, once at start, before the database is opened:

```json
{ "kekPassphrase": "…", "restoreUrl": "https://…presigned GET…" }
```

`restoreUrl` is `null` before the first snapshot. The passphrase unlocks the
Borg's file KEK. The platform derives it, so it survives the pod and is never
stored beside the snapshot. If the call fails, `borgd` does not start: a Borg
that started with an empty home would overwrite its own snapshot.

`POST /v1/agents/self/snapshot`, before each upload:

```json
{ "uploadUrl": "https://…presigned PUT…" }
```

A daemon that wrote nothing since its last snapshot uploads nothing when it
stops, so a pod that failed to start cannot replace a good snapshot.

A snapshot whose content matches the last one uploaded is not sent either.
Content means every file's path and bytes, without archive timestamps and
without the daemon lock's liveness stamp, which a running daemon rewrites
every minute (`cortex::backup::content_fingerprint`). So an idle agent costs
the store nothing.

The snapshot is the same archive `borg backup create` writes, and
`borg backup verify` checks it. It moves straight between the pod and the
object store, so the Borg holds no store credential.

## The browser surface

Only the methods in `HOSTED_ALLOWED` (`crates/borgd/src/grpc_web.rs`) are
served, and anything else is refused with `PERMISSION_DENIED`. That covers
the shell, the host's files, the daemon's own shutdown, credentials and API
keys, MCP servers, plugins, webhooks, client tokens, tunnels, device handoff,
the local browser and recording. A test fails until every RPC in the protos is
placed in `HOSTED_ALLOWED` or `HOSTED_REFUSED`, so a new RPC is never
reachable on a hosted Borg by default.

## Running one locally

```bash
just web-build && cargo build --bin borgd
BORG_HOME=~/.borg-hosted \
BORG_MANAGED_CONFIG=managed.json \
BORG_HOSTED_OWNER=alice@example.com \
borgd
# every request needs the owner header
curl -H 'x-borg-owner: alice@example.com' http://127.0.0.1:7842/ui/
```

Leave `hosted.platform` out to keep the home on local disk. With it set, the
platform must also answer the two endpoints above.
