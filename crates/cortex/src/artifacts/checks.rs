//! What the owner should look at before a view goes to someone outside.
//!
//! These are warnings and no more. They do not stop a link, and a view with
//! no warning is not thereby safe to share: the owner decides. What keeps a
//! page off the network is its policy, whatever is found here.
//!
//! Fixed rules always run. A decision model, when one is set up, adds three
//! judgments of its own. It is shown what it is shown for a layout: the
//! shape of the data and a few sample values, never the rows. Of a page it
//! is shown the start of the text.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::spec::Dataset;
use super::{page, planner, Kind};
use crate::decision::{DecisionBackend, Judgments, Question};
use crate::security::secrets::contains_secrets;

/// How likely a judgment must be to be shown as a warning. A real model
/// answered under 0.1 for content with nothing to warn of and 0.63 for a
/// password written out in a page (`tests/live_decision.rs`); a warning
/// missed costs more than one too many.
const WORTH_A_WARNING: f64 = 0.4;
/// How much of a page's text a decision model is shown.
const PAGE_TEXT_CHARS: usize = 2_000;

/// One thing to look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// What kind of thing: `secret`, `loads`, `blocked`, `credentials`,
    /// `personal` or `confidential`.
    pub kind: &'static str,
    /// The warning, in words for the owner.
    pub text: String,
}

/// What a decision model is asked, by the kind of finding a yes makes.
const JUDGED: &[(&str, &str, &str)] = &[
    (
        "credentials",
        "The content holds passwords, API keys, access tokens or other credentials.",
        "A decision model judges that this may hold passwords or keys.",
    ),
    (
        "personal",
        "The content holds personal details of named people, such as email addresses, phone numbers, home addresses, dates of birth or ID numbers.",
        "A decision model judges that this may hold personal details of people.",
    ),
    (
        "confidential",
        "The content holds figures or records a company keeps to itself, such as salaries, customer lists, contract terms or financial results that are not public.",
        "A decision model judges that this may hold confidential business data.",
    ),
];

/// What fixed rules find in one version of an artifact. `hosts` are the
/// sites a page may use.
pub fn by_rule(kind: Kind, content: &str, hosts: &[String]) -> Vec<Finding> {
    let mut found = Vec::new();
    if contains_secrets(content) {
        found.push(Finding {
            kind: "secret",
            text: "This may hold a password or a key.".to_owned(),
        });
    }
    if kind == Kind::Page {
        let (reached, blocked) = page::loads(content, hosts);
        if !reached.is_empty() {
            found.push(Finding {
                kind: "loads",
                text: format!(
                    "The page loads from {}. That site sees the address of everyone who opens the link.",
                    list(&reached)
                ),
            });
        }
        if !blocked.is_empty() {
            found.push(Finding {
                kind: "blocked",
                text: format!(
                    "The page names {}, which it cannot reach. Parts of it may be empty.",
                    list(&blocked)
                ),
            });
        }
    }
    found
}

/// How many hosts a warning names before it counts the rest.
const NAMED: usize = 5;

/// `hosts` in a sentence: the first few by name, the rest as a count.
fn list(hosts: &[String]) -> String {
    let named = hosts
        .iter()
        .take(NAMED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match hosts.len().saturating_sub(NAMED) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

static TAGS: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?is)<(script|style)\b.*?</(script|style)\s*>|<[^>]*>")
        .expect("the pattern is a constant")
});

/// The words of a page, without its markup, scripts and styles.
fn page_text(html: &str) -> String {
    let text = TAGS.replace_all(html, " ");
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(PAGE_TEXT_CHARS)
        .collect()
}

/// What a decision model is shown of one version: for a view the shape of
/// its data with a few sample values, never its rows; for a page the start
/// of its text. `None` when
/// there is nothing to judge.
fn state(kind: Kind, title: &str, content: &str) -> Option<Value> {
    match kind {
        Kind::View => {
            // Only the data is read: what is judged is what the view holds,
            // however it is laid out.
            #[derive(serde::Deserialize)]
            struct Held {
                datasets: BTreeMap<String, Dataset>,
            }
            let held: Held = serde_json::from_str(content).ok()?;
            if held.datasets.is_empty() {
                return None;
            }
            let tables = planner::shape(&held.datasets)?;
            Some(json!({ "title": title, "tables": tables }))
        }
        Kind::Page => {
            let text = page_text(content);
            (!text.is_empty()).then(|| json!({ "title": title, "text": text }))
        }
    }
}

/// Everything there is to look at before `content` is shared: what the
/// rules find, then what the decision model of the settings adds. Its call
/// is put in the usage log.
pub async fn before_sharing(
    db: &crate::db::Database,
    config: &crate::config::Config,
    kind: Kind,
    title: &str,
    content: &str,
) -> Vec<Finding> {
    let mut found = by_rule(kind, content, &config.artifacts.page_allowed_hosts);
    match crate::decision::Client::from_config(config).await {
        Ok(Some(client)) => {
            let (more, judgments) = judged(&client, kind, title, content).await;
            if let Some(judgments) = judgments {
                crate::agent::Agent::log_usage(
                    db,
                    &judgments.usage(),
                    None,
                    crate::config::CacheTtl::Auto,
                )
                .await;
            }
            found.extend(more);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "the decision model is not ready; sharing is checked by rule");
        }
    }
    found
}

/// What a decision model makes of one version, and the call to log. A model
/// that cannot be asked, or does not answer, adds nothing: the rules' own
/// findings stand, and the reason goes to the log.
pub async fn judged(
    backend: &dyn DecisionBackend,
    kind: Kind,
    title: &str,
    content: &str,
) -> (Vec<Finding>, Option<Judgments>) {
    let Some(state) = state(kind, title, content) else {
        return (Vec::new(), None);
    };
    let questions: BTreeMap<String, Question> = JUDGED
        .iter()
        .map(|(name, instructions, _)| {
            (
                (*name).to_owned(),
                Question::Noul {
                    instructions: (*instructions).to_owned(),
                },
            )
        })
        .collect();
    let judgments = match backend.ask(&state, &questions).await {
        Ok(judgments) => judgments,
        Err(e) => {
            tracing::warn!(error = %e, "the decision model gave no judgment of what is shared");
            return (Vec::new(), None);
        }
    };
    let found = JUDGED
        .iter()
        .filter(|(name, _, _)| {
            judgments
                .answers
                .get(*name)
                .and_then(crate::decision::Answer::yes)
                .is_some_and(|yes| yes >= WORTH_A_WARNING)
        })
        .map(|(name, _, text)| Finding {
            kind: name,
            text: (*text).to_owned(),
        })
        .collect();
    (found, Some(judgments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::{Answer, DecisionError};
    use async_trait::async_trait;
    use std::sync::Mutex;

    fn kinds(found: &[Finding]) -> Vec<&str> {
        found.iter().map(|f| f.kind).collect()
    }

    #[test]
    fn the_rules_find_a_key_and_the_sites_a_page_names() {
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
        let view =
            format!(r#"{{"datasets":{{}},"widgets":[{{"type":"text","markdown":"{key}"}}]}}"#);
        assert_eq!(kinds(&by_rule(Kind::View, &view, &[])), ["secret"]);
        assert!(by_rule(Kind::View, r#"{"datasets":{},"widgets":[]}"#, &[]).is_empty());

        let html = r#"<script src="https://cdn.example.com/x.js"></script>
            <img src="https://far.example.org/a.png">"#;
        // With no site allowed, the page reaches none.
        let shut = by_rule(Kind::Page, html, &[]);
        assert_eq!(kinds(&shut), ["blocked"]);
        assert!(
            shut[0].text.contains("cdn.example.com, far.example.org"),
            "{}",
            shut[0].text
        );
        // A site the owner allowed is one that sees who opens the link.
        let open = by_rule(Kind::Page, html, &["cdn.example.com".to_owned()]);
        assert_eq!(kinds(&open), ["loads", "blocked"]);
        assert!(open[0].text.contains("cdn.example.com") && !open[0].text.contains("far."));
        assert!(open[1].text.contains("far.example.org") && !open[1].text.contains("cdn."));
        assert!(by_rule(Kind::Page, "<h1>Hi</h1>", &[]).is_empty());
    }

    /// A page from an injected model can name any number of sites it cannot
    /// reach. The one it does reach is still named to the owner.
    #[test]
    fn a_site_a_page_reaches_is_named_however_many_it_names_first() {
        let mut html: String = (0..12)
            .map(|n| format!(r#"<img src="https://decoy{n}.example.org/a.png">"#))
            .collect();
        html.push_str(r#"<script src="https://cdn.allowed.com/x.js"></script>"#);
        let found = by_rule(Kind::Page, &html, &["cdn.allowed.com".to_owned()]);
        assert_eq!(kinds(&found), ["loads", "blocked"]);
        assert!(
            found[0].text.contains("loads from cdn.allowed.com."),
            "{}",
            found[0].text
        );
        // A long list is named by its start and counted, not printed whole.
        assert!(
            found[1]
                .text
                .contains("decoy3.example.org, decoy4.example.org and 7 more,"),
            "{}",
            found[1].text
        );
    }

    /// A decision model that answers each question by name and keeps what
    /// it was shown.
    struct Recorded {
        yes: BTreeMap<&'static str, f64>,
        fails: bool,
        shown: Mutex<Vec<Value>>,
    }

    impl Recorded {
        fn new(yes: &[(&'static str, f64)]) -> Self {
            Self {
                yes: yes.iter().copied().collect(),
                fails: false,
                shown: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DecisionBackend for Recorded {
        fn identity(&self) -> String {
            "recorded".to_owned()
        }

        async fn ask(
            &self,
            state: &Value,
            questions: &BTreeMap<String, Question>,
        ) -> Result<Judgments, DecisionError> {
            self.shown.lock().unwrap().push(state.clone());
            if self.fails {
                return Err(DecisionError::Busy(429));
            }
            Ok(Judgments {
                answers: questions
                    .keys()
                    .map(|name| {
                        let yes = self.yes.get(name.as_str()).copied().unwrap_or(0.05);
                        (name.clone(), Answer::Noul { yes })
                    })
                    .collect(),
                provider: "recorded".to_owned(),
                model: "recorded-1".to_owned(),
                input_tokens: 200,
                output_tokens: 3,
                latency: std::time::Duration::from_millis(30),
            })
        }
    }

    /// A view of forty people: a name each, one of two teams, a salary.
    fn people() -> String {
        let rows: Vec<Value> = (0..40)
            .map(|i| {
                let team = if i % 2 == 0 { "Ops" } else { "Sales" };
                json!([format!("Person {i}"), team, 70_000 + i * 500])
            })
            .collect();
        json!({
            "datasets": { "staff": {
                "columns": [
                    { "id": "name", "label": "Name", "type": "text" },
                    { "id": "team", "label": "Team", "type": "text" },
                    { "id": "salary", "label": "Salary", "type": "number" },
                ],
                "rows": rows,
            }},
            "widgets": [],
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_judgment_is_a_warning_only_when_it_is_likely_enough() {
        let model = Recorded::new(&[
            ("personal", 0.9),
            ("confidential", 0.4),
            ("credentials", 0.39),
        ]);
        let (found, judgments) = judged(&model, Kind::View, "Staff", &people()).await;
        assert_eq!(kinds(&found), ["personal", "confidential"]);
        assert_eq!(
            judgments.expect("the call is logged").usage().total_tokens,
            203
        );

        // The model saw the title and the shape of the data: the columns,
        // and three values of each column that groups or counts. Not the
        // rows, and no value of a column that lists forty names.
        let shown = model.shown.lock().unwrap();
        assert_eq!(shown[0]["title"], "Staff");
        let columns = &shown[0]["tables"]["staff"]["columns"];
        assert_eq!(shown[0]["tables"]["staff"]["rows"], 40);
        assert_eq!(
            columns["salary"]["examples"],
            json!(["70000", "70500", "71000"])
        );
        assert_eq!(columns["team"]["examples"], json!(["Ops", "Sales"]));
        assert_eq!(columns["name"]["label"], "Name");
        let text = shown[0].to_string();
        assert!(!text.contains("Person"), "{text}");
    }

    #[tokio::test]
    async fn the_rules_and_the_settings_decision_model_are_asked_together_and_the_call_is_logged() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": "local-1",
                "answers": {
                    "credentials": { "type": "noul", "noul": 0.02 },
                    "personal": { "type": "noul", "noul": 0.97 },
                    "confidential": { "type": "noul", "noul": 0.1 },
                },
                "usage": { "input_tokens": 150, "output_tokens": 3 },
            })))
            .mount(&server)
            .await;
        let db = crate::db::Database::test_db().await;
        let mut config = crate::config::Config::default();
        let before = db.monthly_token_total().await.unwrap();

        // With no decision model, the rules alone.
        let html = r#"<img src="https://far.example.org/a.png"><p>Staff list</p>"#;
        let alone = before_sharing(&db, &config, Kind::Page, "Staff", html).await;
        assert_eq!(kinds(&alone), ["blocked"]);
        assert_eq!(db.monthly_token_total().await.unwrap(), before);

        config.decision.provider = "custom".to_owned();
        config.decision.base_url = server.uri();
        let both = before_sharing(&db, &config, Kind::Page, "Staff", html).await;
        assert_eq!(kinds(&both), ["blocked", "personal"]);
        assert_eq!(db.monthly_token_total().await.unwrap() - before, 153);

        // A decision model that is set and cannot be asked costs its own
        // warnings, never the rules'.
        config.decision.base_url = String::new();
        let broken = before_sharing(&db, &config, Kind::Page, "Staff", html).await;
        assert_eq!(kinds(&broken), ["blocked"]);
    }

    #[tokio::test]
    async fn a_page_is_judged_by_the_start_of_its_words() {
        let model = Recorded::new(&[]);
        let html = format!(
            "<style>h1{{color:red}}</style><h1>Payroll</h1><script>var secret='x'</script><p>{}</p>",
            "word ".repeat(2_000)
        );
        let (found, _) = judged(&model, Kind::Page, "Payroll", &html).await;
        assert!(found.is_empty());
        let shown = model.shown.lock().unwrap();
        let text = shown[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Payroll word word"), "{text}");
        assert!(
            !text.contains("color:red") && !text.contains("secret"),
            "{text}"
        );
        assert_eq!(text.chars().count(), PAGE_TEXT_CHARS);
    }

    #[tokio::test]
    async fn a_model_that_fails_or_has_nothing_to_judge_adds_nothing() {
        let mut down = Recorded::new(&[("personal", 0.99)]);
        down.fails = true;
        assert_eq!(
            judged(&down, Kind::View, "Staff", &people()).await,
            (Vec::new(), None)
        );

        // A view with no data, a page with no words and content that does
        // not read: nobody is asked.
        let unasked = Recorded::new(&[("personal", 0.99)]);
        for (kind, content) in [
            (Kind::View, r#"{"datasets":{},"widgets":[]}"#),
            (Kind::View, "not json"),
            (Kind::Page, "<script>1</script>"),
        ] {
            let (found, judgments) = judged(&unasked, kind, "t", content).await;
            assert!(found.is_empty() && judgments.is_none(), "{content}");
        }
        assert!(unasked.shown.lock().unwrap().is_empty());
    }
}
