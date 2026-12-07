//! The hook sets an agent registers: the full set for a top-level session, a
//! narrower one for a sub-agent.
//!
//! A sub-agent is the same operator's work done one hop away, so the rules the
//! operator wrote for tool calls (`PreToolUse`/`PostToolUse` in
//! `~/.borg/hooks.json`, tool events on outbound webhooks) and the spending cap
//! must hold there too — otherwise delegating a task is a way around them. The
//! session-level events stay with the session that owns them: a child never
//! fires `SessionStart`/`SessionEnd`, its delegated goal is not a prompt the
//! user submitted, and its turn ending is not the user's turn ending.

use async_trait::async_trait;

use super::{Hook, HookAction, HookContext, HookPoint, HookRegistry, ScriptHook, WebhookHook};
use crate::config::Config;

/// Register the hook set of a top-level session: vitals, activity, bond,
/// evolution (when enabled), the budget gate, `~/.borg/hooks.json` and the
/// outbound webhooks. A hook that cannot be built is logged and left out — the
/// session still runs.
pub async fn register_session_hooks(registry: &mut HookRegistry, config: &Config) {
    match crate::vitals::VitalsHook::new().await {
        Ok(h) => registry.register(Box::new(h)),
        Err(e) => tracing::warn!(error = %e, "vitals hook unavailable"),
    }
    match crate::activity_log::ActivityHook::new().await {
        Ok(h) => registry.register(Box::new(h)),
        Err(e) => tracing::warn!(error = %e, "activity_log hook unavailable"),
    }
    match crate::bond::BondHook::new().await {
        Ok(h) => registry.register(Box::new(h)),
        Err(e) => tracing::warn!(error = %e, "bond hook unavailable"),
    }
    if config.evolution.enabled {
        match crate::evolution::EvolutionHook::new().await {
            Ok(h) => registry.register(Box::new(h)),
            Err(e) => tracing::warn!(error = %e, "evolution hook unavailable"),
        }
    }
    match crate::budgets::BudgetHook::new().await {
        Ok(h) => registry.register(Box::new(h)),
        Err(e) => tracing::warn!(error = %e, "budget hook unavailable"),
    }
    for hook in ScriptHook::load_all(config.hooks.enabled) {
        registry.register(Box::new(hook));
    }
    if let Some(hook) = WebhookHook::from_config(&config.webhooks) {
        registry.register(Box::new(hook));
    }
}

/// Register the hook set of a sub-agent: the budget gate, plus the tool-call
/// events of `~/.borg/hooks.json` and the outbound webhooks.
pub async fn register_sub_agent_hooks(registry: &mut HookRegistry, config: &Config) {
    match crate::budgets::BudgetHook::new().await {
        Ok(h) => registry.register(Box::new(h)),
        Err(e) => tracing::warn!(error = %e, "budget hook unavailable for a sub-agent"),
    }
    let operator_hooks = ScriptHook::load_all(config.hooks.enabled)
        .into_iter()
        .map(|hook| Box::new(hook) as Box<dyn Hook>)
        .chain(
            WebhookHook::from_config(&config.webhooks).map(|hook| Box::new(hook) as Box<dyn Hook>),
        );
    register_tool_scoped(registry, operator_hooks);
}

/// The events an operator hook still receives inside a sub-agent.
const SUB_AGENT_POINTS: &[HookPoint] = &[HookPoint::BeforeToolCall, HookPoint::AfterToolCall];

fn register_tool_scoped(registry: &mut HookRegistry, hooks: impl Iterator<Item = Box<dyn Hook>>) {
    for inner in hooks {
        let points: Vec<HookPoint> = inner
            .points()
            .iter()
            .copied()
            .filter(|p| SUB_AGENT_POINTS.contains(p))
            .collect();
        if !points.is_empty() {
            registry.register(Box::new(ToolScoped { inner, points }));
        }
    }
}

/// An operator hook narrowed to the tool-call events.
struct ToolScoped {
    inner: Box<dyn Hook>,
    points: Vec<HookPoint>,
}

#[async_trait]
impl Hook for ToolScoped {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn points(&self) -> &[HookPoint] {
        &self.points
    }

    async fn execute(&self, ctx: &HookContext) -> HookAction {
        self.inner.execute(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookData;

    fn ctx(point: HookPoint, data: HookData) -> HookContext {
        HookContext {
            point,
            session_id: "child".into(),
            turn_count: 1,
            data,
        }
    }

    fn tool_call(name: &str) -> HookContext {
        ctx(
            HookPoint::BeforeToolCall,
            HookData::ToolCall {
                name: name.into(),
                args: "{}".into(),
            },
        )
    }

    /// Spec: a `PreToolUse` rule the operator wrote blocks the same call when
    /// a sub-agent makes it, and a session-level event registered in the same
    /// file never runs inside the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sub_agent_keeps_tool_rules_and_drops_session_events() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let hooks_json = dir.path().join("hooks.json");
        let touch = format!("touch '{}'", marker.display());
        std::fs::write(
            &hooks_json,
            serde_json::json!({
                "hooks": {
                    "PreToolUse": [{"matcher": "^run_shell$", "hooks": [{"type": "command", "command": "echo no pushes >&2; exit 2"}]}],
                    "SessionStart": [{"hooks": [{"type": "command", "command": touch}]}],
                    "UserPromptSubmit": [{"hooks": [{"type": "command", "command": touch}]}],
                    "Stop": [{"hooks": [{"type": "command", "command": touch}]}]
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut registry = HookRegistry::new();
        register_tool_scoped(
            &mut registry,
            ScriptHook::load_from_file(&hooks_json)
                .into_iter()
                .map(|h| Box::new(h) as Box<dyn Hook>),
        );

        assert!(
            matches!(
                registry.dispatch(&tool_call("run_shell")).await,
                HookAction::Skip { .. }
            ),
            "the operator's PreToolUse rule must block the child's call"
        );
        assert!(matches!(
            registry.dispatch(&tool_call("read_file")).await,
            HookAction::Continue
        ));

        for (point, data) in [
            (
                HookPoint::SessionStart,
                HookData::SessionStart {
                    session_id: "child".into(),
                },
            ),
            (
                HookPoint::BeforeAgentStart,
                HookData::AgentStart {
                    user_message: "delegated goal".into(),
                },
            ),
            (
                HookPoint::TurnComplete,
                HookData::TurnEnd {
                    total_tool_calls: 1,
                },
            ),
        ] {
            registry.dispatch(&ctx(point, data)).await;
        }
        assert!(
            !marker.exists(),
            "session-level hooks must not run inside a sub-agent"
        );
    }
}
