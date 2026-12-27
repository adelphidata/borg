//! Small typed judgments from a decision model.
//!
//! A decision model answers a question about some state with a number, not
//! with prose: the probability that a statement holds, one of a set with the
//! odds of each, or a place on a described scale. Code asks, and code
//! decides what an answer is worth: nothing here acts on one.
//!
//! No part of Borg needs a decision model. A caller that gets
//! `Ok(None)` from [`Client::from_config`], or an error from
//! [`DecisionBackend::ask`], does its work by fixed rules.

mod http;

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::config::Config;
use crate::media::provider_info::ProviderInfo;

pub use http::Client;

/// One thing to judge about the state.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    /// Whether a statement holds. Word it so that a high answer means yes.
    Noul { instructions: String },
    /// One of a set. Each option is its name and what it means.
    Choice {
        instructions: String,
        options: Vec<(String, String)>,
    },
    /// A place on a scale. Each level describes a situation, lowest first.
    Score {
        instructions: String,
        levels: Vec<String>,
    },
}

/// What the model made of a question.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The probability of yes, 0 to 1.
    Noul { yes: f64 },
    Choice {
        /// The likeliest option.
        choice: String,
        /// How far the odds lean to it, 0 to 1.
        confidence: f64,
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        /// The mean of the levels by their odds: 0 is the first level, and a
        /// value between two levels is common.
        score: f64,
        confidence: f64,
        /// How many levels the scale had, so `score` can be read as a share.
        levels: usize,
    },
}

impl Answer {
    /// The probability of yes, for a `Noul`.
    pub fn yes(&self) -> Option<f64> {
        match self {
            Self::Noul { yes } => Some(*yes),
            _ => None,
        }
    }

    /// The place on the scale as a share of it, 0 to 1, for a `Score`.
    pub fn share(&self) -> Option<f64> {
        match self {
            Self::Score { score, levels, .. } if *levels > 1 => {
                Some((score / (*levels - 1) as f64).clamp(0.0, 1.0))
            }
            _ => None,
        }
    }

    /// The option and how sure the model is of it, for a `Choice`.
    pub fn choice(&self) -> Option<(&str, f64)> {
        match self {
            Self::Choice {
                choice, confidence, ..
            } => Some((choice, *confidence)),
            _ => None,
        }
    }
}

/// The answers to one request.
#[derive(Debug, Clone, PartialEq)]
pub struct Judgments {
    /// By the name each question was asked under. Every question has one.
    pub answers: BTreeMap<String, Answer>,
    pub provider: String,
    /// The model that answered, which an alias does not tell.
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub latency: Duration,
}

impl Judgments {
    /// The request as the usage log counts it.
    pub fn usage(&self) -> crate::llm::UsageData {
        crate::llm::UsageData {
            prompt_tokens: self.input_tokens,
            completion_tokens: self.output_tokens,
            total_tokens: self.input_tokens.saturating_add(self.output_tokens),
            provider: self.provider.clone(),
            model: self.model.clone(),
            duration_ms: Some(self.latency.as_millis() as u64),
            ..Default::default()
        }
    }
}

/// Why there is no judgment. Each is said to a person or to the model as it
/// is, so each names what to do.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DecisionError {
    #[error("unknown decision model provider '{0}'")]
    UnknownProvider(String),
    #[error("the decision model needs an API key")]
    NoKey,
    #[error("the custom decision model needs an address")]
    NoAddress,
    #[error("the address of the decision model must start with https://, or be on this machine or network")]
    BadAddress,
    #[error("outbound calls are off, and the decision model is not on this machine or network")]
    AirGapped,
    #[error("the decision model did not answer in {0} ms")]
    Timeout(u64),
    #[error("the decision model did not accept the API key")]
    KeyRefused,
    #[error("the decision model is busy (status {0})")]
    Busy(u16),
    /// `detail` is what the provider said. It is logged and not shown: it
    /// is text from another machine, and these words go to a model.
    #[error("the decision model refused the request (status {status})")]
    Refused { status: u16, detail: String },
    #[error("could not reach the decision model: {0}")]
    Transport(String),
    #[error("the decision model sent an answer that cannot be read: {0}")]
    Malformed(String),
}

/// Something that answers questions about a state.
#[async_trait]
pub trait DecisionBackend: Send + Sync {
    /// What answers: the provider and the model. Two backends that would
    /// answer alike say the same, so an answer can be kept for the next ask.
    fn identity(&self) -> String;

    /// Every question gets an answer of its own kind, or the call fails as a
    /// whole. Questions cannot see one another's answers.
    async fn ask(
        &self,
        state: &Value,
        questions: &BTreeMap<String, Question>,
    ) -> Result<Judgments, DecisionError>;
}

/// A service that hosts a decision model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionProvider {
    pub info: ProviderInfo,
    /// What the saved key is filed under. Not always `info.id`: `custom` is
    /// also the name of a chat provider, whose key must not go here.
    pub key_id: &'static str,
    /// Whether a call without a key is refused before it is made.
    pub key_required: bool,
    /// Whether the person names the address (`decision.base_url`).
    pub needs_base_url: bool,
}

const PROVIDERS: &[DecisionProvider] = &[
    DecisionProvider {
        info: ProviderInfo {
            key_env: &["TYPESAFE_API_KEY"],
            key_url: "https://typesafe.ai",
            base_url: "https://api.typesafe.ai",
            // A pinned model: thresholds are tuned against one, and an alias
            // moves under them.
            default_model: "jev-1.16.0",
            ..ProviderInfo::new("typesafe", "TypeSafe")
        },
        key_id: "typesafe",
        key_required: true,
        needs_base_url: false,
    },
    // The same wire format at an address of the person's own.
    DecisionProvider {
        info: ProviderInfo {
            key_env: &["DECISION_API_KEY"],
            // Many models a person runs themselves ask for none.
            key_label: "API key (optional)",
            ..ProviderInfo::new("custom", "Custom")
        },
        key_id: "decision-custom",
        key_required: false,
        needs_base_url: true,
    },
];

/// Every provider, in the order a picker shows them.
pub fn providers() -> impl Iterator<Item = &'static DecisionProvider> {
    PROVIDERS.iter()
}

/// The provider `id` names, whatever its case.
pub fn provider(id: &str) -> Option<&'static DecisionProvider> {
    crate::media::provider_info::find(PROVIDERS, id.trim(), |row| &row.info)
}

impl DecisionProvider {
    /// The key to send: the `decision.api_key` setting, else the provider's
    /// environment variable, else the key saved in the apps.
    pub fn api_key(&self, config: &Config) -> Option<String> {
        if let Some(secret) = &config.decision.api_key {
            match secret.resolve() {
                Ok(key) if !key.trim().is_empty() => return Some(key),
                Ok(_) => {}
                Err(e) => tracing::warn!("decision.api_key could not be read: {e}"),
            }
        }
        config.resolve_provider_key(self.key_id, self.info.key_env)
    }

    /// Whether a key is named anywhere, with no secret read: a look that is
    /// cheap enough to take on every turn.
    fn names_a_key(&self, config: &Config) -> bool {
        config.decision.api_key.is_some()
            || config.stored_api_keys.contains_key(self.key_id)
            || self.info.key_env.iter().any(|name| {
                config.credentials.contains_key(*name)
                    || std::env::var(name).is_ok_and(|key| !key.trim().is_empty())
            })
    }
}

/// The provider the settings name and its address. `Ok(None)`: none is asked
/// for.
fn named(
    settings: &crate::config::DecisionConfig,
) -> Result<Option<(&'static DecisionProvider, &str)>, DecisionError> {
    if !settings.enabled() {
        return Ok(None);
    }
    let row = provider(&settings.provider)
        .ok_or_else(|| DecisionError::UnknownProvider(settings.provider.trim().to_owned()))?;
    let base = if row.needs_base_url {
        settings.base_url.trim()
    } else {
        row.info.base_url
    }
    .trim_end_matches('/');
    if base.is_empty() {
        return Err(DecisionError::NoAddress);
    }
    Ok(Some((row, base)))
}

/// Whether the settings name a decision model with what it needs to be
/// asked: a provider, an address, a key where one is required. No address is
/// looked up and no secret is read, so this may be wrong about a model that
/// [`problem`] finds fault with; a caller that asks still gets the fault.
pub fn set_up(config: &Config) -> bool {
    match named(&config.decision) {
        Ok(Some((row, _))) => !row.key_required || row.names_a_key(config),
        _ => false,
    }
}

/// What stands between the settings and a decision model that answers, in
/// words for a person. Empty when one is ready, and when none is asked for.
pub async fn problem(config: &Config) -> String {
    match Client::from_config(config).await {
        Ok(_) => String::new(),
        Err(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_are_told_apart_and_keep_their_keys_apart() {
        let mut ids = std::collections::BTreeSet::new();
        let mut keys = std::collections::BTreeSet::new();
        for row in providers() {
            assert_eq!(row.info.id, row.info.id.to_ascii_lowercase());
            assert!(ids.insert(row.info.id), "{} is listed twice", row.info.id);
            assert!(keys.insert(row.key_id), "{} shares a key", row.info.id);
            assert!(!row.info.key_env.is_empty(), "{}", row.info.id);
            // A provider has an address of its own or asks for one.
            assert_ne!(row.info.base_url.is_empty(), !row.needs_base_url);
            // No chat provider's saved key may be sent to a decision model.
            if let Ok(chat) = row.key_id.parse::<crate::llm::provider::Provider>() {
                panic!("{} is filed under the chat provider {chat}", row.info.id);
            }
        }
        assert_eq!(provider(" TypeSafe ").map(|p| p.info.id), Some("typesafe"));
        assert!(provider("nobody").is_none());
    }

    #[test]
    fn an_answer_is_read_by_its_kind_only() {
        let score = Answer::Score {
            score: 1.5,
            confidence: 0.4,
            levels: 4,
        };
        assert_eq!(score.share(), Some(0.5));
        assert_eq!(score.yes(), None);
        assert_eq!(score.choice(), None);
        // A scale of one level has no share to speak of.
        let flat = Answer::Score {
            score: 0.0,
            confidence: 1.0,
            levels: 1,
        };
        assert_eq!(flat.share(), None);
        assert_eq!(Answer::Noul { yes: 0.9 }.yes(), Some(0.9));
    }
}
