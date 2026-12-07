//! `run_shell` tool.

use std::collections::HashSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::agent::AgentEvent;
use crate::config::Config;
use crate::policy::ExecutionPolicy;
use crate::tool_handlers;

/// Arguments of a `run_shell` call.
///
/// Every field the tool schema advertises must be carried here: the handler
/// only ever sees what [`RunShellArgs::to_value`] rebuilds, so a field left
/// out is silently dropped before it runs. `command` is optional because the
/// session verbs (`write_stdin`, `poll`, `kill`) name a `session_id` instead;
/// the handler rejects a `run`/`start` without one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RunShellArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Kept as raw JSON: models send the deadline as an integer, a whole
    /// float or a numeric string, and the handler's own parser accepts all
    /// three and names the problem when it can't. A typed `u64` here would
    /// refuse `1500.0` before that parser ever saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<serde_json::Value>,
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    args: &RunShellArgs,
    config: &Config,
    policy: &ExecutionPolicy,
    event_tx: &mpsc::Sender<AgentEvent>,
    tool_call_id: &str,
    skill_env_allowlist: Option<&HashSet<String>>,
    ctx: &crate::execution_context::ExecutionContext,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    tool_handlers::shell::handle_run_shell_cancellable(
        &args.to_value(),
        config,
        policy,
        event_tx,
        tool_call_id,
        skill_env_allowlist,
        ctx,
        cancel,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::Tool;

    fn parse(args: serde_json::Value) -> RunShellArgs {
        match Tool::parse(crate::tool::names::RUN_SHELL, args).expect("run_shell args parse") {
            Tool::RunShell(args) => args,
            other => panic!("parsed as the wrong tool: {other:?}"),
        }
    }

    /// The handler sees only what `to_value` rebuilds, so every property the
    /// model is told about must survive the typed round trip. Driven by the
    /// live schema: a property added to the definition but not to the struct
    /// fails here instead of being dropped in production.
    #[tokio::test]
    async fn every_advertised_property_reaches_the_handler() {
        let defs = crate::tool::definitions::core_tool_definitions(&Config::default()).await;
        let def = defs
            .iter()
            .find(|d| d.function.name == crate::tool::names::RUN_SHELL)
            .expect("run_shell is a core tool");
        let props = def.function.parameters["properties"]
            .as_object()
            .expect("run_shell schema has properties");

        let sample: serde_json::Map<String, serde_json::Value> = props
            .iter()
            .map(|(key, schema)| {
                let value = match schema["type"].as_str() {
                    Some("boolean") => serde_json::json!(true),
                    Some("integer") => serde_json::json!(1500),
                    _ => serde_json::json!(format!("{key}-value")),
                };
                (key.clone(), value)
            })
            .collect();
        let rebuilt = parse(serde_json::Value::Object(sample.clone())).to_value();
        assert_eq!(rebuilt, serde_json::Value::Object(sample));
    }

    #[test]
    fn a_session_verb_without_a_command_parses() {
        let args = parse(serde_json::json!({"action": "poll", "session_id": "sh-1"}));
        assert_eq!(
            args.to_value(),
            serde_json::json!({"action": "poll", "session_id": "sh-1"})
        );
    }

    #[tokio::test]
    async fn timeout_given_as_float_or_string_is_honoured() {
        let config = Config::default();
        let policy = ExecutionPolicy::default();
        let (tx, _rx) = mpsc::channel(64);
        let ctx = crate::execution_context::ExecutionContext::from_process().unwrap();
        for timeout in [serde_json::json!(5000.0), serde_json::json!("5000")] {
            let args = parse(serde_json::json!({"command": "printf ok", "timeout_ms": timeout}));
            let out = handle(
                &args,
                &config,
                &policy,
                &tx,
                "call-t",
                None,
                &ctx,
                &Default::default(),
            )
            .await
            .unwrap();
            assert!(out.starts_with("Exit code: 0"), "{timeout}: {out}");
        }
    }

    /// A persistent session driven end to end through the typed tool args:
    /// start a `cat`, feed it a line, read the line back, stop it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_started_through_the_tool_can_be_driven() {
        crate::shell_session::install_global(crate::shell_session::ShellSessionRegistry::new());
        let config = Config::default();
        let policy = ExecutionPolicy::default();
        let (tx, _rx) = mpsc::channel(64);
        let ctx = crate::execution_context::ExecutionContext::from_process()
            .unwrap()
            .with_session_id(Some("run-shell-args-test".into()));
        let call = |args: serde_json::Value| {
            let args = parse(args);
            let (config, policy, tx, ctx) = (&config, &policy, &tx, &ctx);
            async move {
                handle(
                    &args,
                    config,
                    policy,
                    tx,
                    "call-s",
                    None,
                    ctx,
                    &Default::default(),
                )
                .await
                .unwrap()
            }
        };

        let started = call(serde_json::json!({"action": "start", "command": "cat"})).await;
        let id = started
            .split_whitespace()
            .nth(3)
            .map(|s| s.trim_end_matches('.'))
            .expect("start names the session")
            .to_string();
        assert!(started.starts_with("Started shell session"), "{started}");

        let wrote = call(serde_json::json!({
            "action": "write_stdin", "session_id": id, "stdin": "ping-from-test\n"
        }))
        .await;
        assert!(wrote.starts_with("Wrote 15 bytes"), "{wrote}");

        let mut seen = String::new();
        for _ in 0..100 {
            seen.push_str(&call(serde_json::json!({"action": "poll", "session_id": id})).await);
            if seen.contains("ping-from-test") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(seen.contains("ping-from-test"), "never echoed: {seen}");

        let killed = call(serde_json::json!({"action": "kill", "session_id": id})).await;
        assert_eq!(killed, format!("Killed session {id}."));
    }
}
