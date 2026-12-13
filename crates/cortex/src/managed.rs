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
//! The file is read once per process. A named file that is missing or invalid
//! is an error at every settings access, never a silent fallback to unmanaged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::config::Config;
use crate::settings::config_value_for_key;

/// The environment variable that names the managed config file.
pub const MANAGED_CONFIG_ENV: &str = "BORG_MANAGED_CONFIG";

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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedFile {
    version: u32,
    #[serde(default)]
    settings: BTreeMap<String, serde_json::Value>,
}

impl ManagedSettings {
    /// Parse and validate a managed config document.
    pub fn from_json(text: &str) -> Result<Self> {
        let file: ManagedFile = serde_json::from_str(text)
            .context("managed config is not valid JSON of the expected shape")?;
        if file.version != SUPPORTED_VERSION {
            bail!(
                "managed config version {} is not supported (this build reads version {SUPPORTED_VERSION})",
                file.version
            );
        }
        let defaults = Config::default();
        let mut values = BTreeMap::new();
        for (key, raw) in file.settings {
            if config_value_for_key(&defaults, &key).is_none() {
                bail!("managed config names an unknown setting: {key}");
            }
            let value =
                stored_form(&raw).with_context(|| format!("managed config value for {key}"))?;
            Config::default()
                .apply_setting(&key, &value)
                .with_context(|| format!("managed config value for {key} is invalid"))?;
            values.insert(key, value);
        }
        Ok(Self { values })
    }

    /// Read and validate the file at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read managed config {}", path.display()))?;
        Self::from_json(&text).with_context(|| format!("managed config {}", path.display()))
    }

    /// The managed value of `key`, if it is managed.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn is_managed(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// Every managed key and value, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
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
    /// keys `rows` lacks. The result keeps `rows`' key order.
    pub fn overlay(&self, rows: Vec<(String, String, i64)>) -> Vec<(String, String, i64)> {
        if self.values.is_empty() {
            return rows;
        }
        let mut seen = std::collections::HashSet::new();
        let mut out: Vec<(String, String, i64)> = rows
            .into_iter()
            .map(|(key, value, updated_at)| match self.values.get(&key) {
                Some(managed) => {
                    seen.insert(key.clone());
                    (key, managed.clone(), updated_at)
                }
                None => (key, value, updated_at),
            })
            .collect();
        out.extend(
            self.values
                .iter()
                .filter(|(k, _)| !seen.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone(), 0)),
        );
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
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

fn load_from_env() -> Result<Option<Arc<ManagedSettings>>> {
    let Some(path) = std::env::var_os(MANAGED_CONFIG_ENV) else {
        return Ok(None);
    };
    if path.is_empty() {
        bail!("{MANAGED_CONFIG_ENV} is set but empty");
    }
    let path = PathBuf::from(path);
    let managed = ManagedSettings::load(&path)?;
    tracing::info!(
        path = %path.display(),
        keys = managed.values.len(),
        "managed settings loaded"
    );
    Ok(Some(Arc::new(managed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<ManagedSettings> {
        ManagedSettings::from_json(text)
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
