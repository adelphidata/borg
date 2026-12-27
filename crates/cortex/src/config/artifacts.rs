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
    /// Whether the owner may make a link that opens a view for someone with
    /// no account. Off: no link is made, and the links that exist open
    /// nothing until it is on again.
    pub sharing_enabled: bool,
    /// How many days a new link lasts unless the owner picks otherwise.
    /// 0: a new link lasts until it is taken back.
    pub share_default_expiry_days: u32,
    /// Whether the owner may let whoever opens a link ask, in a few words,
    /// for another layout of the data the link shows. It takes a decision
    /// model: no chat model answers a stranger. Off: no link offers it,
    /// whatever the link was made with.
    pub viewer_requests_enabled: bool,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            page_allowed_hosts: Vec::new(),
            sharing_enabled: true,
            share_default_expiry_days: crate::constants::SHARE_DEFAULT_EXPIRY_DAYS,
            viewer_requests_enabled: false,
        }
    }
}
