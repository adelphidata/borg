//! Managed settings: values an organization sets for a Borg it runs, which
//! nobody using that Borg can change.
//!
//! `BORG_MANAGED_CONFIG` names a JSON file:
//!
//! ```json
//! { "version": 1, "settings": { "browser.enabled": false, "tools.policy.profile": "minimal" } }
//! ```
//!
//! Every key is a registry setting and every value must pass the same
//! validation a write does, so a typo fails the start instead of leaving the
//! setting it meant to lock open. The values sit above the settings table:
//! [`crate::db::Database`] answers a read of a managed key with the managed
//! value and refuses a write that would change it. Enforcing it in the
//! database layer, not in one service, is what covers every path that writes
//! a setting: the admin API, MCP server edits, onboarding and the CLI.
//!
//! `defaults` holds values the organization starts a Borg on but does not
//! lock. A default fills a setting while it is empty, stored or not, and the
//! person's own value replaces it. Only `model` takes one, and only with
//! `provider` locked: a model belongs to its provider, and on a custom
//! endpoint (no catalog default) an empty model is never a choice the person
//! made:
//!
//! ```json
//! { "version": 1, "settings": { "provider": "custom" }, "defaults": { "model": "claude-sonnet-5-5" } }
//! ```
//!
//! The file is read once per process. A named file that is missing or invalid
//! is an error at every settings access, never a silent fallback to unmanaged.
//!
//! A `hosted` block makes this a Borg an organization runs for one person,
//! reached only through its web UI behind the organization's sign-in:
//!
//! ```json
//! { "version": 1,
//!   "hosted": {
//!     "owner_header": "x-borg-owner",
//!     "platform": { "url": "http://control:8001", "token_file": "/var/run/secrets/adelphi/token" }
//!   },
//!   "settings": { } }
//! ```
//!
//! With `platform`, the Borg's home lives on the platform: at start it asks
//! for its KEK passphrase and its latest snapshot, and it uploads a new
//! snapshot when its home's content has changed and again when it stops.
//!
//! The owner is not in the file, which is shared by every hosted Borg: it is
//! the pod's own `BORG_HOSTED_OWNER`. The gateway then serves only the web UI
//! and health checks, accepts a request only when `owner_header` names the
//! owner, and the daemon refuses the RPCs that would reach past the
//! organization's controls.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::config::Config;
use crate::settings::config_value_for_key;

/// The environment variable that names the managed config file.
pub const MANAGED_CONFIG_ENV: &str = "BORG_MANAGED_CONFIG";

/// The environment variable that names a hosted Borg's owner.
pub const HOSTED_OWNER_ENV: &str = "BORG_HOSTED_OWNER";

/// The only file format this build reads.
const SUPPORTED_VERSION: u32 = 1;

/// A write to a managed setting that would change its value.
#[derive(Debug, thiserror::Error)]
#[error("{key} is managed by your organization and cannot be changed here")]
pub struct ManagedSettingRefused {
    pub key: String,
}

/// The managed settings of this process, keyed by setting name, each value
/// in the same string form the settings table stores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedSettings {
    values: BTreeMap<String, String>,
    /// Values that fill a setting while it is empty, never locked.
    defaults: BTreeMap<String, String>,
    hosted: Option<HostedSurface>,
}

/// How a hosted Borg is reached: only through its web UI, by its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedSurface {
    /// The signed-in identity this Borg belongs to.
    pub owner: String,
    /// The request header, lowercase, that names the signed-in identity of a
    /// request. Whatever fronts the Borg sets it from a verified token and
    /// strips any copy a client sent.
    pub owner_header: String,
    /// Where this Borg's home is kept, when the platform keeps it.
    pub platform: Option<HostedPlatform>,
}

/// The platform that runs a hosted Borg and keeps its home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedPlatform {
    /// Base URL of the platform's control API.
    pub url: String,
    /// The file holding this Borg's workload token, re-read for every call
    /// because the kubelet rotates it.
    pub token_file: PathBuf,
    /// The least time between two snapshots of a changing home.
    pub snapshot_interval: std::time::Duration,
}

/// The settings a managed config may give a default: those whose empty
/// value means "not chosen yet", never a choice the person made.
const DEFAULTABLE: &[&str] = &["model"];

/// The settings the owner of a hosted Borg may change: how the conversation
/// behaves and who they are, nothing that reaches the host, the network or
/// the organization's controls. Entries are setting keys as a write sends
/// them, not config field paths. An entry ending in `.` covers its section.
const OWNER_SETTINGS: &[&str] = &[
    "conversation.",
    "user.",
    "ui.notify_on_complete",
    "model",
    "llm.thinking",
    "heartbeat.interval",
    "heartbeat.cron",
    "heartbeat.quiet_hours_start",
    "heartbeat.quiet_hours_end",
    "memory.active_injection.",
    "artifacts.enabled",
];

impl HostedSurface {
    /// True when `value`, the owner header of a request, names the owner.
    pub fn is_owner(&self, value: Option<&str>) -> bool {
        value.is_some_and(|v| v == self.owner)
    }

    /// Whether the owner may change `key` here. Default deny: a setting
    /// added later stays the organization's until it is listed.
    pub fn owner_may_change(&self, key: &str) -> bool {
        OWNER_SETTINGS
            .iter()
            .any(|entry| match entry.strip_suffix('.') {
                Some(section) => key
                    .strip_prefix(section)
                    .is_some_and(|rest| rest.starts_with('.')),
                None => key == *entry,
            })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedFile {
    version: u32,
    #[serde(default)]
    hosted: Option<HostedFile>,
    #[serde(default)]
    settings: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    defaults: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostedFile {
    owner_header: String,
    #[serde(default)]
    platform: Option<PlatformFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlatformFile {
    url: String,
    token_file: PathBuf,
    #[serde(default = "default_snapshot_interval_secs")]
    snapshot_interval_secs: u64,
}

fn default_snapshot_interval_secs() -> u64 {
    60
}

impl ManagedSettings {
    /// Parse and validate a managed config document. `owner` is the hosted
    /// owner, required when the document has a `hosted` block.
    pub fn from_json(text: &str, owner: Option<&str>) -> Result<Self> {
        let file: ManagedFile = serde_json::from_str(text)
            .context("managed config is not valid JSON of the expected shape")?;
        if file.version != SUPPORTED_VERSION {
            bail!(
                "managed config version {} is not supported (this build reads version {SUPPORTED_VERSION})",
                file.version
            );
        }
        let hosted = file.hosted.map(|h| hosted_surface(h, owner)).transpose()?;
        let mut values = BTreeMap::new();
        for (key, raw) in file.settings {
            let value = validated(&key, &raw)?;
            values.insert(key, value);
        }
        let mut defaults = BTreeMap::new();
        for (key, raw) in file.defaults {
            if !DEFAULTABLE.contains(&key.as_str()) {
                bail!("managed config cannot give {key} a default; only {DEFAULTABLE:?} take one");
            }
            let value = validated(&key, &raw)?;
            if values.contains_key(&key) {
                bail!("managed config both locks {key} and gives it a default");
            }
            if key == "model" && !values.contains_key("provider") {
                bail!("managed config default for model needs provider locked: a model belongs to its provider");
            }
            if value.is_empty() {
                bail!("managed config default for {key} is empty");
            }
            defaults.insert(key, value);
        }
        Ok(Self {
            values,
            defaults,
            hosted,
        })
    }

    /// Read and validate the file at `path`.
    pub fn load(path: &Path, owner: Option<&str>) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read managed config {}", path.display()))?;
        Self::from_json(&text, owner).with_context(|| format!("managed config {}", path.display()))
    }

    /// How this Borg is reached when it is hosted for one person.
    pub fn hosted(&self) -> Option<&HostedSurface> {
        self.hosted.as_ref()
    }

    /// The managed value of `key`, if it is managed.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn is_managed(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// The organization's default for `key`, which fills it while it is empty.
    pub fn default_for(&self, key: &str) -> Option<&str> {
        self.defaults.get(key).map(String::as_str)
    }

    /// Refuse a write of `value` to `key` when `key` is managed and the write
    /// would change it. Writing the managed value back is allowed and has no
    /// effect, so internal code that stores the effective value it just read
    /// keeps working.
    pub fn check_write(&self, key: &str, value: Option<&str>) -> Result<(), ManagedSettingRefused> {
        match self.get(key) {
            Some(managed) if value != Some(managed) => Err(ManagedSettingRefused {
                key: key.to_string(),
            }),
            _ => Ok(()),
        }
    }

    /// Replace the value of every managed key in `rows`, and add the managed
    /// keys `rows` lacks. A default fills its key when the row is empty or
    /// missing. The result is in key order.
    pub fn overlay(&self, rows: Vec<(String, String, i64)>) -> Vec<(String, String, i64)> {
        let mut merged: BTreeMap<String, (String, i64)> = rows
            .into_iter()
            .map(|(key, value, updated_at)| (key, (value, updated_at)))
            .collect();
        for (key, default) in &self.defaults {
            let row = merged
                .entry(key.clone())
                .or_insert_with(|| (String::new(), 0));
            if row.0.is_empty() {
                row.0.clone_from(default);
            }
        }
        for (key, managed) in &self.values {
            merged
                .entry(key.clone())
                .and_modify(|row| row.0.clone_from(managed))
                .or_insert_with(|| (managed.clone(), 0));
        }
        merged
            .into_iter()
            .map(|(key, (value, updated_at))| (key, value, updated_at))
            .collect()
    }
}

/// The stored form of `raw` for registry setting `key`, refused when the key
/// is unknown or a write of the value would fail.
fn validated(key: &str, raw: &serde_json::Value) -> Result<String> {
    let mut defaults = Config::default();
    if config_value_for_key(&defaults, key).is_none() {
        bail!("managed config names an unknown setting: {key}");
    }
    let value = stored_form(raw).with_context(|| format!("managed config value for {key}"))?;
    defaults
        .apply_setting(key, &value)
        .with_context(|| format!("managed config value for {key} is invalid"))?;
    Ok(value)
}

fn hosted_surface(file: HostedFile, owner: Option<&str>) -> Result<HostedSurface> {
    let owner = owner
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .ok_or_else(|| anyhow!("a hosted Borg needs its owner in {HOSTED_OWNER_ENV}"))?;
    let header = file.owner_header.trim().to_ascii_lowercase();
    if reqwest::header::HeaderName::from_bytes(header.as_bytes()).is_err() {
        bail!(
            "hosted.owner_header {:?} is not a header name",
            file.owner_header
        );
    }
    if matches!(header.as_str(), "authorization" | "cookie" | "host") {
        bail!("hosted.owner_header cannot be {header}");
    }
    let platform = file
        .platform
        .map(|p| {
            let url = p.url.trim().trim_end_matches('/').to_string();
            crate::config::mcp_store::validate_http_url(&url)
                .with_context(|| format!("hosted.platform.url {url:?}"))?;
            if p.snapshot_interval_secs == 0 {
                bail!("hosted.platform.snapshot_interval_secs must be at least 1");
            }
            Ok(HostedPlatform {
                url,
                token_file: p.token_file,
                snapshot_interval: std::time::Duration::from_secs(p.snapshot_interval_secs),
            })
        })
        .transpose()?;
    Ok(HostedSurface {
        owner: owner.to_string(),
        owner_header: header,
        platform,
    })
}

/// A JSON value in the string form the settings table stores: a string as
/// itself, a boolean or number as its literal, a list or object as compact
/// JSON.
fn stored_form(raw: &serde_json::Value) -> Result<String> {
    use serde_json::Value;
    Ok(match raw {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(raw)?,
        Value::Null => bail!("null is not a value; leave the setting out instead"),
    })
}

static PROCESS_MANAGED: OnceLock<Result<Option<Arc<ManagedSettings>>, String>> = OnceLock::new();

/// The managed settings of this process: `None` when `BORG_MANAGED_CONFIG` is
/// unset, an error when it names a file that cannot be used. Read once.
pub fn current() -> Result<Option<Arc<ManagedSettings>>> {
    PROCESS_MANAGED
        .get_or_init(|| load_from_env().map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(|e| anyhow!(e))
}

/// How this process is reached when it is a hosted Borg: `None` when it is
/// not, an error when its managed config cannot be used.
pub fn hosted() -> Result<Option<HostedSurface>> {
    Ok(current()?.and_then(|m| m.hosted().cloned()))
}

fn load_from_env() -> Result<Option<Arc<ManagedSettings>>> {
    let Some(path) = std::env::var_os(MANAGED_CONFIG_ENV) else {
        return Ok(None);
    };
    if path.is_empty() {
        bail!("{MANAGED_CONFIG_ENV} is set but empty");
    }
    let path = PathBuf::from(path);
    let owner = std::env::var(HOSTED_OWNER_ENV).ok();
    let managed = ManagedSettings::load(&path, owner.as_deref())?;
    tracing::info!(
        path = %path.display(),
        keys = managed.values.len(),
        hosted = managed.hosted.is_some(),
        "managed settings loaded"
    );
    Ok(Some(Arc::new(managed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<ManagedSettings> {
        ManagedSettings::from_json(text, None)
    }

    #[test]
    fn a_hosted_block_needs_an_owner_and_a_plain_header() {
        let doc = r#"{"version":1,"hosted":{"owner_header":"X-Borg-Owner"}}"#;
        let err = ManagedSettings::from_json(doc, None).unwrap_err();
        assert!(err.to_string().contains(HOSTED_OWNER_ENV), "{err}");
        assert!(ManagedSettings::from_json(doc, Some("  ")).is_err());

        let m = ManagedSettings::from_json(doc, Some("user-1")).unwrap();
        let hosted = m.hosted().unwrap();
        assert_eq!(hosted.owner_header, "x-borg-owner");
        assert!(hosted.is_owner(Some("user-1")));
        assert!(!hosted.is_owner(Some("user-2")));
        assert!(!hosted.is_owner(None));

        for bad in ["", "x borg", "authorization", "x:y"] {
            let doc = format!(r#"{{"version":1,"hosted":{{"owner_header":"{bad}"}}}}"#);
            assert!(
                ManagedSettings::from_json(&doc, Some("u")).is_err(),
                "{bad:?}"
            );
        }
        assert!(parse(r#"{"version":1}"#).unwrap().hosted().is_none());
        assert!(hosted.platform.is_none());
    }

    #[test]
    fn a_hosted_owner_changes_preferences_and_nothing_that_reaches_the_host() {
        let doc = r#"{"version":1,"hosted":{"owner_header":"x-o"}}"#;
        let m = ManagedSettings::from_json(doc, Some("u")).unwrap();
        let hosted = m.hosted().unwrap();
        for key in [
            "conversation.show_thinking",
            "user.timezone",
            "model",
            "llm.thinking",
            "heartbeat.interval",
            "heartbeat.quiet_hours_end",
            "memory.active_injection.top_k",
        ] {
            assert!(hosted.owner_may_change(key), "{key}");
        }
        for key in [
            "security.host_commands",
            "security.blocked_paths",
            "sandbox.enabled",
            "mcp.servers",
            "plugins.enabled",
            "hooks.enabled",
            "ui.shell_mode_enabled",
            "llm.base_url",
            "modelx",
            "provider",
            "memory.honcho.base_url",
            "heartbeat.pre_run_command",
            "heartbeat.channels",
            "conversationx.y",
            "user",
            "",
        ] {
            assert!(!hosted.owner_may_change(key), "{key}");
        }
    }

    /// The list holds the keys a write sends, never config field paths:
    /// `llm.model` (the field behind `model`) matched no write, and every
    /// model change from a hosted owner was refused.
    #[test]
    fn every_owner_setting_names_a_setting_key() {
        let config = crate::config::Config::default();
        for entry in OWNER_SETTINGS {
            let known = match entry.strip_suffix('.') {
                Some(_) => crate::settings::SETTING_REGISTRY
                    .iter()
                    .any(|(key, _)| key.starts_with(entry)),
                None => crate::settings::config_value_for_key(&config, entry).is_some(),
            };
            assert!(known, "{entry} names no setting key");
        }
    }

    #[test]
    fn a_hosted_platform_names_an_http_url_and_a_token_file() {
        let doc = r#"{"version":1,"hosted":{"owner_header":"x-o","platform":
            {"url":"http://control:8001/","token_file":"/var/run/t"}}}"#;
        let m = ManagedSettings::from_json(doc, Some("u")).unwrap();
        let platform = m.hosted().unwrap().platform.as_ref().unwrap();
        assert_eq!(platform.url, "http://control:8001");
        assert_eq!(platform.token_file, PathBuf::from("/var/run/t"));
        assert_eq!(platform.snapshot_interval.as_secs(), 60);

        let bad = r#"{"version":1,"hosted":{"owner_header":"x-o","platform":
            {"url":"control:8001","token_file":"/t"}}}"#;
        assert!(ManagedSettings::from_json(bad, Some("u")).is_err());
    }

    #[test]
    fn values_take_the_stored_string_form() {
        let m = parse(
            r#"{"version":1,"settings":{
                "browser.enabled": false,
                "tools.policy.profile": "minimal",
                "heartbeat.min_interval_secs": 120,
                "tools.policy.deny": ["run_shell", "apply_patch"]
            }}"#,
        )
        .unwrap();
        assert_eq!(m.get("browser.enabled"), Some("false"));
        assert_eq!(m.get("tools.policy.profile"), Some("minimal"));
        assert_eq!(m.get("heartbeat.min_interval_secs"), Some("120"));
        assert_eq!(
            m.get("tools.policy.deny"),
            Some(r#"["run_shell","apply_patch"]"#)
        );
        assert_eq!(m.get("web.enabled"), None);
    }

    #[test]
    fn an_unknown_key_fails_instead_of_leaving_a_setting_open() {
        let err = parse(r#"{"version":1,"settings":{"browser.enabld": false}}"#).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown setting: browser.enabld"),
            "{err:#}"
        );
    }

    #[test]
    fn an_invalid_value_fails() {
        let err = parse(r#"{"version":1,"settings":{"browser.enabled": "maybe"}}"#).unwrap_err();
        assert!(format!("{err:#}").contains("browser.enabled"), "{err:#}");
    }

    #[test]
    fn null_unknown_fields_and_other_versions_fail() {
        assert!(parse(r#"{"version":1,"settings":{"browser.enabled": null}}"#).is_err());
        assert!(parse(r#"{"version":1,"settings":{},"extra":1}"#).is_err());
        let err = parse(r#"{"version":2,"settings":{}}"#).unwrap_err();
        assert!(err.to_string().contains("version 2"), "{err}");
        assert!(parse(r#"{"settings":{}}"#).is_err());
    }

    #[test]
    fn only_a_write_that_changes_a_managed_value_is_refused() {
        let m = parse(r#"{"version":1,"settings":{"browser.enabled": false}}"#).unwrap();
        assert!(m.check_write("browser.enabled", Some("false")).is_ok());
        let refused = m.check_write("browser.enabled", Some("true")).unwrap_err();
        assert_eq!(refused.key, "browser.enabled");
        assert!(m.check_write("browser.enabled", None).is_err());
        assert!(m.check_write("web.enabled", Some("true")).is_ok());
    }

    #[test]
    fn a_default_fills_only_an_empty_row() {
        let m = parse(
            r#"{"version":1,"settings":{"provider":"custom"},"defaults":{"model":"org-model"}}"#,
        )
        .unwrap();
        assert!(!m.is_managed("model"));
        assert!(m.check_write("model", Some("own-model")).is_ok());
        let provider = ("provider".to_string(), "custom".to_string(), 0);
        for (stored, read) in [("", "org-model"), ("own-model", "own-model")] {
            let rows = vec![("model".to_string(), stored.to_string(), 5)];
            assert_eq!(
                m.overlay(rows),
                vec![("model".to_string(), read.to_string(), 5), provider.clone()]
            );
        }
        assert_eq!(
            m.overlay(Vec::new()),
            vec![("model".to_string(), "org-model".to_string(), 0), provider]
        );
    }

    #[test]
    fn a_default_is_refused_where_empty_is_not_unset() {
        for (doc, says) in [
            (
                r#"{"version":1,"defaults":{"browser.enabled":false}}"#,
                "cannot give browser.enabled",
            ),
            (
                r#"{"version":1,"settings":{"provider":"custom"},"defaults":{"llm.aux":"auto"}}"#,
                "cannot give llm.aux",
            ),
            (
                r#"{"version":1,"defaults":{"model":"a"}}"#,
                "needs provider locked",
            ),
            (
                r#"{"version":1,"settings":{"provider":"custom"},"defaults":{"model":""}}"#,
                "is empty",
            ),
            (
                r#"{"version":1,"settings":{"model":"a"},"defaults":{"model":"b"}}"#,
                "both locks",
            ),
            (
                r#"{"version":1,"defaults":{"llm.model":"a"}}"#,
                "cannot give llm.model",
            ),
        ] {
            let err = format!("{:#}", parse(doc).unwrap_err());
            assert!(err.contains(says), "{doc}: {err}");
        }
    }

    #[test]
    fn overlay_replaces_and_adds_in_key_order() {
        let m =
            parse(r#"{"version":1,"settings":{"browser.enabled": false, "web.enabled": false}}"#)
                .unwrap();
        let rows = vec![
            ("a.key".to_string(), "1".to_string(), 5),
            ("browser.enabled".to_string(), "true".to_string(), 7),
        ];
        assert_eq!(
            m.overlay(rows),
            vec![
                ("a.key".to_string(), "1".to_string(), 5),
                ("browser.enabled".to_string(), "false".to_string(), 7),
                ("web.enabled".to_string(), "false".to_string(), 0),
            ]
        );
    }
}
