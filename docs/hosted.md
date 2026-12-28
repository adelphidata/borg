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
  an MCP tool, or runs in the Borg's sandbox.
- **Code runs in a sandbox, not beside the key.** When the platform gives the
  Borg a sandbox, `run_shell`, `read_file`, `list_dir` and `apply_patch` run
  there, and `publish_file` hands a file from it to the person as a link, or
  links to an app running in it. See [The sandbox](#the-sandbox).
- **Its home lives on the platform.** The pod's disk is a cache. At start the
  Borg restores its latest snapshot; while it runs it uploads a new snapshot
  when its home's content has changed, and once more when it stops.

## The image

`deploy/Dockerfile` builds it. Base images are build arguments (`BUN_IMAGE`,
`RUST_IMAGE`, `RUNTIME_IMAGE`), so a platform can build on its own mirrors.
CI (`.github/workflows/hosted-image.yml`) publishes
`ghcr.io/adelphidata/borg:<commit sha>` for every commit to `main` that
changes the daemon; a platform copies it by digest into its own registry and
signs it there.

| | |
| --- | --- |
| Process | `/usr/local/bin/borgd`, as uid 65532. The same image is the sandbox under `/usr/local/bin/borg-sandboxd` |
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
| `BORG_SANDBOX_URL` | Optional. Where this Borg's sandbox answers. The token that opens it comes from the bootstrap call |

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
    "llm.base_url": "http://adelphi-gateway.adelphi-platform.svc.cluster.local:8000/v1/chat/completions",
    "gateway.public_url": "https://agent.example.com",
    "tools.policy.profile": "coding",
    "tools.policy.allow": [
      "group:memory", "group:discovery",
      "run_shell", "read_file", "list_dir", "apply_patch", "publish_file"
    ],
    "security.ask_before_changes": false,
    "ui.shell_mode_enabled": false,
    "browser.enabled": false,
    "web.enabled": false,
    "onboarded": true
  },
  "defaults": {
    "model": "claude-sonnet-5-5"
  }
}
```

The tool policy offers memory, discovery and the five sandbox tools, and
nothing else from the catalog. `security.host_commands` stays `false`: the
four file and shell tools are sent to the sandbox before that gate is asked,
and with no sandbox they are refused as before. `security.ask_before_changes`
is off because the sandbox is the boundary: a command there cannot reach the
Borg's key, its home or the network. `gateway.public_url` is the address
people reach the Borg at, and is what published links start with.

The model is a default, not a lock: the owner picks another from the
Model field, and an unset (or a reset) returns to the default. A key in
`defaults` fills its setting while that is empty. Only `model` takes a
default, and only with `provider` locked, since a model belongs to its
provider. The provider and endpoint stay locked, so every model goes
through the gateway, which decides what the owner may pick.

Every key in `settings` and `defaults` is a registry setting, and every
value passes the same validation a write does: an unknown key or a bad value
stops the start.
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
{ "kekPassphrase": "…", "restoreUrl": "https://…presigned GET…", "sandboxToken": "…" }
```

`sandboxToken` is present when the platform runs a sandbox for this Borg, and
then `BORG_SANDBOX_URL` must be set. It is kept in memory only.

`restoreUrl` is `null` before the first snapshot. The passphrase unlocks the
Borg's file KEK. The platform derives it, so it survives the pod and is never
stored beside the snapshot. If the call fails, `borgd` does not start: a Borg
that started with an empty home would overwrite its own snapshot.

`POST /v1/agents/self/snapshot`, before each upload. Its body carries two
more fields beside the token, so the platform can put an idle Borg to sleep
and wake it in time:

```json
{ "token": "…", "busy": false, "nextWakeAt": "2027-01-15T08:00:00Z" }
```

| Field | |
| --- | --- |
| `busy` | `true` while a turn runs in any session (a goal's continuations run inside the turn), a sub-agent is queued or running, or a scheduled run is in flight |
| `nextWakeAt` | The earliest time scheduled work is due, RFC 3339 UTC to the second, or `null` when nothing is scheduled. It covers active scheduled tasks (a pending retry counts instead of the next run, an armed "run now" counts as now), the heartbeat while it is on, and unpaused session heartbeats. The built-in housekeeping tasks (maintenance, memory consolidation, audits) are left out: they run when the Borg is next awake. A time already past is sent as now, and so is a schedule the Borg could not read |

The signals go with a snapshot, and a snapshot is only asked for when the
home's content changed, so the last call is the latest word: a turn that
ends writes to the home, and the next tick reports it. A platform that
ignores the two fields loses nothing. It answers:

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

## The sandbox

`borg-sandboxd` is a second process from the same image, run by the platform
in a pod of its own for each Borg. It holds nothing of the Borg's: no home, no
key, no platform token, no model access.

| | |
| --- | --- |
| Process | `/usr/local/bin/borg-sandboxd`, as uid 65532, read-only root |
| Volumes | `/workspace` (where files and commands live), `/tmp` |
| Ports | `7843` for its Borg (`BORG_SANDBOX_ADDR` to change it), `7844` for previews (`BORG_SANDBOX_PREVIEW_ADDR`) |
| Probe | `GET /healthz` |
| Environment | `BORG_SANDBOX_TOKEN_SHA384`: the hex SHA-384 of the token its Borg holds. It does not start without it. `BORG_SANDBOX_WORKSPACE` defaults to `/workspace` |
| Installed | `python3` (numpy, pandas, matplotlib, reportlab, openpyxl, python-docx, pillow, jinja2, markdown), `node`, `git`, `jq`, `zip`, `sqlite3` |

It serves `POST /v1/tool` (one tool call, name and arguments as the model
gave them), `GET /v1/file?path=` (one file, for publishing) and
`GET /v1/port/<port>` (`{"listening": true|false}`: whether something in the
sandbox accepts connections on that port), all only to
`Authorization: Bearer <token>`. The platform should give it no network
egress; the tool description tells the model that installs and downloads
fail, and what is already installed.

### Previews

On `7844` the sandbox forwards every request to `http://127.0.0.1:<port>`
inside itself, where `<port>` is the value of the `x-preview-port` request
header. That is how the person opens an app the model started there.

- HTTP/1.1, bodies streamed both ways, and `Upgrade` requests (WebSockets)
  passed through as a two-way pipe once the app answers `101`.
- Hop-by-hop headers and `x-preview-port` itself are not forwarded. The app
  sees `Host: 127.0.0.1:<port>`, since development servers refuse a host
  they do not know; the original host goes in `x-forwarded-host`.
- A port outside 1024–65535, or one of the sandbox's own two ports, is
  refused with `400`. A port nothing listens on is `502` with the body
  `Nothing is running on port N in your sandbox.`
- **No token.** The person's browser cannot hold the sandbox's token, so
  this listener asks for none. The mesh must admit only the platform's
  router to `7844`, and the router must forward a request only for a
  signed-in visitor allowed to see this Borg. Never expose the port any
  other way.

The model gets a preview link from `publish_file` with `port`: the Borg asks
the sandbox (`GET /v1/port/<port>`) whether something listens there, and only
then returns `<gateway.public_url>/preview/<owner>/<port>/`, the owner in the
same letters as a published file's link. The platform routes that path to
this Borg's sandbox on `7844` with `x-preview-port: <port>`. The sandbox
forwards the path it receives unchanged, so the path the router sends is the
one the app sees. The model is told to start the server with `run_shell`
action `start`, listening on `0.0.0.0`.

A sandbox that cannot be reached is reported to the model as a tool result,
so a conversation carries on while it starts.

## Published files

`publish_file` copies one file (25 MB at most) out of the sandbox into the
Borg's home, so it is in the next snapshot and survives the pod, and returns
`<gateway.public_url>/s/<owner>/<id>/<name>`. The id is 128 random bits.
The owner and the id are written in letters only, each byte as two of `a` to
`p` (high half first), so the owner `0a1f` is `dagbdbgg`: the link reaches
the user through the model, and a redactor between the two that takes ten
digits for a phone number would otherwise cut a hole in it. A platform that
routes by the owner segment reads it back the same way.
Published files are kept up to 500 MB together; past that the oldest are
removed, and their links stop working.

`GET /s/<owner>/<id>/<name>` is served when the owner header names the owner,
or when the platform names a signed-in visitor in `x-agent-visitor`. A
platform that sets `x-agent-visitor` must strip it from what clients send,
must never send it together with the owner header, and should forward only
`GET` and `HEAD`. A Borg that is not hosted serves these links to its own
machine only. A request that a tunnel or a reverse proxy on that machine
passes on (`X-Forwarded-For`, `X-Real-IP` or `Forwarded`) is refused: open
the link at the Borg's own address on that machine.

A published web page is served with `Content-Security-Policy: sandbox
allow-scripts …` and without `allow-same-origin`, so it runs in an origin of
its own: it cannot call `/grpc` as the person looking at it, and it cannot
read the UI's storage. `/grpc` also refuses a call the browser marks
`Origin: null` or `Sec-Fetch-Site: cross-site`, so the platform should pass
both headers through. Pages get an in-memory stand-in for `localStorage`,
`sessionStorage` and `document.cookie`, which would otherwise throw. HTML,
plain text and images (not SVG) open in the browser; every other type is a
download. A page must be one self-contained HTML file.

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
