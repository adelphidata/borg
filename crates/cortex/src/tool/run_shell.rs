//! `run_shell` tool.

use std::collections::HashSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::agent::AgentEvent;
use crate::config::Config;
use crate::policy::ExecutionPolicy;
use crate::tool_handlers;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunShellArgs {
    /// Absent for the session actions (`write_stdin`, `poll`, `kill`), which
    /// name a session instead. The handler refuses a `run` or `start` with
    /// no command.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// `run` when absent. Kept through the typed parse: without it a `start`
    /// runs as a one-shot command, and a session can never be reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(default)]
    pub tty: Option<bool>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl RunShellArgs {
    fn to_value(&self) -> serde_json::Value {
        // Plain struct of primitives; serialization is infallible.
        // The expect would only fire on a serde upstream bug.
        #[allow(clippy::expect_used)]
        {
            serde_json::to_value(self).expect("RunShellArgs is JSON-safe")
        }
    }
}

pub(crate) async fn handle(
    args: &RunShellArgs,
    config: &Config,
    policy: &ExecutionPolicy,
    event_tx: &mpsc::Sender<AgentEvent>,
    tool_call_id: &str,
    skill_env_allowlist: Option<&HashSet<String>>,
    ctx: &crate::execution_context::ExecutionContext,
) -> Result<String> {
    tool_handlers::handle_run_shell_with_context(
        &args.to_value(),
        config,
        policy,
        event_tx,
        tool_call_id,
        skill_env_allowlist,
        ctx,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_minimal_args() {
        let args: RunShellArgs =
            serde_json::from_value(serde_json::json!({"command":"echo hi"})).unwrap();
        assert_eq!(args.command, "echo hi");
        assert!(args.tty.is_none());
    }

    #[test]
    fn deserialize_with_tty_and_workdir() {
        let args: RunShellArgs = serde_json::from_value(
            serde_json::json!({"command":"ls","tty":true,"workdir":"/tmp","timeout_ms":1000}),
        )
        .unwrap();
        assert_eq!(args.tty, Some(true));
        assert_eq!(args.workdir.as_deref(), Some("/tmp"));
        assert_eq!(args.timeout_ms, Some(1000));
    }

    /// The handler reads the action, the session and the input from the
    /// value this type gives it. A field the type does not carry is a
    /// session action the model can ask for and never get.
    #[test]
    fn session_actions_survive_the_typed_parse() {
        for call in [
            serde_json::json!({"action":"start","command":"npm run dev"}),
            serde_json::json!({"action":"poll","session_id":"s1"}),
            serde_json::json!({"action":"write_stdin","session_id":"s1","stdin":"y\n"}),
            serde_json::json!({"action":"kill","session_id":"s1"}),
        ] {
            let args: RunShellArgs = serde_json::from_value(call.clone())
                .unwrap_or_else(|e| panic!("{call} must parse: {e}"));
            let sent = args.to_value();
            for (key, value) in call.as_object().unwrap() {
                assert_eq!(&sent[key], value, "{key} of {call} reaches the handler");
            }
        }
    }

    /// A run with no command is refused by the handler, which names what is
    /// missing: the value must not carry an empty command for it to run.
    #[test]
    fn a_missing_command_stays_missing() {
        let args: RunShellArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(args.to_value().get("command").is_none());
    }
}
