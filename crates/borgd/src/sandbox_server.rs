//! The server a Borg's sandbox runs (`borg-sandboxd`).
//!
//! It runs the file and shell tools a hosted Borg sends it
//! (`cortex::remote_sandbox`), in its own working directory, and hands back
//! files the Borg asks for. It holds nothing worth taking: no key, no
//! platform token, no model access. Its one secret is half of one, the
//! SHA-384 of the token its Borg was given, so a caller that cannot present
//! the token is refused and reading this process's environment yields
//! nothing that opens it.
//!
//! A second listener ([`preview_router`]) forwards requests to the apps the
//! model starts in the sandbox, so the person can open one by its preview
//! link. It takes no token: see [`preview_router`] for what guards it.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, Version};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cortex::config::Config;
use cortex::execution_context::ExecutionContext;
use cortex::remote_sandbox::{self, PortReply, ToolReply, ToolRequest, MAX_FILE_BYTES};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use sha2::{Digest, Sha384};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// The SHA-384 of the token this sandbox answers to, as hex.
pub const TOKEN_SHA384_ENV: &str = "BORG_SANDBOX_TOKEN_SHA384";
/// The directory tools run in; [`remote_sandbox::WORKSPACE`] when unset.
pub const WORKSPACE_ENV: &str = "BORG_SANDBOX_WORKSPACE";
/// Where to listen; [`DEFAULT_ADDR`] when unset.
pub const ADDR_ENV: &str = "BORG_SANDBOX_ADDR";
/// Every interface, on the sandbox's own port.
pub const DEFAULT_ADDR: &str = "0.0.0.0:7843";
/// Where previews are served; [`DEFAULT_PREVIEW_ADDR`] when unset.
pub const PREVIEW_ADDR_ENV: &str = "BORG_SANDBOX_PREVIEW_ADDR";
/// Every interface, on the preview port.
pub const DEFAULT_PREVIEW_ADDR: &str = "0.0.0.0:7844";
/// The request header that names the port in the sandbox a preview request
/// goes to. Set by the platform's router from the link's path.
pub const PREVIEW_PORT_HEADER: &str = "x-preview-port";

/// How long a port check waits for a connection. The app is on this
/// machine, so an answer takes far less unless nothing is there.
const PORT_CHECK_CONNECT: Duration = Duration::from_secs(2);

/// A patch can carry whole files; the default body limit is too small for one.
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// One sandbox: whose calls it takes and where it works.
#[derive(Clone)]
pub struct Sandbox {
    token_sha384: Arc<[u8; 48]>,
    ctx: Arc<ExecutionContext>,
    config: Arc<Config>,
}

impl Sandbox {
    /// A sandbox that answers to the token whose SHA-384 is `token_sha384`
    /// (96 hex digits) and works in `workspace`, which must exist.
    pub fn new(token_sha384: &str, workspace: PathBuf) -> Result<Self> {
        let digest = hex::decode(token_sha384.trim())
            .ok()
            .and_then(|bytes| <[u8; 48]>::try_from(bytes).ok())
            .ok_or_else(|| anyhow!("{TOKEN_SHA384_ENV} must be the 96 hex digits of a SHA-384"))?;
        if !workspace.is_dir() {
            bail!("the workspace {} is not a directory", workspace.display());
        }
        Ok(Self {
            token_sha384: Arc::new(digest),
            ctx: Arc::new(ExecutionContext::unrestricted(workspace)),
            config: Arc::new(Config::default()),
        })
    }

    /// From the process environment. A sandbox with no token digest does not
    /// start: there is no mode in which it takes anyone's calls.
    pub fn from_env() -> Result<Self> {
        let digest = std::env::var(TOKEN_SHA384_ENV)
            .with_context(|| format!("a sandbox needs {TOKEN_SHA384_ENV}"))?;
        let workspace = std::env::var_os(WORKSPACE_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(remote_sandbox::WORKSPACE));
        Self::new(&digest, workspace)
    }

    fn admits(&self, token: &str) -> bool {
        let presented = Sha384::digest(token.as_bytes());
        // Every byte is compared, so how long this takes says nothing about
        // where two digests first differ.
        presented
            .iter()
            .zip(self.token_sha384.iter())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }
}

/// The SHA-384 of `token` as hex: what a sandbox is given in place of it.
pub fn token_digest(token: &str) -> String {
    hex::encode(Sha384::digest(token.as_bytes()))
}

/// The sandbox's routes. Only the probe is open.
///
/// Also installs the process's shell-session registry, once: without it
/// `run_shell action=start` answers that sessions need the daemon, and the
/// model falls back to a plain run whose timeout kills the server it
/// started, so a preview has nothing to show.
pub fn router(sandbox: Sandbox) -> Router {
    cortex::shell_session::install_global(cortex::shell_session::ShellSessionRegistry::new());
    Router::new()
        .route("/v1/tool", post(tool))
        .route("/v1/file", get(file))
        .route("/v1/port/{port}", get(port))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(
            sandbox.clone(),
            require_token,
        ))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(sandbox)
}

async fn require_token(State(sandbox): State<Sandbox>, request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match token {
        Some(token) if sandbox.admits(token) => next.run(request).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            "this sandbox answers only to its own Borg",
        )
            .into_response(),
    }
}

async fn tool(State(sandbox): State<Sandbox>, Json(call): Json<ToolRequest>) -> Json<ToolReply> {
    let result =
        remote_sandbox::run_tool(&call.name, &call.args, &sandbox.config, &sandbox.ctx).await;
    Json(ToolReply::of(result))
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

async fn file(State(sandbox): State<Sandbox>, Query(query): Query<FileQuery>) -> Response {
    let Ok(path) = sandbox.ctx.resolve_existing_path(&query.path) else {
        return (StatusCode::NOT_FOUND, format!("no file at {}", query.path)).into_response();
    };
    let size = match tokio::fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("{} is not a file", query.path),
            )
                .into_response()
        }
        Err(_) => {
            return (StatusCode::NOT_FOUND, format!("no file at {}", query.path)).into_response()
        }
    };
    if size > MAX_FILE_BYTES as u64 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "{} is larger than {} MB",
                query.path,
                MAX_FILE_BYTES / (1024 * 1024)
            ),
        )
            .into_response();
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not read the file: {e}"),
        )
            .into_response(),
    }
}

/// Whether something accepts connections on `port` here: what the Borg
/// asks before it hands out a preview link to it.
async fn port(Path(port): Path<String>) -> Response {
    let port = match port
        .parse::<i64>()
        .map_err(|_| anyhow!("{port} is not a port"))
        .and_then(remote_sandbox::preview_port)
    {
        Ok(port) => port,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let listening = matches!(
        tokio::time::timeout(
            PORT_CHECK_CONNECT,
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        )
        .await,
        Ok(Ok(_))
    );
    Json(PortReply { listening }).into_response()
}

/// The preview listener's routes: every request goes to the app on the
/// port its [`PREVIEW_PORT_HEADER`] names, at `127.0.0.1` in this sandbox.
/// `own_ports` are the sandbox's own listeners, which a preview never
/// reaches.
///
/// There is no token here, by design: the person's browser cannot hold the
/// sandbox's token, and the link is opened by them. What guards it is the
/// network. The platform's mesh admits only its own router to this port,
/// and the router forwards a request only for a signed-in visitor allowed to
/// see this Borg. Never expose this port any other way.
pub fn preview_router(own_ports: &[u16]) -> Router {
    Router::new()
        .fallback(forward_preview)
        .with_state(Arc::<[u16]>::from(own_ports))
}

/// Headers that belong to one connection and are never forwarded
/// (RFC 9110 §7.6.1), with the ones the old `Proxy-` and `Keep-Alive` drafts
/// add.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Remove every hop-by-hop header, the ones `Connection` names included.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
}

/// The protocol a request asks to switch to, when it asks to.
fn upgrade_requested(headers: &HeaderMap) -> Option<HeaderValue> {
    let asks = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    asks.then(|| headers.get(header::UPGRADE).cloned())
        .flatten()
}

/// The port a preview request names, or why it names none we forward to.
fn preview_target(headers: &HeaderMap, own_ports: &[u16]) -> Result<u16> {
    let raw = headers
        .get(PREVIEW_PORT_HEADER)
        .ok_or_else(|| anyhow!("a preview request needs the {PREVIEW_PORT_HEADER} header"))?
        .to_str()
        .map_err(|_| anyhow!("{PREVIEW_PORT_HEADER} is not a port"))?
        .trim();
    let port = raw
        .parse::<i64>()
        .map_err(|_| anyhow!("{PREVIEW_PORT_HEADER} is not a port: {raw}"))
        .and_then(remote_sandbox::preview_port)?;
    if own_ports.contains(&port) {
        bail!("port {port} is the sandbox's own and cannot be previewed");
    }
    Ok(port)
}

fn bad_gateway(text: String) -> Response {
    (StatusCode::BAD_GATEWAY, text).into_response()
}

/// Forward one request to the app it names, and its answer back. A request
/// that asks to switch protocols (a WebSocket) and is let switch becomes a
/// two-way byte pipe between the browser and the app.
async fn forward_preview(State(own_ports): State<Arc<[u16]>>, mut request: Request) -> Response {
    let port = match preview_target(request.headers(), &own_ports) {
        Ok(port) => port,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let nothing_there = || format!("Nothing is running on port {port} in your sandbox.");
    let stream = match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Ok(stream) => stream,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            return bad_gateway(nothing_there())
        }
        Err(e) => {
            tracing::warn!(port, error = %e, "preview: could not connect to the app");
            return bad_gateway(nothing_there());
        }
    };
    let (mut sender, connection) =
        match hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(stream)).await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!(port, error = %e, "preview: the app's connection failed");
                return bad_gateway(format!("The app on port {port} did not answer."));
            }
        };
    tokio::spawn(async move {
        if let Err(e) = connection.with_upgrades().await {
            tracing::debug!(port, error = %e, "preview: connection to the app ended");
        }
    });

    let upgrade = upgrade_requested(request.headers());
    let browser_side = upgrade.is_some().then(|| hyper::upgrade::on(&mut request));
    let (mut parts, body) = request.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    parts.headers.remove(PREVIEW_PORT_HEADER);
    if let Some(protocol) = &upgrade {
        parts
            .headers
            .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        parts.headers.insert(header::UPGRADE, protocol.clone());
    }
    // The app sees itself addressed as it is on this machine: development
    // servers refuse a host they do not know. The name the browser used is
    // passed on beside it.
    if let Some(host) = parts.headers.remove(header::HOST) {
        if !parts.headers.contains_key("x-forwarded-host") {
            parts.headers.insert("x-forwarded-host", host);
        }
    }
    if let Ok(local) = HeaderValue::from_str(&format!("127.0.0.1:{port}")) {
        parts.headers.insert(header::HOST, local);
    }
    parts.uri = parts
        .uri
        .path_and_query()
        .map_or_else(|| Uri::from_static("/"), |path| Uri::from(path.clone()));
    parts.version = Version::HTTP_11;

    let mut response = match sender.send_request(Request::from_parts(parts, body)).await {
        Ok(response) => response,
        Err(e) => {
            tracing::warn!(port, error = %e, "preview: the app did not answer");
            return bad_gateway(format!("The app on port {port} did not answer."));
        }
    };

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let (Some(browser_side), Some(protocol)) = (browser_side, upgrade) else {
            return bad_gateway(format!(
                "The app on port {port} switched protocols without being asked."
            ));
        };
        let app_side = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            match tokio::try_join!(browser_side, app_side) {
                Ok((browser, app)) => {
                    let (mut browser, mut app) = (TokioIo::new(browser), TokioIo::new(app));
                    if let Err(e) = tokio::io::copy_bidirectional(&mut browser, &mut app).await {
                        tracing::debug!(port, error = %e, "preview: upgraded connection ended");
                    }
                }
                Err(e) => tracing::debug!(port, error = %e, "preview: upgrade did not complete"),
            }
        });
        let (mut parts, _) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers);
        parts
            .headers
            .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        parts.headers.insert(header::UPGRADE, protocol);
        return Response::from_parts(parts, Body::empty());
    }

    let (mut parts, body) = response.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    Response::from_parts(parts, Body::new(body))
}

/// Serve `sandbox` on `addr` and previews on `preview_addr`, until the
/// process is told to stop. Either listener failing stops both, so the
/// platform restarts a sandbox that has lost one.
pub async fn serve(sandbox: Sandbox, addr: &str, preview_addr: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("listen on {addr}"))?;
    let previews = tokio::net::TcpListener::bind(preview_addr)
        .await
        .with_context(|| format!("listen on {preview_addr}"))?;
    let own_ports = [listener.local_addr()?.port(), previews.local_addr()?.port()];
    tracing::info!(%addr, %preview_addr, "sandbox listening");

    let stop = CancellationToken::new();
    let stopper = stop.clone();
    tokio::spawn(async move {
        stop_signal().await;
        stopper.cancel();
    });
    tokio::try_join!(
        async {
            axum::serve(listener, router(sandbox))
                .with_graceful_shutdown(stop.clone().cancelled_owned())
                .await
                .context("serve the sandbox")
        },
        async {
            axum::serve(previews, preview_router(&own_ports))
                .with_graceful_shutdown(stop.clone().cancelled_owned())
                .await
                .context("serve previews")
        },
    )?;
    Ok(())
}

/// Resolves when the process is asked to stop: an interrupt, or the
/// terminate a pod is sent when it is deleted.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex::remote_sandbox::RemoteSandbox;
    use cortex::types::ToolOutput;
    use serde_json::json;

    const TOKEN: &str = "the-borgs-token";

    /// A sandbox on a real port, and the directory it works in.
    async fn started() -> (String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(&token_digest(TOKEN), dir.path().to_path_buf()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(sandbox)).await });
        (url, dir)
    }

    fn text(output: ToolOutput) -> String {
        output.text().to_owned()
    }

    #[tokio::test]
    async fn a_borg_writes_runs_reads_and_takes_a_file_out_of_its_sandbox() {
        let (url, dir) = started().await;
        let borg = RemoteSandbox::new(&url, TOKEN).unwrap();

        let patch =
            "*** Begin Patch\n*** Add File: add.sh\n+echo $((40 + 2)) > answer.txt\n*** End Patch";
        borg.call_tool("apply_patch", &json!({ "patch": patch }))
            .await
            .unwrap();
        assert!(
            dir.path().join("add.sh").is_file(),
            "the patch landed in the sandbox"
        );

        borg.call_tool("run_shell", &json!({ "command": "sh add.sh" }))
            .await
            .unwrap();
        let read = text(
            borg.call_tool("read_file", &json!({ "path": "answer.txt" }))
                .await
                .unwrap(),
        );
        assert!(read.contains("42"), "{read}");
        let listed = text(borg.call_tool("list_dir", &json!({})).await.unwrap());
        assert!(listed.contains("answer.txt"), "{listed}");

        assert_eq!(borg.read_file("answer.txt").await.unwrap(), b"42\n");
        let missing = borg.read_file("nope.txt").await.unwrap_err().to_string();
        assert!(missing.contains("no file at nope.txt"), "{missing}");
    }

    #[tokio::test]
    async fn a_server_started_in_the_sandbox_keeps_running_after_the_call() {
        let (url, _dir) = started().await;
        let borg = RemoteSandbox::new(&url, TOKEN).unwrap();
        let port = {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            free.local_addr().unwrap().port()
        };
        let command = format!("python3 -m http.server {port} --bind 127.0.0.1");
        let reply = text(
            borg.call_tool(
                "run_shell",
                &json!({ "action": "start", "command": command, "timeout_ms": 1000 }),
            )
            .await
            .unwrap(),
        );
        assert!(reply.starts_with("Started shell session"), "{reply}");

        // Past the call's timeout, the server still answers.
        let mut listening = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if borg.is_listening(port).await.unwrap() {
                listening = true;
                break;
            }
        }
        assert!(listening, "the started server never listened on {port}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(borg.is_listening(port).await.unwrap(), "the server stopped");

        let id = reply
            .split_whitespace()
            .nth(3)
            .unwrap()
            .trim_end_matches('.');
        borg.call_tool("run_shell", &json!({ "action": "kill", "session_id": id }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_caller_without_the_token_gets_nothing() {
        let (url, dir) = started().await;
        std::fs::write(dir.path().join("secret.txt"), "x").unwrap();

        let stranger = RemoteSandbox::new(&url, "some-other-token").unwrap();
        let refused = stranger
            .call_tool("run_shell", &json!({ "command": "touch pwned" }))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("401"), "{refused}");
        assert!(
            !dir.path().join("pwned").exists(),
            "a refused call must not run"
        );
        assert!(stranger.read_file("secret.txt").await.is_err());

        let bare = reqwest::Client::new();
        let no_header = bare
            .post(format!("{url}/v1/tool"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(no_header.status(), StatusCode::UNAUTHORIZED);
        // The digest the sandbox holds is not the token.
        let digest_as_token = bare
            .get(format!("{url}/v1/file?path=secret.txt"))
            .bearer_auth(token_digest(TOKEN))
            .send()
            .await
            .unwrap();
        assert_eq!(digest_as_token.status(), StatusCode::UNAUTHORIZED);
        let probe = bare.get(format!("{url}/healthz")).send().await.unwrap();
        assert_eq!(probe.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_tool_that_is_not_the_sandboxes_is_refused_by_it() {
        let (url, _dir) = started().await;
        let borg = RemoteSandbox::new(&url, TOKEN).unwrap();
        let refused = borg
            .call_tool("write_memory", &json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("does not run in a sandbox"), "{refused}");
    }

    #[tokio::test]
    async fn a_file_over_the_limit_or_a_directory_is_not_handed_out() {
        let (url, dir) = started().await;
        let borg = RemoteSandbox::new(&url, TOKEN).unwrap();
        let big = std::fs::File::create(dir.path().join("big.bin")).unwrap();
        big.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();

        let too_big = borg.read_file("big.bin").await.unwrap_err().to_string();
        assert!(too_big.contains("larger than 25 MB"), "{too_big}");
        let folder = borg.read_file("folder").await.unwrap_err().to_string();
        assert!(folder.contains("is not a file"), "{folder}");
    }

    /// A port nothing listens on: bound, then let go.
    async fn free_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn the_sandbox_says_whether_a_port_has_a_server_on_it() {
        let (url, _dir) = started().await;
        let borg = RemoteSandbox::new(&url, TOKEN).unwrap();
        let app = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = app.local_addr().unwrap().port();
        assert!(borg.is_listening(open).await.unwrap());
        assert!(!borg.is_listening(free_port().await).await.unwrap());

        let reserved = borg.is_listening(7843).await.unwrap_err().to_string();
        assert!(reserved.contains("cannot be previewed"), "{reserved}");
        let stranger = RemoteSandbox::new(&url, "some-other-token").unwrap();
        let refused = stranger.is_listening(open).await.unwrap_err().to_string();
        assert!(refused.contains("only to its own Borg"), "{refused}");
    }

    /// A preview listener on a real port, never forwarding to `own`.
    async fn previews(own: &[u16]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut own = own.to_vec();
        own.push(addr.port());
        tokio::spawn(async move { axum::serve(listener, preview_router(&own)).await });
        format!("http://{addr}")
    }

    /// An app on a real port: it says what it was sent, and echoes a body.
    async fn app() -> u16 {
        use axum::routing::any;
        async fn describe(request: Request) -> Response {
            let seen = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-")
                    .to_owned()
            };
            let text = format!(
                "{} {} host={} forwarded={} port-header={} te={} keep={}",
                request.method(),
                request.uri(),
                seen("host"),
                seen("x-forwarded-host"),
                seen(PREVIEW_PORT_HEADER),
                seen("te"),
                seen("keep-alive"),
            );
            (StatusCode::CREATED, [("x-app", "yes")], text).into_response()
        }
        async fn echo(body: Body) -> Body {
            body
        }
        let router = Router::new()
            .route("/echo", post(echo))
            .fallback(any(describe));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });
        port
    }

    #[tokio::test]
    async fn a_preview_request_reaches_the_app_on_the_port_it_names() {
        let proxy = previews(&[]).await;
        let port = app().await;
        let http = reqwest::Client::new();

        let got = http
            .get(format!("{proxy}/a/page?x=1"))
            .header(PREVIEW_PORT_HEADER, port.to_string())
            .header("te", "trailers")
            .header("keep-alive", "timeout=5")
            .send()
            .await
            .unwrap();
        assert_eq!(got.status(), StatusCode::CREATED);
        assert_eq!(got.headers()["x-app"], "yes");
        let text = got.text().await.unwrap();
        assert!(text.starts_with("GET /a/page?x=1 "), "{text}");
        assert!(text.contains(&format!("host=127.0.0.1:{port}")), "{text}");
        let proxy_host = proxy.trim_start_matches("http://");
        assert!(text.contains(&format!("forwarded={proxy_host}")), "{text}");
        // Neither the routing header nor a hop-by-hop one reaches the app.
        assert!(text.contains("port-header=- te=- keep=-"), "{text}");

        // A body larger than any single read streams through both ways.
        const CHUNK: usize = 64 * 1024;
        const CHUNKS: usize = 48;
        let echoed = http
            .post(format!("{proxy}/echo"))
            .header(PREVIEW_PORT_HEADER, port.to_string())
            .body(reqwest::Body::wrap_stream(futures::stream::iter(
                (0..CHUNKS).map(|_| Ok::<_, std::io::Error>(vec![b'x'; CHUNK])),
            )))
            .send()
            .await
            .unwrap();
        assert_eq!(echoed.status(), StatusCode::OK);
        let back = echoed.bytes().await.unwrap();
        assert_eq!(back.len(), CHUNK * CHUNKS);
        assert!(back.iter().all(|&b| b == b'x'));
    }

    #[tokio::test]
    async fn a_preview_upgrade_becomes_a_pipe_between_browser_and_app() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // An app that switches to an echo protocol and echoes until closed,
        // after telling what headers its upgrade request carried.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (head_tx, head_rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            let _ = head_tx.send(String::from_utf8_lossy(&head).to_lowercase());
            socket
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: echo\r\n\r\n")
                .await
                .unwrap();
            let mut buf = [0u8; 64];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                socket.write_all(&buf[..n]).await.unwrap();
            }
        });

        let proxy = previews(&[]).await;
        let mut browser = TcpStream::connect(proxy.trim_start_matches("http://"))
            .await
            .unwrap();
        browser
            .write_all(
                format!(
                    "GET /socket HTTP/1.1\r\nhost: preview\r\nconnection: Upgrade\r\nupgrade: echo\r\n{PREVIEW_PORT_HEADER}: {port}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            browser.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).to_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(head.contains("upgrade: echo"), "{head}");

        let sent = head_rx.await.unwrap();
        assert!(sent.contains("upgrade: echo"), "{sent}");
        assert!(sent.contains("connection: upgrade"), "{sent}");
        assert!(!sent.contains(PREVIEW_PORT_HEADER), "{sent}");

        for message in ["ping", "and again"] {
            browser.write_all(message.as_bytes()).await.unwrap();
            let mut back = vec![0u8; message.len()];
            tokio::time::timeout(Duration::from_secs(5), browser.read_exact(&mut back))
                .await
                .expect("the echo comes back")
                .unwrap();
            assert_eq!(back, message.as_bytes());
        }
    }

    #[tokio::test]
    async fn a_preview_with_no_usable_port_is_refused_and_one_with_no_app_is_a_bad_gateway() {
        let own = free_port().await;
        let proxy = previews(&[own]).await;
        let http = reqwest::Client::new();
        let status = |port: Option<String>| {
            let http = http.clone();
            let proxy = proxy.clone();
            async move {
                let mut request = http.get(format!("{proxy}/"));
                if let Some(port) = port {
                    request = request.header(PREVIEW_PORT_HEADER, port);
                }
                let response = request.send().await.unwrap();
                (response.status(), response.text().await.unwrap())
            }
        };

        let proxy_port: String = proxy.rsplit(':').next().unwrap().to_owned();
        for bad in [
            None,
            Some("eighty".to_owned()),
            Some("80".to_owned()),
            Some("70000".to_owned()),
            Some("7843".to_owned()),
            Some("7844".to_owned()),
            Some(own.to_string()),
            Some(proxy_port),
        ] {
            let (code, text) = status(bad.clone()).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{bad:?}: {text}");
        }

        let empty = free_port().await;
        let (code, text) = status(Some(empty.to_string())).await;
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert_eq!(
            text,
            format!("Nothing is running on port {empty} in your sandbox.")
        );
    }

    #[test]
    fn a_sandbox_does_not_start_on_a_bad_digest_or_a_missing_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Sandbox::new("not-hex", dir.path().to_path_buf()).is_err());
        assert!(Sandbox::new(&"ab".repeat(32), dir.path().to_path_buf()).is_err());
        assert!(Sandbox::new(&token_digest(TOKEN), dir.path().join("missing")).is_err());
    }
}
