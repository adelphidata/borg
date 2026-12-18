//! A sandbox on another machine that runs this Borg's file and shell tools.
//!
//! A Borg an organization hosts keeps `security.host_commands` off: its own
//! pod holds the owner's key and the platform's token, and nothing the model
//! writes may run beside them. When the platform also gives the Borg a
//! sandbox (`BORG_SANDBOX_URL`), the four tools that read, write and run
//! things are sent there whole, name and arguments, and run by the same
//! handlers against the sandbox's own disk. The sandbox holds no credential
//! and what comes back from it is tool output like any other: untrusted.
//!
//! Both halves are here. [`RemoteSandbox`] is the Borg's side, and
//! [`run_tool`] is what the sandbox's server calls.

use std::sync::{Arc, Once, RwLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::execution_context::ExecutionContext;
use crate::tool::names as tn;
use crate::types::{ContentPart, MediaData, ToolOutput};

/// Where this Borg's sandbox answers, set by whatever runs the Borg.
pub const URL_ENV: &str = "BORG_SANDBOX_URL";
/// The sandbox's bearer token, for a Borg that is not given one at start by
/// its platform.
pub const TOKEN_ENV: &str = "BORG_SANDBOX_TOKEN";

/// The directory a sandbox works in.
pub const WORKSPACE: &str = "/workspace";

/// The most one file may weigh when it is taken out of the sandbox.
pub const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

/// The port a sandbox takes its Borg's tool calls on.
pub const SANDBOX_PORT: u16 = 7843;
/// The port a sandbox serves previews of the apps running in it on.
pub const PREVIEW_PORT: u16 = 7844;
/// The lowest port a preview may name. Below it are the ports a process
/// without privileges cannot listen on, so nothing the model starts is there.
pub const MIN_PREVIEW_PORT: u16 = 1024;

/// `port` as a port an app in the sandbox may be previewed on: one from
/// [`MIN_PREVIEW_PORT`] up, and neither of the sandbox's own.
pub fn preview_port(port: i64) -> Result<u16> {
    let refused = || {
        anyhow!(
            "port {port} cannot be previewed: use a port from {MIN_PREVIEW_PORT} to 65535 other than {SANDBOX_PORT} and {PREVIEW_PORT}"
        )
    };
    let port = u16::try_from(port).map_err(|_| refused())?;
    if port < MIN_PREVIEW_PORT || port == SANDBOX_PORT || port == PREVIEW_PORT {
        return Err(refused());
    }
    Ok(port)
}

/// What the sandbox answers about a port (`GET /v1/port/<port>`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortReply {
    /// Whether something in the sandbox accepts connections on it.
    pub listening: bool,
}

/// A command may run for minutes; the connection must not give up first.
const CALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How much longer than the time a call asks for its connection is kept, so
/// the sandbox's own timeout is the one that answers.
const CALL_MARGIN: Duration = Duration::from_secs(60);

/// What the model is told when the sandbox could not be connected to, so it
/// can say so or try again instead of inventing a result.
const UNREACHABLE: &str = "Error: the sandbox is not reachable right now (it may still be starting). Nothing ran. Try again in a few seconds.";
/// What the model is told when a call was sent and no answer came back. The
/// call may have had its effect, so it must not be told that nothing ran.
const NO_ANSWER: &str = "Error: the sandbox stopped answering before this call finished. It may have run in part or in full, and may still be running. Check what is in the workspace before running it again.";

/// How long a call's connection is kept: [`CALL_TIMEOUT`], or longer when
/// the call itself asks for more time than that.
fn call_budget(args: &Value) -> Duration {
    let asked = args.get("timeout_ms").and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_str()?.trim().parse().ok())
    });
    asked.map_or(CALL_TIMEOUT, |ms| {
        CALL_TIMEOUT.max(Duration::from_millis(ms).saturating_add(CALL_MARGIN))
    })
}

/// One tool call, as the Borg sends it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRequest {
    pub name: String,
    pub args: Value,
}

/// What the sandbox answers: the tool's output, or the error its handler
/// returned.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolReply {
    #[serde(default)]
    pub text: String,
    /// Images a tool rendered (`read_file` on a picture).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<MediaData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ToolReply {
    /// The reply that carries `result` across.
    pub fn of(result: Result<ToolOutput>) -> Self {
        match result {
            Ok(ToolOutput::Text(text)) => Self {
                text,
                ..Self::default()
            },
            Ok(ToolOutput::Multimodal { text, parts }) => Self {
                text,
                images: parts
                    .into_iter()
                    .filter_map(|part| match part {
                        ContentPart::ImageBase64 { media } => Some(media),
                        _ => None,
                    })
                    .collect(),
                error: None,
            },
            Err(e) => Self {
                error: Some(format!("{e:#}")),
                ..Self::default()
            },
        }
    }

    fn into_output(self) -> Result<ToolOutput> {
        if let Some(error) = self.error {
            return Err(anyhow!(error));
        }
        if self.images.is_empty() {
            return Ok(ToolOutput::Text(self.text));
        }
        Ok(ToolOutput::Multimodal {
            text: self.text,
            parts: self
                .images
                .into_iter()
                .map(|media| ContentPart::ImageBase64 { media })
                .collect(),
        })
    }
}

/// Whether a call to `name` belongs in the sandbox. A patch aimed at the
/// Borg's own skills or channels stays with the Borg.
pub fn forwards(name: &str, args: &Value) -> bool {
    match name {
        tn::RUN_SHELL | tn::READ_FILE | tn::LIST_DIR => true,
        tn::APPLY_PATCH => matches!(
            args.get("target").and_then(Value::as_str),
            None | Some("cwd")
        ),
        _ => false,
    }
}

/// This Borg's sandbox.
#[derive(Debug, Clone)]
pub struct RemoteSandbox {
    url: String,
    token: String,
    http: reqwest::Client,
}

impl RemoteSandbox {
    pub fn new(url: &str, token: &str) -> Result<Self> {
        let url = url.trim().trim_end_matches('/').to_owned();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(anyhow!("the sandbox address must be an http(s) URL"));
        }
        if token.trim().is_empty() {
            return Err(anyhow!("the sandbox needs a token"));
        }
        // The shared client, for its connect ceiling; each tool call sets
        // its own longer budget.
        let http = crate::http::shared().clone();
        Ok(Self {
            url,
            token: token.trim().to_owned(),
            http,
        })
    }

    /// Run one tool in the sandbox. A sandbox that cannot be reached, or
    /// that stops answering, is an answer the model can act on, not a failed
    /// turn.
    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        let request = ToolRequest {
            name: name.to_owned(),
            args: args.clone(),
        };
        let sent = self
            .http
            .post(format!("{}/v1/tool", self.url))
            .bearer_auth(&self.token)
            .timeout(call_budget(args))
            .json(&request)
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(e) => {
                tracing::warn!(error = %e, "the sandbox did not answer");
                // Only a call that never connected is known not to have run.
                let told = if e.is_connect() {
                    UNREACHABLE
                } else {
                    NO_ANSWER
                };
                return Ok(ToolOutput::Text(told.to_owned()));
            }
        };
        let status = response.status();
        if !status.is_success() {
            tracing::warn!(%status, "the sandbox refused a tool call");
            return Err(anyhow!("the sandbox refused the call ({status})"));
        }
        match response.json::<ToolReply>().await {
            Ok(reply) => reply.into_output(),
            // The call was accepted and its answer was cut off.
            Err(e) => {
                tracing::warn!(error = %e, "the sandbox's answer did not arrive whole");
                Ok(ToolOutput::Text(NO_ANSWER.to_owned()))
            }
        }
    }

    /// The bytes of one file in the sandbox, refused past [`MAX_FILE_BYTES`].
    pub async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let response = self
            .http
            .get(format!("{}/v1/file", self.url))
            .query(&[("path", path)])
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| anyhow!("the sandbox is not reachable: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            let detail = detail.trim();
            return Err(if detail.is_empty() {
                anyhow!("the sandbox refused the file ({status})")
            } else {
                anyhow!("{detail}")
            });
        }
        let bytes = response.bytes().await?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(anyhow!(
                "the file is larger than {} MB",
                MAX_FILE_BYTES / (1024 * 1024)
            ));
        }
        Ok(bytes.to_vec())
    }

    /// Whether something in the sandbox accepts connections on `port`.
    pub async fn is_listening(&self, port: u16) -> Result<bool> {
        let response = self
            .http
            .get(format!("{}/v1/port/{port}", self.url))
            .bearer_auth(&self.token)
            .timeout(PORT_CHECK_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "the sandbox did not answer a port check");
                anyhow!("the sandbox is not reachable right now (it may still be starting); try again in a few seconds")
            })?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            let detail = detail.trim();
            return Err(if detail.is_empty() {
                anyhow!("the sandbox refused the port check ({status})")
            } else {
                anyhow!("{detail}")
            });
        }
        let reply: PortReply = response
            .json()
            .await
            .map_err(|e| anyhow!("the sandbox's answer to a port check was unreadable: {e}"))?;
        Ok(reply.listening)
    }
}

/// How long a port check may take. The sandbox answers it from one local
/// connect, so anything longer is a sandbox in trouble.
const PORT_CHECK_TIMEOUT: Duration = Duration::from_secs(15);

static CURRENT: RwLock<Option<Arc<RemoteSandbox>>> = RwLock::new(None);
static FROM_ENV: Once = Once::new();

/// Name this process's sandbox, or with `None` take it away. A hosted Borg
/// does this once at start, with the token its platform released to it.
pub fn install(sandbox: Option<RemoteSandbox>) {
    FROM_ENV.call_once(|| {});
    if let Ok(mut current) = CURRENT.write() {
        *current = sandbox.map(Arc::new);
    }
}

/// This process's sandbox, if it has one.
pub fn current() -> Option<Arc<RemoteSandbox>> {
    FROM_ENV.call_once(|| {
        let (Ok(url), Ok(token)) = (std::env::var(URL_ENV), std::env::var(TOKEN_ENV)) else {
            return;
        };
        match RemoteSandbox::new(&url, &token) {
            Ok(sandbox) => {
                if let Ok(mut current) = CURRENT.write() {
                    *current = Some(Arc::new(sandbox));
                }
            }
            Err(e) => tracing::error!(error = %e, "{URL_ENV} is set but unusable; no sandbox"),
        }
    });
    CURRENT.read().ok().and_then(|current| current.clone())
}

/// The sandbox's side: run one forwarded tool against `ctx`, with the same
/// handlers a Borg uses on its own machine. Anything but the four forwarded
/// tools is refused.
pub async fn run_tool(
    name: &str,
    args: &Value,
    config: &Config,
    ctx: &ExecutionContext,
) -> Result<ToolOutput> {
    if !forwards(name, args) {
        return Err(anyhow!("`{name}` does not run in a sandbox"));
    }
    let tool = match crate::tool::coerce::parse_with_coercion(name, args.clone()) {
        Ok(tool) => tool,
        Err(crate::tool::ToolParseError::InvalidArgs { tool, source }) => {
            return Ok(ToolOutput::Text(format!(
                "Error: Invalid arguments for tool '{tool}': {source}"
            )));
        }
        Err(e) => return Err(anyhow!("{e}")),
    };
    match &tool {
        crate::tool::Tool::ReadFile(args) => {
            crate::tool::read_file::handle_with_context(args, config, ctx)
        }
        crate::tool::Tool::ListDir(args) => {
            crate::tool::list_dir::handle_with_context(args, config, ctx).map(ToolOutput::Text)
        }
        crate::tool::Tool::ApplyPatch(args) => {
            crate::tool::apply_patch::handle_apply_patch_with_context(args, config, ctx)
                .await
                .map(ToolOutput::Text)
        }
        crate::tool::Tool::RunShell(_) => {
            // Nobody is watching a sandbox's live output yet: the result is
            // the whole of it. The channel only keeps the handler's sends
            // from failing.
            let (events, mut drain) = tokio::sync::mpsc::channel(64);
            let drained = tokio::spawn(async move { while drain.recv().await.is_some() {} });
            // The call as sent, not as parsed: the parsed form keeps only a
            // command, and `action` (start, poll, kill) and `session_id`
            // would be lost, so a server meant to keep running would run as
            // a command that times out.
            let out = crate::tool_handlers::handle_run_shell_with_context(
                args,
                config,
                &crate::policy::ExecutionPolicy::default(),
                &events,
                "sandbox",
                None,
                ctx,
            )
            .await
            .map(ToolOutput::Text);
            drop(events);
            let _ = drained.await;
            out
        }
        _ => Err(anyhow!("`{name}` does not run in a sandbox")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_file_and_shell_tools_go_to_the_sandbox() {
        for name in [tn::RUN_SHELL, tn::READ_FILE, tn::LIST_DIR, tn::APPLY_PATCH] {
            assert!(forwards(name, &json!({})), "{name}");
        }
        for name in [
            tn::WRITE_MEMORY,
            tn::WEB_FETCH,
            tn::SCHEDULE,
            "mcp_anything",
        ] {
            assert!(!forwards(name, &json!({})), "{name}");
        }
    }

    #[test]
    fn a_patch_for_the_borgs_own_skills_stays_with_the_borg() {
        assert!(forwards(
            tn::APPLY_PATCH,
            &json!({"patch": "x", "target": "cwd"})
        ));
        assert!(!forwards(
            tn::APPLY_PATCH,
            &json!({"patch": "x", "target": "skills"})
        ));
        assert!(!forwards(
            tn::APPLY_PATCH,
            &json!({"patch": "x", "target": "channels"})
        ));
    }

    #[test]
    fn a_reply_carries_text_images_and_errors_across() {
        let text = ToolReply::of(Ok(ToolOutput::Text("hi".into())));
        assert_eq!(text.clone().into_output().unwrap().text(), "hi");
        assert_eq!(serde_json::to_value(&text).unwrap(), json!({"text": "hi"}));

        let media = MediaData {
            mime_type: "image/png".into(),
            data: "AAAA".into(),
            filename: None,
        };
        let picture = ToolReply::of(Ok(ToolOutput::Multimodal {
            text: "a picture".into(),
            parts: vec![ContentPart::ImageBase64 {
                media: media.clone(),
            }],
        }));
        match picture.into_output().unwrap() {
            ToolOutput::Multimodal { text, parts } => {
                assert_eq!(text, "a picture");
                assert_eq!(parts, vec![ContentPart::ImageBase64 { media }]);
            }
            other => panic!("expected a picture, got {other:?}"),
        }

        let failed = ToolReply::of(Err(anyhow!("no such file")));
        assert_eq!(
            failed.into_output().unwrap_err().to_string(),
            "no such file"
        );
    }

    #[test]
    fn a_call_that_asks_for_more_time_keeps_its_connection_longer() {
        assert_eq!(call_budget(&json!({"command": "ls"})), CALL_TIMEOUT);
        assert_eq!(call_budget(&json!({"timeout_ms": 1000})), CALL_TIMEOUT);
        let hour = 60 * 60 * 1000;
        let asked = Duration::from_millis(hour) + CALL_MARGIN;
        assert_eq!(call_budget(&json!({"timeout_ms": hour})), asked);
        assert_eq!(call_budget(&json!({"timeout_ms": hour.to_string()})), asked);
        assert!(call_budget(&json!({"timeout_ms": u64::MAX})) > asked);
    }

    #[tokio::test]
    async fn only_a_call_that_never_connected_is_said_not_to_have_run() {
        let text = |output| match output {
            ToolOutput::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        };
        // A port nothing listens on: the call never left.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nowhere = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let sandbox = RemoteSandbox::new(&nowhere, "t").unwrap();
        let refused = sandbox.call_tool(tn::RUN_SHELL, &json!({})).await.unwrap();
        assert_eq!(text(refused), UNREACHABLE);

        // A sandbox that takes the call and goes away before answering.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
        });
        let sandbox = RemoteSandbox::new(&url, "t").unwrap();
        let dropped = sandbox.call_tool(tn::RUN_SHELL, &json!({})).await.unwrap();
        assert_eq!(text(dropped), NO_ANSWER);
    }

    #[test]
    fn a_preview_names_an_unprivileged_port_that_is_not_the_sandboxes_own() {
        for port in [1024, 3000, 8000, 7842, 7845, 65535] {
            assert_eq!(preview_port(port).unwrap(), port as u16, "{port}");
        }
        for port in [-1, 0, 80, 1023, 7843, 7844, 65536, i64::MAX] {
            let refused = preview_port(port).unwrap_err().to_string();
            assert!(refused.contains("cannot be previewed"), "{port}: {refused}");
        }
    }

    #[test]
    fn a_sandbox_needs_an_http_address_and_a_token() {
        assert!(RemoteSandbox::new("sandbox:7843", "t").is_err());
        assert!(RemoteSandbox::new("http://sandbox:7843", "  ").is_err());
        let sandbox = RemoteSandbox::new("http://sandbox:7843/", "t").unwrap();
        assert_eq!(sandbox.url, "http://sandbox:7843");
    }

    #[tokio::test]
    async fn the_sandbox_side_runs_the_four_tools_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::unrestricted(dir.path().to_path_buf());
        let config = Config::default();

        let patch =
            "*** Begin Patch\n*** Add File: hello.txt\n+hello from the sandbox\n*** End Patch";
        run_tool(tn::APPLY_PATCH, &json!({"patch": patch}), &config, &ctx)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hello.txt"))
                .unwrap()
                .trim(),
            "hello from the sandbox"
        );

        let read = run_tool(tn::READ_FILE, &json!({"path": "hello.txt"}), &config, &ctx)
            .await
            .unwrap();
        assert!(
            read.text().contains("hello from the sandbox"),
            "{}",
            read.text()
        );

        let listed = run_tool(tn::LIST_DIR, &json!({}), &config, &ctx)
            .await
            .unwrap();
        assert!(listed.text().contains("hello.txt"), "{}", listed.text());

        let ran = run_tool(
            tn::RUN_SHELL,
            &json!({"command": "cat hello.txt"}),
            &config,
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            ran.text().contains("hello from the sandbox"),
            "{}",
            ran.text()
        );

        let refused = run_tool(tn::WRITE_MEMORY, &json!({}), &config, &ctx)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("does not run in a sandbox"),
            "{refused}"
        );
    }
}
