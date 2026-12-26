//! Tool catalog: maps every tool to a group and supports profile-based filtering.
//!
//! Each built-in tool belongs to exactly one `ToolGroup`. `ToolProfile` selects
//! which groups are included when building the tool definitions sent to the LLM.

use std::collections::HashSet;

use crate::types::ToolDefinition;

/// Logical grouping of tools by purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolGroup {
    /// Memory read/write tools.
    Memory,
    /// Filesystem tools (patch, read, list).
    Fs,
    /// Shell execution tools.
    Runtime,
    /// Resource listing/discovery tools.
    Discovery,
    /// Web fetch and search tools.
    Web,
    /// Browser automation tools.
    Ui,
    /// Task and cron scheduling tools.
    Scheduling,
    /// Image generation tools.
    Media,
    /// Host desktop control (screen capture, click, type) via `computer_use`.
    Desktop,
    /// Third-party service integrations (Gmail, Notion, etc.).
    Integration,
    /// Multi-agent orchestration tools.
    Agents,
    /// Per-session goal management tools.
    Goals,
    /// Recorded meetings: notes, summaries, transcripts.
    Meetings,
}

/// Primary tools per group — derived from the typed [`crate::tool::Tool`]
/// enum (the single source of truth) plus the integration-tool names that
/// the agent loop doesn't dispatch directly but the catalog still filters on.
///
/// Aliases (e.g. `apply_skill_patch`, `manage_tasks`, `list_skills`) are NOT
/// listed as primary; they resolve to the same group via [`tool_group`] but
/// are dispatched through their own typed [`crate::tool::Tool`] variants.
const PRIMARY_TOOLS: &[(&str, ToolGroup)] = &[
    // Memory
    (crate::tool::names::WRITE_MEMORY, ToolGroup::Memory),
    (crate::tool::names::READ_MEMORY, ToolGroup::Memory),
    (crate::tool::names::MEMORY_SEARCH, ToolGroup::Memory),
    // Filesystem
    (crate::tool::names::APPLY_PATCH, ToolGroup::Fs),
    (crate::tool::names::READ_FILE, ToolGroup::Fs),
    (crate::tool::names::LIST_DIR, ToolGroup::Fs),
    (crate::tool::names::PUBLISH_FILE, ToolGroup::Fs),
    (crate::tool::names::ARTIFACT, ToolGroup::Fs),
    // Runtime
    (crate::tool::names::RUN_SHELL, ToolGroup::Runtime),
    // Discovery
    (crate::tool::names::LIST, ToolGroup::Discovery),
    (crate::tool::names::REQUEST_USER_INPUT, ToolGroup::Discovery),
    (crate::tool::names::SEARCH_TOOLS, ToolGroup::Discovery),
    // Web
    (crate::tool::names::WEB_FETCH, ToolGroup::Web),
    (crate::tool::names::WEB_SEARCH, ToolGroup::Web),
    // UI
    (crate::tool::names::BROWSER, ToolGroup::Ui),
    // Scheduling
    (crate::tool::names::SCHEDULE, ToolGroup::Scheduling),
    (crate::tool::names::SUBSCRIBE, ToolGroup::Scheduling),
    // Media
    (crate::tool::names::GENERATE_IMAGE, ToolGroup::Media),
    (crate::tool::names::TEXT_TO_SPEECH, ToolGroup::Media),
    (crate::tool::names::VISION_ANALYZE, ToolGroup::Media),
    (crate::tool::names::VIDEO_ANALYZE, ToolGroup::Media),
    // Desktop
    (crate::tool::names::COMPUTER_USE, ToolGroup::Desktop),
    // Integration (skill-driven; not dispatched by the agent loop directly)
    (crate::tool::names::GMAIL, ToolGroup::Integration),
    (crate::tool::names::GOOGLE_CALENDAR, ToolGroup::Integration),
    (crate::tool::names::NOTION, ToolGroup::Integration),
    (crate::tool::names::LINEAR, ToolGroup::Integration),
    // Agents
    (crate::tool::names::SPAWN_AGENT, ToolGroup::Agents),
    (crate::tool::names::SEND_TO_AGENT, ToolGroup::Agents),
    (crate::tool::names::WAIT_FOR_AGENT, ToolGroup::Agents),
    (crate::tool::names::CLOSE_AGENT, ToolGroup::Agents),
    (crate::tool::names::MANAGE_ROLES, ToolGroup::Agents),
    // Goals
    (crate::tool::names::GET_GOAL, ToolGroup::Goals),
    (crate::tool::names::CREATE_GOAL, ToolGroup::Goals),
    (crate::tool::names::UPDATE_GOAL, ToolGroup::Goals),
    // Meetings
    (crate::tool::names::MEETINGS, ToolGroup::Meetings),
];

impl ToolGroup {
    /// Parse a group name from a string (case-insensitive).
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "memory" => Some(Self::Memory),
            "fs" => Some(Self::Fs),
            "runtime" => Some(Self::Runtime),
            "discovery" => Some(Self::Discovery),
            "web" => Some(Self::Web),
            "ui" => Some(Self::Ui),
            "scheduling" => Some(Self::Scheduling),
            "media" => Some(Self::Media),
            "desktop" => Some(Self::Desktop),
            "integration" => Some(Self::Integration),
            "agents" => Some(Self::Agents),
            "goals" => Some(Self::Goals),
            "meetings" => Some(Self::Meetings),
            _ => None,
        }
    }

    /// Human-readable label for this group.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Memory => "Memory",
            Self::Fs => "Filesystem",
            Self::Runtime => "Runtime",
            Self::Discovery => "Discovery",
            Self::Web => "Web",
            Self::Ui => "UI",
            Self::Scheduling => "Scheduling",
            Self::Media => "Media",
            Self::Desktop => "Desktop",
            Self::Integration => "Integration",
            Self::Agents => "Agents",
            Self::Goals => "Goals",
            Self::Meetings => "Meetings",
        }
    }

    /// All primary (non-alias) tool names that belong to this group.
    pub fn tool_names(&self) -> Vec<&'static str> {
        PRIMARY_TOOLS
            .iter()
            .filter(|(_, group)| group == self)
            .map(|(name, _)| *name)
            .collect()
    }

    /// Whether this group is always included regardless of message content.
    pub fn is_core(&self) -> bool {
        matches!(
            self,
            Self::Memory | Self::Fs | Self::Runtime | Self::Discovery | Self::Goals
        )
    }

    /// Keyword hints that trigger inclusion of this group when found in the
    /// user message. Core groups return an empty slice (always included).
    pub fn keyword_hints(&self) -> &'static [&'static str] {
        match self {
            Self::Memory | Self::Fs | Self::Runtime | Self::Discovery | Self::Goals => &[],
            Self::Web => &[
                "search", "fetch", "url", "website", "http", "link", "web", "scrape",
            ],
            Self::Ui => &[
                "browser",
                "screenshot",
                "click",
                "navigate",
                "webpage",
                "dom",
                "scrape",
                "open page",
            ],
            Self::Scheduling => &[
                "schedule",
                "cron",
                "remind",
                "recurring",
                "every day",
                "weekly",
                "timer",
                "alarm",
                // `subscribe`: "wake me when Sentry reports an error".
                "subscri",
                "webhook",
                "whenever",
                "wake me",
                "let me know when",
                "tell me when",
                "alert",
                "sentry",
                "datadog",
                "pagerduty",
                "incident",
            ],
            Self::Media => &[
                "image",
                "generate image",
                "picture",
                "draw",
                "photo",
                "illustration",
            ],
            // The tool's own name in both spellings, the nouns a person uses
            // for the host screen, and the verbs of driving a GUI. "click"
            // and "screenshot" overlap with `Ui` on purpose: a request to
            // click something may mean either surface, and advertising both
            // costs a few hundred tokens while dropping the right one costs
            // the whole task.
            Self::Desktop => &[
                "computer use",
                "computer_use",
                "computer-use",
                "screenshot",
                "screen",
                "desktop",
                "window",
                "click",
                "mouse",
                "keyboard",
                "type into",
                "macos app",
                "mac app",
                "finder",
                "textedit",
                "calculator",
            ],
            Self::Integration => &[
                "email", "gmail", "calendar", "notion", "linear", "slack", "discord",
            ],
            // "meeting" also catches the "Ask anything" turn the Meetings
            // page sends, which names the meeting and its id.
            Self::Meetings => &[
                "meeting",
                "standup",
                "stand-up",
                "transcript",
                "1:1",
                "one-on-one",
                "sync-up",
                "the call",
                "that call",
                "on the call",
            ],
            Self::Agents => &[
                "agent",
                "spawn",
                "delegate",
                "parallel",
                "background task",
                "sub-agent",
                "subagent",
            ],
        }
    }
}

/// Filter tool definitions to only include groups relevant to the given user
/// message and recently-used tool names. Core groups are always included.
///
/// `recent_tool_names` should contain tool names used in the last few turns.
pub fn filter_tools_by_relevance(
    tools: Vec<ToolDefinition>,
    user_message: &str,
    recent_tool_names: &HashSet<String>,
    profile_groups: &HashSet<ToolGroup>,
) -> Vec<ToolDefinition> {
    let msg_lower = user_message.to_lowercase();

    // Groups marked `is_core()` are seeded regardless of profile, so keyword
    // matching below may only widen the set — never drop a core tool.
    let mut active_groups: HashSet<ToolGroup> =
        ALL_GROUPS.iter().filter(|g| g.is_core()).copied().collect();

    for group in ALL_GROUPS {
        if group.is_core() || !profile_groups.contains(group) {
            continue;
        }
        let keyword_matched = group
            .keyword_hints()
            .iter()
            .any(|hint| msg_lower.contains(hint));
        if keyword_matched {
            active_groups.insert(*group);
            continue;
        }
        let group_tools: Vec<&str> = group.tool_names();
        if group_tools
            .iter()
            .any(|name| recent_tool_names.contains(*name))
        {
            active_groups.insert(*group);
        }
    }

    // Build set of allowed tool names from active groups (primary names plus
    // their aliases — both resolve through [`tool_group`]).
    let allowed: HashSet<&str> = PRIMARY_TOOLS
        .iter()
        .filter(|(_, group)| active_groups.contains(group))
        .map(|(name, _)| *name)
        .chain(ALIAS_TOOLS.iter().filter_map(|(name, group)| {
            if active_groups.contains(group) {
                Some(*name)
            } else {
                None
            }
        }))
        .collect();

    tools
        .into_iter()
        .filter(|t| {
            let name = t.function.name.as_str();
            // Always keep tools not in the registry (user-created / dynamic)
            tool_group(name).is_none_or(|_| allowed.contains(name))
        })
        .collect()
}

/// Predefined profiles that select which tool groups are available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    /// Only memory and discovery tools.
    Minimal,
    /// Tools for software development workflows.
    Coding,
    /// Tools for messaging and communication workflows.
    Messaging,
    /// All available tool groups enabled.
    #[default]
    Full,
}

impl ToolProfile {
    /// Parse a profile name from a string (case-insensitive).
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "minimal" => Some(Self::Minimal),
            "coding" => Some(Self::Coding),
            "messaging" => Some(Self::Messaging),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// The set of groups included in this profile.
    pub fn groups(&self) -> HashSet<ToolGroup> {
        match self {
            Self::Minimal => [ToolGroup::Memory, ToolGroup::Discovery]
                .into_iter()
                .collect(),
            Self::Coding => [
                ToolGroup::Memory,
                ToolGroup::Fs,
                ToolGroup::Runtime,
                ToolGroup::Discovery,
                ToolGroup::Web,
                ToolGroup::Media,
                ToolGroup::Desktop,
                ToolGroup::Scheduling,
                ToolGroup::Goals,
            ]
            .into_iter()
            .collect(),
            Self::Messaging => [
                ToolGroup::Memory,
                ToolGroup::Discovery,
                ToolGroup::Integration,
                ToolGroup::Scheduling,
                ToolGroup::Goals,
                ToolGroup::Meetings,
            ]
            .into_iter()
            .collect(),
            Self::Full => [
                ToolGroup::Memory,
                ToolGroup::Fs,
                ToolGroup::Runtime,
                ToolGroup::Discovery,
                ToolGroup::Web,
                ToolGroup::Ui,
                ToolGroup::Scheduling,
                ToolGroup::Media,
                ToolGroup::Desktop,
                ToolGroup::Integration,
                ToolGroup::Agents,
                ToolGroup::Goals,
                ToolGroup::Meetings,
            ]
            .into_iter()
            .collect(),
        }
    }
}

/// All tool groups in display order.
pub const ALL_GROUPS: &[ToolGroup] = &[
    ToolGroup::Memory,
    ToolGroup::Fs,
    ToolGroup::Runtime,
    ToolGroup::Discovery,
    ToolGroup::Web,
    ToolGroup::Ui,
    ToolGroup::Scheduling,
    ToolGroup::Media,
    ToolGroup::Desktop,
    ToolGroup::Integration,
    ToolGroup::Agents,
    ToolGroup::Goals,
    ToolGroup::Meetings,
];

/// Aliases — tools that share a group with a primary tool but are not listed
/// as primary themselves. Aliases are dispatched through their own typed
/// [`crate::tool::Tool`] variants but participate in catalog filtering.
const ALIAS_TOOLS: &[(&str, ToolGroup)] = &[
    (crate::tool::names::APPLY_SKILL_PATCH, ToolGroup::Fs),
    (crate::tool::names::CREATE_CHANNEL, ToolGroup::Fs),
    (crate::tool::names::LIST_SKILLS, ToolGroup::Discovery),
    (crate::tool::names::LIST_CHANNELS, ToolGroup::Discovery),
    (crate::tool::names::LIST_AGENTS, ToolGroup::Discovery),
    (crate::tool::names::MANAGE_TASKS, ToolGroup::Scheduling),
    (crate::tool::names::MANAGE_CRON, ToolGroup::Scheduling),
];

/// Map a tool name to its group. Returns `None` for user-created tools.
pub fn tool_group(name: &str) -> Option<ToolGroup> {
    PRIMARY_TOOLS
        .iter()
        .chain(ALIAS_TOOLS.iter())
        .find(|(n, _)| *n == name)
        .map(|(_, group)| *group)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_full_includes_all_groups() {
        let groups = ToolProfile::Full.groups();
        assert!(groups.contains(&ToolGroup::Memory));
        assert!(groups.contains(&ToolGroup::Fs));
        assert!(groups.contains(&ToolGroup::Runtime));
        assert!(groups.contains(&ToolGroup::Web));
        assert!(groups.contains(&ToolGroup::Ui));
        assert!(groups.contains(&ToolGroup::Integration));
        assert!(groups.contains(&ToolGroup::Agents));
    }

    /// Seen live: no profile listed `Goals`, so the policy filter removed
    /// `get_goal`, `create_goal` and `update_goal` from every session and a
    /// goal could never be marked complete or blocked by the agent.
    #[test]
    fn the_full_profile_has_every_group_and_goal_tools_pass_the_default_policy() {
        let full = ToolProfile::Full.groups();
        for group in ALL_GROUPS {
            assert!(
                full.contains(group),
                "{group:?} is missing from the full profile"
            );
        }
        let policy = crate::config::ToolPolicyConfig::default();
        for name in ToolGroup::Goals.tool_names() {
            assert!(
                crate::tool::policy::is_permitted(name, &policy, false),
                "{name} is removed under the default policy"
            );
        }
        for profile in [ToolProfile::Coding, ToolProfile::Messaging] {
            assert!(profile.groups().contains(&ToolGroup::Goals), "{profile:?}");
        }
    }

    #[test]
    fn profile_minimal_only_memory_and_discovery() {
        let groups = ToolProfile::Minimal.groups();
        assert_eq!(groups.len(), 2);
        assert!(groups.contains(&ToolGroup::Memory));
        assert!(groups.contains(&ToolGroup::Discovery));
    }

    #[test]
    fn profile_coding_excludes_integration_and_agents() {
        let groups = ToolProfile::Coding.groups();
        assert!(!groups.contains(&ToolGroup::Integration));
        assert!(!groups.contains(&ToolGroup::Agents));
        assert!(!groups.contains(&ToolGroup::Ui));
    }

    #[test]
    fn tool_group_maps_correctly() {
        assert_eq!(tool_group("write_memory"), Some(ToolGroup::Memory));
        assert_eq!(tool_group("apply_patch"), Some(ToolGroup::Fs));
        assert_eq!(tool_group("run_shell"), Some(ToolGroup::Runtime));
        assert_eq!(tool_group("gmail"), Some(ToolGroup::Integration));
        assert_eq!(tool_group("my_custom_tool"), None);
    }

    #[test]
    fn tool_group_aliases_map_to_fs() {
        assert_eq!(tool_group("apply_skill_patch"), Some(ToolGroup::Fs));
        assert_eq!(tool_group("create_channel"), Some(ToolGroup::Fs));
        assert_eq!(tool_group("list_dir"), Some(ToolGroup::Fs));
    }

    #[test]
    fn tool_group_aliases_map_to_discovery() {
        assert_eq!(tool_group("list_skills"), Some(ToolGroup::Discovery));
        assert_eq!(tool_group("list_channels"), Some(ToolGroup::Discovery));
    }

    #[test]
    fn profile_from_str_round_trip() {
        assert_eq!(
            ToolProfile::from_str_opt("minimal"),
            Some(ToolProfile::Minimal)
        );
        assert_eq!(
            ToolProfile::from_str_opt("coding"),
            Some(ToolProfile::Coding)
        );
        assert_eq!(
            ToolProfile::from_str_opt("messaging"),
            Some(ToolProfile::Messaging)
        );
        assert_eq!(ToolProfile::from_str_opt("full"), Some(ToolProfile::Full));
        assert_eq!(ToolProfile::from_str_opt("FULL"), Some(ToolProfile::Full));
        assert_eq!(ToolProfile::from_str_opt("unknown"), None);
    }

    #[test]
    fn group_from_str_round_trip() {
        assert_eq!(ToolGroup::from_str_opt("memory"), Some(ToolGroup::Memory));
        assert_eq!(ToolGroup::from_str_opt("fs"), Some(ToolGroup::Fs));
        assert_eq!(ToolGroup::from_str_opt("RUNTIME"), Some(ToolGroup::Runtime));
        assert_eq!(ToolGroup::from_str_opt("bogus"), None);
    }

    #[test]
    fn group_tool_names_non_empty() {
        let all_groups = [
            ToolGroup::Memory,
            ToolGroup::Fs,
            ToolGroup::Runtime,
            ToolGroup::Discovery,
            ToolGroup::Web,
            ToolGroup::Ui,
            ToolGroup::Scheduling,
            ToolGroup::Media,
            ToolGroup::Desktop,
            ToolGroup::Integration,
            ToolGroup::Agents,
        ];
        for g in all_groups {
            assert!(!g.tool_names().is_empty(), "{g:?} should have tool names");
        }
    }

    #[test]
    fn profile_messaging_includes_integration() {
        let groups = ToolProfile::Messaging.groups();
        assert!(groups.contains(&ToolGroup::Integration));
        assert!(groups.contains(&ToolGroup::Memory));
        assert!(groups.contains(&ToolGroup::Discovery));
        assert!(groups.contains(&ToolGroup::Scheduling));
        assert!(!groups.contains(&ToolGroup::Fs));
        assert!(!groups.contains(&ToolGroup::Runtime));
        assert!(!groups.contains(&ToolGroup::Web));
    }

    #[test]
    fn profile_coding_includes_expected_groups() {
        let groups = ToolProfile::Coding.groups();
        assert!(groups.contains(&ToolGroup::Memory));
        assert!(groups.contains(&ToolGroup::Fs));
        assert!(groups.contains(&ToolGroup::Runtime));
        assert!(groups.contains(&ToolGroup::Discovery));
        assert!(groups.contains(&ToolGroup::Web));
        assert!(groups.contains(&ToolGroup::Media));
        assert!(groups.contains(&ToolGroup::Desktop));
        assert!(groups.contains(&ToolGroup::Scheduling));
        assert!(groups.contains(&ToolGroup::Goals));
        assert_eq!(groups.len(), 9);
    }

    #[test]
    fn profile_full_includes_every_group() {
        let groups = ToolProfile::Full.groups();
        assert_eq!(groups.len(), ALL_GROUPS.len());
        assert!(groups.contains(&ToolGroup::Meetings));
    }

    #[test]
    fn tool_group_maps_known_tool_names() {
        let cases = [
            ("web_fetch", ToolGroup::Web),
            ("web_search", ToolGroup::Web),
            ("spawn_agent", ToolGroup::Agents),
            ("send_to_agent", ToolGroup::Agents),
            ("wait_for_agent", ToolGroup::Agents),
            ("close_agent", ToolGroup::Agents),
            ("manage_roles", ToolGroup::Agents),
            ("gmail", ToolGroup::Integration),
            ("google_calendar", ToolGroup::Integration),
            ("notion", ToolGroup::Integration),
            ("linear", ToolGroup::Integration),
            ("browser", ToolGroup::Ui),
            ("schedule", ToolGroup::Scheduling),
            ("generate_image", ToolGroup::Media),
        ];
        for (name, expected) in cases {
            assert_eq!(tool_group(name), Some(expected), "wrong group for {name}");
        }
        // An unregistered tool name must not be silently bucketed into a group.
        assert_eq!(tool_group("definitely_not_a_tool"), None);
    }

    #[test]
    fn group_from_str_all_variants() {
        let variants = [
            ("memory", ToolGroup::Memory),
            ("fs", ToolGroup::Fs),
            ("runtime", ToolGroup::Runtime),
            ("discovery", ToolGroup::Discovery),
            ("web", ToolGroup::Web),
            ("ui", ToolGroup::Ui),
            ("scheduling", ToolGroup::Scheduling),
            ("media", ToolGroup::Media),
            ("integration", ToolGroup::Integration),
            ("agents", ToolGroup::Agents),
        ];
        for (s, expected) in variants {
            assert_eq!(ToolGroup::from_str_opt(s), Some(expected), "failed for {s}");
        }
    }

    #[test]
    fn tool_group_names_match_group_mapping() {
        // Every tool name returned by a group's tool_names() should map back to that group
        let all_groups = [
            ToolGroup::Memory,
            ToolGroup::Fs,
            ToolGroup::Runtime,
            ToolGroup::Discovery,
            ToolGroup::Web,
            ToolGroup::Ui,
            ToolGroup::Scheduling,
            ToolGroup::Media,
            ToolGroup::Desktop,
            ToolGroup::Integration,
            ToolGroup::Agents,
        ];
        for group in all_groups {
            for name in group.tool_names() {
                assert_eq!(
                    tool_group(name),
                    Some(group),
                    "tool_names() for {group:?} lists '{name}' but tool_group maps it differently"
                );
            }
        }
    }

    #[test]
    fn default_profile_is_full() {
        assert_eq!(ToolProfile::default(), ToolProfile::Full);
    }

    #[test]
    fn all_groups_constant_has_all_variants() {
        assert_eq!(ALL_GROUPS.len(), 13);
        assert!(ALL_GROUPS.contains(&ToolGroup::Meetings));
        assert!(ALL_GROUPS.contains(&ToolGroup::Memory));
        assert!(ALL_GROUPS.contains(&ToolGroup::Fs));
        assert!(ALL_GROUPS.contains(&ToolGroup::Runtime));
        assert!(ALL_GROUPS.contains(&ToolGroup::Discovery));
        assert!(ALL_GROUPS.contains(&ToolGroup::Web));
        assert!(ALL_GROUPS.contains(&ToolGroup::Ui));
        assert!(ALL_GROUPS.contains(&ToolGroup::Scheduling));
        assert!(ALL_GROUPS.contains(&ToolGroup::Media));
        assert!(ALL_GROUPS.contains(&ToolGroup::Desktop));
        assert!(ALL_GROUPS.contains(&ToolGroup::Integration));
        assert!(ALL_GROUPS.contains(&ToolGroup::Agents));
        assert!(ALL_GROUPS.contains(&ToolGroup::Goals));
    }

    #[test]
    fn group_labels_are_non_empty() {
        for group in ALL_GROUPS {
            assert!(!group.label().is_empty(), "{group:?} should have a label");
        }
    }

    #[test]
    fn group_labels_are_unique() {
        let labels: Vec<&str> = ALL_GROUPS.iter().map(|g| g.label()).collect();
        let unique: std::collections::HashSet<&str> = labels.iter().copied().collect();
        assert_eq!(labels.len(), unique.len(), "group labels should be unique");
    }

    #[test]
    fn keyword_hints_cover_all_conditional_groups() {
        for group in ALL_GROUPS {
            if group.is_core() {
                assert!(
                    group.keyword_hints().is_empty(),
                    "{group:?} is core and should have no hints"
                );
            } else {
                assert!(
                    !group.keyword_hints().is_empty(),
                    "{group:?} is conditional and must have keyword hints"
                );
            }
        }
    }

    #[test]
    fn is_core_returns_expected() {
        assert!(ToolGroup::Memory.is_core());
        assert!(ToolGroup::Fs.is_core());
        assert!(ToolGroup::Runtime.is_core());
        assert!(ToolGroup::Discovery.is_core());
        assert!(!ToolGroup::Web.is_core());
        assert!(!ToolGroup::Ui.is_core());
        assert!(!ToolGroup::Scheduling.is_core());
        assert!(!ToolGroup::Media.is_core());
        assert!(!ToolGroup::Desktop.is_core());
        assert!(!ToolGroup::Integration.is_core());
        assert!(!ToolGroup::Agents.is_core());
        assert!(ToolGroup::Goals.is_core());
    }

    #[test]
    fn filter_tools_excludes_unused_groups() {
        let tools = make_test_tools();
        let profile_groups = ToolProfile::Full.groups();
        let recent = HashSet::new();

        let filtered =
            filter_tools_by_relevance(tools, "fix the bug in main.rs", &recent, &profile_groups);
        let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();

        // Core tools always present
        assert!(names.contains(&"apply_patch"));
        assert!(names.contains(&"run_shell"));
        assert!(names.contains(&"write_memory"));
        assert!(names.contains(&"list"));

        // Conditional tools NOT present (no keywords match)
        assert!(!names.contains(&"browser"));
        assert!(!names.contains(&"generate_image"));
        assert!(!names.contains(&"gmail"));
        assert!(!names.contains(&"spawn_agent"));
    }

    #[test]
    fn filter_tools_includes_keyword_match() {
        let tools = make_test_tools();
        let profile_groups = ToolProfile::Full.groups();
        let recent = HashSet::new();

        let filtered = filter_tools_by_relevance(
            tools,
            "open the browser and navigate",
            &recent,
            &profile_groups,
        );
        let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();

        assert!(
            names.contains(&"browser"),
            "browser should be included via keyword"
        );
    }

    #[test]
    fn a_request_to_react_to_outside_events_loads_the_subscribe_tool() {
        let profile_groups = ToolProfile::Full.groups();
        for message in [
            "Wake me when Sentry reports a new error in checkout",
            "let me know when a Datadog alert fires",
            "set up a webhook so Borg triages new PagerDuty incidents",
            "pause my subscriptions",
        ] {
            let filtered = filter_tools_by_relevance(
                make_test_tools(),
                message,
                &HashSet::new(),
                &profile_groups,
            );
            assert!(
                filtered.iter().any(|t| t.function.name == "subscribe"),
                "{message}"
            );
        }
        let filtered = filter_tools_by_relevance(
            make_test_tools(),
            "fix the bug in main.rs",
            &HashSet::new(),
            &profile_groups,
        );
        assert!(!filtered.iter().any(|t| t.function.name == "subscribe"));
    }

    #[test]
    fn filter_tools_includes_recently_used() {
        let tools = make_test_tools();
        let profile_groups = ToolProfile::Full.groups();
        let mut recent = HashSet::new();
        recent.insert("gmail".to_string());

        let filtered = filter_tools_by_relevance(tools, "fix the bug", &recent, &profile_groups);
        let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();

        assert!(
            names.contains(&"gmail"),
            "gmail should be included via recent usage"
        );
    }

    #[test]
    fn filter_tools_always_includes_core() {
        let tools = make_test_tools();
        let profile_groups = ToolProfile::Full.groups();
        let recent = HashSet::new();

        let filtered = filter_tools_by_relevance(tools, "", &recent, &profile_groups);
        let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();

        assert!(names.contains(&"apply_patch"));
        assert!(names.contains(&"run_shell"));
        assert!(names.contains(&"write_memory"));
        assert!(names.contains(&"list"));
    }

    #[test]
    fn filter_tools_preserves_unknown_tools() {
        // User-created / dynamic tools not in the registry should pass through
        let mut tools = make_test_tools();
        tools.push(ToolDefinition::new(
            "my_custom_tool",
            "Custom tool",
            serde_json::json!({"type":"object","properties":{}}),
        ));
        let profile_groups = ToolProfile::Full.groups();
        let recent = HashSet::new();

        let filtered = filter_tools_by_relevance(tools, "fix the bug", &recent, &profile_groups);
        let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();

        assert!(
            names.contains(&"my_custom_tool"),
            "unknown tools should always pass through"
        );
    }

    /// Helper to build a representative set of test tools.
    fn make_test_tools() -> Vec<ToolDefinition> {
        let schema = serde_json::json!({"type":"object","properties":{}});
        vec![
            ToolDefinition::new("write_memory", "Write memory", schema.clone()),
            ToolDefinition::new("read_memory", "Read memory", schema.clone()),
            ToolDefinition::new("apply_patch", "Apply patch", schema.clone()),
            ToolDefinition::new("read_file", "Read file", schema.clone()),
            ToolDefinition::new("list_dir", "List dir", schema.clone()),
            ToolDefinition::new("run_shell", "Run shell", schema.clone()),
            ToolDefinition::new("list", "List resources", schema.clone()),
            ToolDefinition::new("web_fetch", "Fetch URL", schema.clone()),
            ToolDefinition::new("web_search", "Search web", schema.clone()),
            ToolDefinition::new("browser", "Browser", schema.clone()),
            ToolDefinition::new("schedule", "Schedule", schema.clone()),
            ToolDefinition::new("subscribe", "Subscribe", schema.clone()),
            ToolDefinition::new("generate_image", "Generate image", schema.clone()),
            ToolDefinition::new("gmail", "Gmail", schema.clone()),
            ToolDefinition::new("spawn_agent", "Spawn agent", schema.clone()),
            ToolDefinition::new("computer_use", "Computer use", schema.clone()),
            ToolDefinition::new("meetings", "Meetings", schema.clone()),
        ]
    }

    #[test]
    fn questions_about_a_call_load_the_meetings_tool_and_code_work_does_not() {
        let has_meetings = |message: &str| {
            filter_tools_by_relevance(
                make_test_tools(),
                message,
                &HashSet::new(),
                &ToolProfile::Full.groups(),
            )
            .iter()
            .any(|t| t.function.name == "meetings")
        };
        for message in [
            "what did we decide in standup?",
            "Summarise my 1:1 with Jae",
            "who was on the call this morning",
            "What were the action items?\n\n(About the meeting \"Tiger Sync\", meeting id mtg_1.)",
        ] {
            assert!(has_meetings(message), "{message}");
        }
        for message in ["fix the parser bug", "schedule a reminder for 5pm"] {
            assert!(!has_meetings(message), "{message}");
        }
    }

    /// The regression this group exists for: a request for a screenshot of
    /// a desktop window used to drop `computer_use` because the tool lived
    /// under `Media`, whose hints are all about image generation. The model
    /// then fell back to shell `screencapture` and never saw the tool.
    #[test]
    fn filter_tools_keeps_computer_use_for_desktop_requests() {
        let profile_groups = ToolProfile::Full.groups();
        let recent = HashSet::new();
        for message in [
            "Use computer use to take a screenshot of the terminal window and tell me what it shows.",
            "Click the Save button in TextEdit",
            "What is on my screen right now?",
            "open Calculator and type 2+2",
        ] {
            let filtered =
                filter_tools_by_relevance(make_test_tools(), message, &recent, &profile_groups);
            let names: Vec<&str> = filtered.iter().map(|t| t.function.name.as_str()).collect();
            assert!(
                names.contains(&"computer_use"),
                "computer_use must survive relevance filtering for {message:?}: {names:?}"
            );
        }
        // And it must still be dropped when nothing points at the desktop.
        // Hints are substring matches, so words that merely contain one
        // ("guide", "evacuate", "the application") must not count.
        for message in [
            "fix the bug in main.rs",
            "update the guide in README.md and evacuate the application cache",
        ] {
            let filtered =
                filter_tools_by_relevance(make_test_tools(), message, &recent, &profile_groups);
            assert!(
                !filtered.iter().any(|t| t.function.name == "computer_use"),
                "computer_use must stay conditional for {message:?}"
            );
        }
    }

    /// Every tool name constant in tool_names must appear in the catalog
    /// (primary or alias). Drift means the LLM sees a tool the catalog can't
    /// classify — and vice versa.
    #[test]
    fn tool_name_constants_match_catalog() {
        use crate::tool::names as tool_names;

        let catalog_names: std::collections::HashSet<&str> = PRIMARY_TOOLS
            .iter()
            .chain(ALIAS_TOOLS.iter())
            .map(|(name, _)| *name)
            .collect();

        let constants = [
            tool_names::WRITE_MEMORY,
            tool_names::READ_MEMORY,
            tool_names::MEMORY_SEARCH,
            tool_names::LIST,
            tool_names::APPLY_PATCH,
            tool_names::RUN_SHELL,
            tool_names::READ_FILE,
            tool_names::LIST_DIR,
            tool_names::PUBLISH_FILE,
            tool_names::WEB_FETCH,
            tool_names::WEB_SEARCH,
            tool_names::SCHEDULE,
            tool_names::MANAGE_TASKS,
            tool_names::MANAGE_CRON,
            tool_names::SUBSCRIBE,
            tool_names::BROWSER,
            tool_names::GENERATE_IMAGE,
            tool_names::TEXT_TO_SPEECH,
            tool_names::VISION_ANALYZE,
            tool_names::VIDEO_ANALYZE,
            tool_names::COMPUTER_USE,
            tool_names::REQUEST_USER_INPUT,
            tool_names::APPLY_SKILL_PATCH,
            tool_names::CREATE_CHANNEL,
            tool_names::LIST_SKILLS,
            tool_names::LIST_CHANNELS,
            tool_names::LIST_AGENTS,
            tool_names::SEARCH_TOOLS,
            tool_names::SPAWN_AGENT,
            tool_names::SEND_TO_AGENT,
            tool_names::WAIT_FOR_AGENT,
            tool_names::CLOSE_AGENT,
            tool_names::MANAGE_ROLES,
            tool_names::GMAIL,
            tool_names::GOOGLE_CALENDAR,
            tool_names::NOTION,
            tool_names::LINEAR,
            tool_names::GET_GOAL,
            tool_names::CREATE_GOAL,
            tool_names::UPDATE_GOAL,
            tool_names::MEETINGS,
            tool_names::ARTIFACT,
        ];

        for name in &constants {
            assert!(
                catalog_names.contains(name),
                "tool_names constant '{name}' not found in catalog"
            );
        }

        // Also verify every catalog entry has a matching constant
        for name in &catalog_names {
            assert!(
                constants.contains(name),
                "catalog entry '{name}' has no matching tool_names constant"
            );
        }
    }
}
