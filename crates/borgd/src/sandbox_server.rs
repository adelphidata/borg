//! The server a Borg's sandbox runs (`borg-sandboxd`).
//!
//! It runs the file and shell tools a hosted Borg sends it
//! (`cortex::remote_sandbox`), in its own working directory, and hands back
//! files the Borg asks for. It holds nothing worth taking: no key, no
//! platform token, no model access. Its one secret is half of one, the
//! SHA-384 of the token its Borg was given, so a caller that cannot present
//! the token is refused and reading this process's environment yields
//! nothing that opens it.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cortex::config::Config;
use cortex::execution_context::ExecutionContext;
use cortex::remote_sandbox::{self, ToolReply, ToolRequest, MAX_FILE_BYTES};
use serde::Deserialize;
use sha2::{Digest, Sha384};

/// The SHA-384 of the token this sandbox answers to, as hex.
pub const TOKEN_SHA384_ENV: &str = "BORG_SANDBOX_TOKEN_SHA384";
/// The directory tools run in; [`remote_sandbox::WORKSPACE`] when unset.
pub const WORKSPACE_ENV: &str = "BORG_SANDBOX_WORKSPACE";
/// Where to listen; [`DEFAULT_ADDR`] when unset.
pub const ADDR_ENV: &str = "BORG_SANDBOX_ADDR";
/// Every interface, on the sandbox's own port.
pub const DEFAULT_ADDR: &str = "0.0.0.0:7843";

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
pub fn router(sandbox: Sandbox) -> Router {
    Router::new()
        .route("/v1/tool", post(tool))
        .route("/v1/file", get(file))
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

/// Serve `sandbox` on `addr` until the process is told to stop.
pub async fn serve(sandbox: Sandbox, addr: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("listen on {addr}"))?;
    tracing::info!(%addr, "sandbox listening");
    axum::serve(listener, router(sandbox))
        .with_graceful_shutdown(stop_signal())
        .await
        .context("serve the sandbox")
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

    #[test]
    fn a_sandbox_does_not_start_on_a_bad_digest_or_a_missing_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Sandbox::new("not-hex", dir.path().to_path_buf()).is_err());
        assert!(Sandbox::new(&"ab".repeat(32), dir.path().to_path_buf()).is_err());
        assert!(Sandbox::new(&token_digest(TOKEN), dir.path().join("missing")).is_err());
    }
}
