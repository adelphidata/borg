use serde::{Deserialize, Serialize};

use crate::constants;
use crate::security::secrets_resolve::SecretRef;

/// `decision.*` settings: the decision model Borg may ask for small typed
/// judgments (a yes or no, one of a set, a place on a scale). Off by default;
/// everything that can use one works without it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionConfig {
    /// A row of `decision::providers()`. Empty: no decision model.
    pub provider: String,
    /// Empty: the provider's own default.
    pub model: String,
    /// Where the `custom` provider answers. Other providers have their own.
    pub base_url: String,
    /// How long one question may take. The work it helps goes on without an
    /// answer, so this is short.
    pub timeout_ms: u64,
    /// A key set here wins over the provider's environment variable and the
    /// key saved in the apps.
    pub api_key: Option<SecretRef>,
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            model: String::new(),
            base_url: String::new(),
            timeout_ms: constants::DECISION_TIMEOUT_MS,
            api_key: None,
        }
    }
}

impl DecisionConfig {
    /// Whether a provider is named. It may still lack a key or an address.
    pub fn enabled(&self) -> bool {
        !self.provider.trim().is_empty()
    }
}
