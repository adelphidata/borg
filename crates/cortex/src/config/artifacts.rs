//! Artifacts: views and pages Borg makes for the person, shown beside the
//! conversation.

use serde::{Deserialize, Serialize};

/// `artifacts.*` settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactsConfig {
    /// Master switch. Off: the `artifact` tool is not offered to the model
    /// and refuses at the dispatcher. What was made before stays readable.
    pub enabled: bool,
    /// Hosts a page may load from and send to, over https. Empty (the
    /// default): a page has no network. See `artifacts::page::policy`.
    pub page_allowed_hosts: Vec<String>,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            page_allowed_hosts: Vec::new(),
        }
    }
}
