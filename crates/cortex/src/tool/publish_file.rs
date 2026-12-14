//! Typed entry point for `publish_file`: take one file out of the sandbox
//! and give back the link it is served at.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PublishFileArgs {
    pub path: String,
}

/// What the model is told when there is no sandbox to publish from. A Borg
/// on its owner's machine has no need of this: the file is already theirs.
const NO_SANDBOX: &str =
    "Error: publish_file takes files out of a sandbox, and this Borg has none. The file is already on this machine; tell the user its path instead.";

pub(crate) async fn handle(args: &PublishFileArgs, config: &Config) -> Result<String> {
    let Some(sandbox) = crate::remote_sandbox::current() else {
        return Ok(NO_SANDBOX.to_owned());
    };
    let bytes = match sandbox.read_file(&args.path).await {
        Ok(bytes) => bytes,
        Err(e) => return Ok(format!("Error: could not publish {}: {e}", args.path)),
    };
    let root = crate::published::dir()?;
    let (id, name) = match crate::published::store(&root, &args.path, &bytes) {
        Ok(stored) => stored,
        Err(e) => return Ok(format!("Error: could not publish {}: {e}", args.path)),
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

    #[test]
    fn deserialize_args() {
        let args: PublishFileArgs =
            serde_json::from_value(serde_json::json!({"path":"out/report.pdf"})).unwrap();
        assert_eq!(args.path, "out/report.pdf");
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
}
