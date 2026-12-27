//! Another layout of a shared view, for whoever opened its link.
//!
//! Somebody with a link and no account types a few words: what they want to
//! see. The decision model judges the columns of the data against those
//! words, and the planner composes a layout from its answers, as it does for
//! the owner. That is all a stranger can make this Borg do:
//!
//! - no chat model reads the words, and no tool runs for them;
//! - the answer is a layout over the data the link already shows, so it
//!   holds nothing the file does not hold;
//! - nothing is saved: the view and its versions stay as they are.
//!
//! With no decision model there is no request box. Fixed rules do not read
//! words, so they would answer every request with the same layout.

use serde_json::Value;

use super::planner::{self, Decision, Source};
use super::spec::ViewSpec;
use super::Kind;
use crate::config::Config;
use crate::db::{ArtifactShareRow, Database};
use crate::decision::DecisionBackend;
use crate::decision::Judgments;

/// The longest request, in characters. A request is a few words.
pub const MAX_REQUEST_CHARS: usize = 200;

/// Whether this Borg lets a link take requests at all: the owner switched
/// it on, and a decision model is set to answer.
pub fn offered(config: &Config) -> bool {
    config.artifacts.viewer_requests_enabled && crate::decision::set_up(config)
}

/// Whether `share`, which shows an artifact of `kind`, takes requests now.
pub fn taken_by(config: &Config, share: &ArtifactShareRow, kind: Kind) -> bool {
    kind == Kind::View && share.allow_requests && offered(config)
}

/// Whether the view in `content` can be laid out for a request at all. One
/// with no data, or with more columns than the decision model is asked
/// about, cannot: a link to it gets no request line, since every request
/// would fail.
pub fn plannable(content: &str) -> bool {
    serde_json::from_str::<ViewSpec>(content)
        .is_ok_and(|view| planner::can_be_judged(&view.datasets))
}

/// Why a request got no layout, in words for whoever asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("Say in a few words what you want to see.")]
    Empty,
    #[error("That is too long. Say it in at most {MAX_REQUEST_CHARS} characters.")]
    TooLong,
    #[error("There is nothing here to lay out another way.")]
    NothingToPlan,
    /// The decision model is not set, cannot be reached or gave no answer.
    /// The reason is for the log, not for a stranger.
    #[error("This cannot be planned right now. Try again later.")]
    NoAnswer(String),
}

/// A layout for one request. It is not a version: nobody keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct Replanned {
    pub widgets: Value,
    pub filters: Value,
}

/// Lay out the view in `content` for `request`, with the decision model the
/// settings name.
pub async fn replan(
    db: &Database,
    config: &Config,
    content: &str,
    request: &str,
) -> Result<Replanned, Refused> {
    let request = asked(request)?;
    let client = match crate::decision::Client::from_config(config).await {
        Ok(Some(client)) => client,
        Ok(None) => return Err(Refused::NoAnswer("no decision model is set".to_owned())),
        Err(e) => return Err(Refused::NoAnswer(e.to_string())),
    };
    let (replanned, judgments) = replan_with(content, request, &client).await?;
    if let Some(judgments) = judgments {
        // The owner pays for what a stranger asked: it goes in the same log.
        crate::agent::Agent::log_usage(db, &judgments.usage(), None, crate::config::CacheTtl::Auto)
            .await;
    }
    Ok(replanned)
}

/// The request as it is judged: trimmed, and neither empty nor long.
fn asked(request: &str) -> Result<&str, Refused> {
    let request = request.trim();
    if request.is_empty() {
        return Err(Refused::Empty);
    }
    if request.chars().count() > MAX_REQUEST_CHARS {
        return Err(Refused::TooLong);
    }
    Ok(request)
}

async fn replan_with(
    content: &str,
    request: &str,
    model: &dyn DecisionBackend,
) -> Result<(Replanned, Option<Judgments>), Refused> {
    let request = asked(request)?;
    let Ok(view) = serde_json::from_str::<ViewSpec>(content) else {
        return Err(Refused::NothingToPlan);
    };
    let plan = planner::plan(request, view.datasets, Decision::On(model)).await;
    match plan.source {
        Source::Judged => {}
        // Rules with a request and a model in hand: no column to judge.
        Source::Rules => return Err(Refused::NothingToPlan),
        Source::Fallback(why) => return Err(Refused::NoAnswer(why)),
    }
    let layout = |part: Result<Value, serde_json::Error>| {
        part.map_err(|e| Refused::NoAnswer(format!("the layout could not be written: {e}")))
    };
    Ok((
        Replanned {
            widgets: layout(serde_json::to_value(&plan.spec.widgets))?,
            filters: layout(serde_json::to_value(&plan.spec.filters))?,
        },
        plan.judgments,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::decision::{Answer, DecisionError, Question};

    /// A decision model that wants one column and splits by another, and
    /// keeps what it was sent.
    struct Wants {
        number: &'static str,
        split: &'static str,
        fails: bool,
        calls: AtomicUsize,
        sent: Mutex<Vec<Value>>,
    }

    impl Wants {
        fn new(number: &'static str, split: &'static str) -> Self {
            Self {
                number,
                split,
                fails: false,
                calls: AtomicUsize::new(0),
                sent: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DecisionBackend for Wants {
        fn identity(&self) -> String {
            format!("wants-{}-by-{}", self.number, self.split)
        }

        async fn ask(
            &self,
            state: &Value,
            questions: &BTreeMap<String, Question>,
        ) -> Result<Judgments, DecisionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.sent.lock().unwrap().push(state.clone());
            if self.fails {
                return Err(DecisionError::Timeout(3000));
            }
            let answers = questions
                .iter()
                .map(|(name, question)| {
                    let names = |column: &str, text: &str| text.contains(&format!("`{column}`"));
                    let answer = match question {
                        Question::Noul { instructions } => Answer::Noul {
                            yes: if names(self.split, instructions) {
                                0.95
                            } else {
                                0.02
                            },
                        },
                        Question::Score {
                            instructions,
                            levels,
                        } => Answer::Score {
                            score: if names(self.number, instructions) {
                                (levels.len() - 1) as f64
                            } else {
                                0.0
                            },
                            confidence: 0.9,
                            levels: levels.len(),
                        },
                        Question::Choice { options, .. } => Answer::Choice {
                            choice: options[0].0.clone(),
                            confidence: 0.0,
                            probabilities: BTreeMap::new(),
                        },
                    };
                    (name.clone(), answer)
                })
                .collect();
            Ok(Judgments {
                answers,
                provider: "recorded".to_owned(),
                model: "recorded-1".to_owned(),
                input_tokens: 400,
                output_tokens: 8,
                latency: std::time::Duration::from_millis(30),
            })
        }
    }

    /// A view as it is stored: checked, then written.
    fn stored(datasets: Value) -> String {
        let datasets = serde_json::from_value(datasets).unwrap();
        serde_json::to_string(&ViewSpec::tables_of(datasets)).unwrap()
    }

    /// A stored view: sales with two numbers and two ways to split them.
    fn sales() -> String {
        stored(json!({ "sales": {
            "columns": [
                { "id": "region", "label": "Region", "type": "text" },
                { "id": "channel", "label": "Channel", "type": "text" },
                { "id": "revenue", "label": "Revenue", "type": "number" },
                { "id": "units", "label": "Units", "type": "number" },
            ],
            "rows": [
                ["East", "Online", 1200, 3], ["West", "Retail", 800, 2],
                ["North", "Online", 650, 2], ["East", "Retail", 400, 1],
            ],
        } }))
    }

    /// The charts of a layout as (x, y column) pairs.
    fn charts(replanned: &Replanned) -> Vec<(String, String)> {
        replanned
            .widgets
            .as_array()
            .unwrap()
            .iter()
            .filter(|widget| widget["type"] == "chart")
            .map(|widget| {
                (
                    widget["x"].as_str().unwrap_or_default().to_owned(),
                    widget["y"]["column"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn the_words_of_a_request_decide_the_layout_and_the_rows_stay_home() {
        let model = Wants::new("units", "channel");
        let (replanned, judgments) = replan_with(&sales(), "  units by channel ", &model)
            .await
            .unwrap();
        assert_eq!(
            charts(&replanned),
            [("channel".to_owned(), "units".to_owned())]
        );
        // The call was paid for, so its cost comes back to be logged.
        assert_eq!(judgments.unwrap().input_tokens, 400);

        // Other words over the same data: another layout.
        let other = Wants::new("revenue", "region");
        let (replanned, _) = replan_with(&sales(), "revenue by region", &other)
            .await
            .unwrap();
        assert_eq!(
            charts(&replanned),
            [("region".to_owned(), "revenue".to_owned())]
        );

        // The model was sent the request and the shape of the data: the
        // columns and a few values of each, never the rows. The last row's
        // revenue is not among them.
        let sent = model.sent.lock().unwrap()[0].to_string();
        assert!(sent.contains("units by channel"), "{sent}");
        assert!(sent.contains("1200") && !sent.contains("400"), "{sent}");
    }

    #[tokio::test]
    async fn a_layout_holds_only_widgets_over_the_data_the_view_has() {
        let model = Wants::new("revenue", "region");
        let (replanned, _) = replan_with(&sales(), "revenue by region", &model)
            .await
            .unwrap();
        // It passes the check a layout the agent wrote must pass.
        let view: ViewSpec = serde_json::from_str(&sales()).unwrap();
        let checked = ViewSpec::check(view.datasets, &replanned.widgets, Some(&replanned.filters));
        assert!(
            checked.is_ok(),
            "{:?}",
            checked.err().map(|f| f.to_string())
        );
        for widget in replanned.widgets.as_array().unwrap() {
            assert!(
                widget.get("dataset").is_none() || widget["dataset"] == "sales",
                "{widget}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_that_is_empty_or_long_never_reaches_the_model() {
        let model = Wants::new("units", "channel");
        for (request, why) in [
            ("", Refused::Empty),
            ("   \n", Refused::Empty),
            (&*"a".repeat(MAX_REQUEST_CHARS + 1), Refused::TooLong),
        ] {
            let refused = replan_with(&sales(), request, &model).await;
            assert_eq!(refused.unwrap_err(), why);
        }
        // The length is counted in characters.
        let longest = "é".repeat(MAX_REQUEST_CHARS);
        assert!(replan_with(&sales(), &longest, &model).await.is_ok());
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn no_answer_is_no_layout_and_the_reason_stays_out_of_the_words() {
        let mut model = Wants::new("units", "channel");
        model.fails = true;
        let failed = replan_with(&sales(), "units by channel, please", &model)
            .await
            .unwrap_err();
        assert!(
            matches!(&failed, Refused::NoAnswer(why) if !why.is_empty()),
            "{failed:?}"
        );
        assert_eq!(
            failed.to_string(),
            "This cannot be planned right now. Try again later."
        );
    }

    #[tokio::test]
    async fn a_page_or_a_view_with_no_data_has_nothing_to_plan() {
        let model = Wants::new("units", "channel");
        let no_data = stored(json!({}));
        for content in ["<h1>a page</h1>", no_data.as_str()] {
            assert_eq!(
                replan_with(content, "anything", &model).await.unwrap_err(),
                Refused::NothingToPlan,
                "{content}"
            );
        }
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_view_with_no_data_or_too_many_columns_is_not_plannable() {
        assert!(plannable(&sales()));
        assert!(!plannable(&stored(json!({}))));
        assert!(!plannable("<h1>a page</h1>"));
        let wide = |columns: usize| {
            let columns: Vec<Value> = (0..columns)
                .map(|n| json!({ "id": format!("c{n}"), "label": format!("C{n}"), "type": "number" }))
                .collect();
            stored(json!({ "wide": { "columns": columns, "rows": [] } }))
        };
        // The decision model is asked about at most 40 columns.
        assert!(plannable(&wide(40)));
        assert!(!plannable(&wide(41)));
    }

    #[test]
    fn a_link_takes_requests_only_when_the_owner_the_link_and_a_model_all_say_so() {
        let share = |allow_requests| ArtifactShareRow {
            id: "s".to_owned(),
            artifact_id: "a".to_owned(),
            version: None,
            password_hash: None,
            allow_requests,
            expires_at: None,
            revoked_at: None,
            created_at: 0,
            last_opened_at: None,
            open_count: 0,
        };
        let mut config = Config::default();
        assert!(!offered(&config));
        config.artifacts.viewer_requests_enabled = true;
        // Switched on, and nothing to answer: still not offered.
        assert!(!offered(&config));
        config.decision.provider = "custom".to_owned();
        config.decision.base_url = "http://127.0.0.1:9".to_owned();
        assert!(offered(&config));
        assert!(taken_by(&config, &share(true), Kind::View));
        assert!(!taken_by(&config, &share(false), Kind::View));
        assert!(!taken_by(&config, &share(true), Kind::Page));
        config.artifacts.viewer_requests_enabled = false;
        assert!(!taken_by(&config, &share(true), Kind::View));
    }
}
