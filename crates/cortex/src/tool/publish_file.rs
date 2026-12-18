//! Typed entry point for `publish_file`: take one file out of the sandbox
//! and give back the link it is served at, or give back the link to an app
//! running in the sandbox.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::remote_sandbox::RemoteSandbox;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PublishFileArgs {
    /// The file to publish.
    #[serde(default)]
    pub path: Option<String>,
    /// The port of a server running in the sandbox, to preview instead of
    /// a file. Wider than a port so a bad one is answered, not a parse error.
    #[serde(default)]
    pub port: Option<i64>,
}

/// What the model is told when there is no sandbox to publish from. A Borg
/// on its owner's machine has no need of this: the file is already theirs.
const NO_SANDBOX: &str =
    "Error: publish_file takes files out of a sandbox, and this Borg has none. The file is already on this machine; tell the user its path instead.";

pub(crate) async fn handle(args: &PublishFileArgs, config: &Config) -> Result<String> {
    let Some(sandbox) = crate::remote_sandbox::current() else {
        return Ok(NO_SANDBOX.to_owned());
    };
    match (args.port, args.path.as_deref()) {
        (Some(port), _) => preview(&sandbox, port, config, &crate::published::owner()).await,
        (None, Some(path)) => publish(&sandbox, path, config).await,
        (None, None) => Ok(
            "Error: give publish_file a `path` to publish a file, or a `port` to preview a server running in the sandbox.".to_owned(),
        ),
    }
}

async fn publish(sandbox: &RemoteSandbox, path: &str, config: &Config) -> Result<String> {
    let bytes = match sandbox.read_file(path).await {
        Ok(bytes) => bytes,
        Err(e) => return Ok(format!("Error: could not publish {path}: {e}")),
    };
    let root = crate::published::dir()?;
    let (id, name) = match crate::published::store(&root, path, &bytes) {
        Ok(stored) => stored,
        Err(e) => return Ok(format!("Error: could not publish {path}: {e}")),
    };
    let link = match crate::published::link(config, &crate::published::owner(), &id, &name) {
        Ok(link) => link,
        Err(e) => {
            // A file nobody can be given a link to is not published.
            crate::published::remove(&root, &id);
            return Err(e);
        }
    };
    Ok(published_reply(
        &name,
        bytes.len(),
        &link,
        crate::managed::hosted().ok().flatten().is_some(),
    ))
}

/// The link to the server on `port` in the sandbox, once the sandbox says
/// something listens there. A link to nothing is never handed out.
async fn preview(
    sandbox: &RemoteSandbox,
    port: i64,
    config: &Config,
    owner: &str,
) -> Result<String> {
    let port = match crate::remote_sandbox::preview_port(port) {
        Ok(port) => port,
        Err(e) => return Ok(format!("Error: {e}.")),
    };
    match sandbox.is_listening(port).await {
        Ok(true) => {}
        Ok(false) => return Ok(format!(
            "Error: nothing is listening on port {port} in the sandbox. Start the server first with run_shell action='start', listening on 0.0.0.0:{port} (for example `python3 -m http.server {port} --bind 0.0.0.0`), wait until it is up, then call publish_file with port {port} again."
        )),
        Err(e) => return Ok(format!("Error: could not check port {port}: {e}")),
    }
    let link = crate::published::preview_link(config, owner, port)?;
    let opens_for = preview_opens_for(crate::managed::hosted().ok().flatten().is_some());
    Ok(format!(
        "The server on port {port} is running.\nLink: {link}\nGive the user exactly this link. It works while the server keeps running in the sandbox.{opens_for}"
    ))
}

/// Who a preview link opens for, as the model is told: on a hosted Borg the
/// platform lets in its owner alone, unlike a published file.
fn preview_opens_for(hosted: bool) -> &'static str {
    if hosted {
        " It opens only for the person this Borg belongs to, once they sign in; anyone else who opens it is refused. To show it to someone else, publish the files instead."
    } else {
        ""
    }
}

/// What the model is told about a publication: the link, and who it opens
/// for, so it does not promise the user more than the link does.
fn published_reply(name: &str, bytes: usize, link: &str, hosted: bool) -> String {
    let opens_for = if hosted {
        "It opens for people signed in to this Borg's organization"
    } else {
        "It opens only on the machine this Borg runs on"
    };
    format!(
        "Published {name} ({bytes} bytes).\nLink: {link}\nGive the user exactly this link. {opens_for}; web pages open in the browser and other files download."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn deserialize_args() {
        let args: PublishFileArgs =
            serde_json::from_value(serde_json::json!({"path":"out/report.pdf"})).unwrap();
        assert_eq!(args.path.as_deref(), Some("out/report.pdf"));
        assert_eq!(args.port, None);
        let args: PublishFileArgs =
            serde_json::from_value(serde_json::json!({"port": 8000})).unwrap();
        assert_eq!((args.path, args.port), (None, Some(8000)));
    }

    #[test]
    fn the_reply_names_the_link_and_who_it_opens_for() {
        let hosted = published_reply("a.pdf", 5, "https://agent.example.com/s/o/i/a.pdf", true);
        assert!(
            hosted.contains("Link: https://agent.example.com/s/o/i/a.pdf"),
            "{hosted}"
        );
        assert!(
            hosted.contains("signed in to this Borg's organization"),
            "{hosted}"
        );
        let local = published_reply("a.pdf", 5, "http://127.0.0.1:7842/s/local/i/a.pdf", false);
        assert!(
            local.contains("only on the machine this Borg runs on"),
            "{local}"
        );
    }

    #[test]
    fn a_hosted_preview_is_said_to_open_for_its_owner_alone() {
        let hosted = preview_opens_for(true);
        assert!(
            hosted.contains("only for the person this Borg belongs to"),
            "{hosted}"
        );
        assert!(!hosted.contains("organization"), "{hosted}");
        assert_eq!(preview_opens_for(false), "");
    }

    /// A sandbox whose port check answers `listening` for `port`.
    async fn sandbox_answering(port: u16, listening: bool) -> (MockServer, RemoteSandbox) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/port/{port}")))
            .and(header("authorization", "Bearer t"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "listening": listening })),
            )
            .mount(&server)
            .await;
        let sandbox = RemoteSandbox::new(&server.uri(), "t").unwrap();
        (server, sandbox)
    }

    fn hosted_config() -> Config {
        let mut config = Config::default();
        config.gateway.public_url = Some("https://agent.example.com".into());
        config
    }

    #[tokio::test]
    async fn a_listening_port_gets_its_preview_link() {
        let (_server, sandbox) = sandbox_answering(8000, true).await;
        let reply = preview(&sandbox, 8000, &hosted_config(), "abc")
            .await
            .unwrap();
        assert!(
            reply.contains("Link: https://agent.example.com/preview/gbgcgd/8000/\n"),
            "{reply}"
        );
        assert!(!reply.starts_with("Error"), "{reply}");
    }

    #[tokio::test]
    async fn a_port_nothing_listens_on_gets_no_link_and_says_how_to_start_one() {
        let (_server, sandbox) = sandbox_answering(5173, false).await;
        let reply = preview(&sandbox, 5173, &hosted_config(), "abc")
            .await
            .unwrap();
        assert!(
            reply.starts_with("Error: nothing is listening on port 5173"),
            "{reply}"
        );
        assert!(reply.contains("run_shell action='start'"), "{reply}");
        assert!(reply.contains("0.0.0.0:5173"), "{reply}");
        assert!(!reply.contains("/preview/"), "{reply}");
    }

    #[tokio::test]
    async fn a_port_out_of_range_or_the_sandboxes_own_is_refused_without_asking() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "listening": true })),
            )
            .expect(0)
            .mount(&server)
            .await;
        let sandbox = RemoteSandbox::new(&server.uri(), "t").unwrap();
        for port in [80, 0, 7843, 7844, 70_000, -5] {
            let reply = preview(&sandbox, port, &hosted_config(), "abc")
                .await
                .unwrap();
            assert!(reply.starts_with("Error:"), "{port}: {reply}");
            assert!(reply.contains("cannot be previewed"), "{port}: {reply}");
        }
    }

    #[tokio::test]
    async fn a_sandbox_that_refuses_the_check_gets_no_link() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string("this sandbox answers only to its own Borg"),
            )
            .mount(&server)
            .await;
        let sandbox = RemoteSandbox::new(&server.uri(), "t").unwrap();
        let reply = preview(&sandbox, 8000, &hosted_config(), "abc")
            .await
            .unwrap();
        assert!(
            reply.starts_with("Error: could not check port 8000"),
            "{reply}"
        );
        assert!(reply.contains("only to its own Borg"), "{reply}");
    }
}
