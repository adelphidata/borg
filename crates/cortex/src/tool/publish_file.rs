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
    let (id, name) = match crate::published::store(&crate::published::dir()?, &args.path, &bytes) {
        Ok(stored) => stored,
        Err(e) => return Ok(format!("Error: could not publish {}: {e}", args.path)),
    };
    let link = crate::published::link(config, &crate::published::owner(), &id, &name)?;
    Ok(format!(
        "Published {name} ({} bytes).\nLink: {link}\nGive the user exactly this link. It opens for people signed in to this Borg's organization; web pages open in the browser and other files download.",
        bytes.len()
    ))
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
}
