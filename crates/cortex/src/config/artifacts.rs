//! Artifacts: views Borg makes for the person, shown beside the conversation.

use serde::{Deserialize, Serialize};

/// `artifacts.*` settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactsConfig {
    /// Master switch. Off: the `artifact` tool is not offered to the model
    /// and refuses at the dispatcher. What was made before stays readable.
    pub enabled: bool,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}
