//! The decision model over HTTP: one request, every answer or none.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use super::{Answer, DecisionBackend, DecisionError, Judgments, Question};
use crate::config::Config;
use crate::security::secrets::redact_secrets;

/// The path of the one call, under a provider's address.
const ASK_PATH: &str = "/v1/systemone";
/// The longest a busy provider is waited for before the one retry.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(2);
/// How much of a provider's refusal is kept for the log.
const DETAIL_CHARS: usize = 300;
/// How long an address is given to resolve before it counts as not here.
const LOOKUP_WAIT: Duration = Duration::from_secs(2);

/// A decision model at an address, with what it takes to ask it.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    endpoint: String,
    /// Empty: the provider takes none.
    api_key: String,
    provider: String,
    model: String,
    timeout: Duration,
}

/// The key is never printed, in a log or in a failed assertion.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.endpoint)
            .field(
                "api_key",
                &if self.api_key.is_empty() { "" } else { "(set)" },
            )
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// The decision model the settings name. `Ok(None)`: none is asked for.
    /// An error says what the settings lack.
    pub async fn from_config(config: &Config) -> Result<Option<Self>, DecisionError> {
        let settings = &config.decision;
        let Some((row, base)) = super::named(settings)? else {
            return Ok(None);
        };
        // A plain-http address, and any address while outbound calls are
        // off, must be on this machine or network.
        let secure = base.starts_with("https://");
        let must_be_private = !secure || !config.providers.outbound_allowed;
        // A provider's own address is out on the internet: no lookup says
        // otherwise. An address a person named is looked up, for a short time.
        let private = must_be_private
            && row.needs_base_url
            && tokio::time::timeout(
                LOOKUP_WAIT,
                crate::llm::custom_endpoint_is_private(Some(base)),
            )
            .await
            .unwrap_or(false);
        if must_be_private && !private {
            return Err(if secure {
                DecisionError::AirGapped
            } else {
                DecisionError::BadAddress
            });
        }
        let api_key = row.api_key(config).unwrap_or_default();
        if row.key_required && api_key.is_empty() {
            return Err(DecisionError::NoKey);
        }
        let model = match settings.model.trim() {
            "" => row.info.default_model,
            model => model,
        };
        Ok(Some(Self {
            http: crate::http::credentialed().clone(),
            endpoint: format!("{base}{ASK_PATH}"),
            api_key,
            provider: row.info.id.to_owned(),
            model: model.to_owned(),
            timeout: Duration::from_millis(settings.timeout_ms),
        }))
    }

    async fn send(&self, body: &Value) -> Result<reqwest::Response, DecisionError> {
        let mut request = self.http.post(&self.endpoint).json(body);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        request
            .send()
            .await
            .map_err(|e| DecisionError::Transport(e.without_url().to_string()))
    }

    /// The exchange with no deadline of its own: `ask` holds the clock.
    async fn exchange(&self, body: &Value) -> Result<Value, DecisionError> {
        let mut response = self.send(body).await?;
        if is_busy(response.status()) {
            // Wait once, and only as long as the provider asks and we can
            // afford: the work this helps goes on without an answer.
            let Some(wait) = retry_after(&response) else {
                return Err(DecisionError::Busy(response.status().as_u16()));
            };
            tokio::time::sleep(wait).await;
            response = self.send(body).await?;
        }
        let status = response.status();
        if is_busy(status) {
            return Err(DecisionError::Busy(status.as_u16()));
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err(DecisionError::KeyRefused);
        }
        let text = response
            .text()
            .await
            .map_err(|e| DecisionError::Transport(e.without_url().to_string()))?;
        if !status.is_success() {
            // What the provider said is for whoever reads the log. It is
            // text from another machine, so no model is shown it.
            let detail = refusal_detail(&text);
            tracing::warn!(
                status = status.as_u16(),
                detail,
                "the decision model refused the request"
            );
            return Err(DecisionError::Refused {
                status: status.as_u16(),
                detail,
            });
        }
        serde_json::from_str(&text).map_err(|e| DecisionError::Malformed(e.to_string()))
    }
}

#[async_trait]
impl DecisionBackend for Client {
    fn identity(&self) -> String {
        format!("{}/{}@{}", self.provider, self.model, self.endpoint)
    }

    async fn ask(
        &self,
        state: &Value,
        questions: &BTreeMap<String, Question>,
    ) -> Result<Judgments, DecisionError> {
        let started = Instant::now();
        let mut judgments = Judgments {
            answers: BTreeMap::new(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            input_tokens: 0,
            output_tokens: 0,
            latency: Duration::ZERO,
        };
        if questions.is_empty() {
            return Ok(judgments);
        }
        // Every text that leaves the machine is masked first, whatever the
        // caller did.
        let mut body = json!({
            "state": state,
            "questions": questions
                .iter()
                .map(|(name, question)| (name.clone(), question_wire(question)))
                .collect::<Map<String, Value>>(),
        });
        // A provider with one model, or a default of its own, is not named one.
        if !self.model.is_empty() {
            body["model"] = json!(self.model);
        }
        let body = redacted(&body);
        let reply = tokio::time::timeout(self.timeout, self.exchange(&body))
            .await
            .map_err(|_| DecisionError::Timeout(self.timeout.as_millis() as u64))??;

        let answers = reply
            .get("answers")
            .and_then(Value::as_object)
            .ok_or_else(|| DecisionError::Malformed("no `answers`".to_owned()))?;
        for (name, question) in questions {
            let answer = answers
                .get(name)
                .ok_or_else(|| DecisionError::Malformed(format!("no answer to `{name}`")))?;
            let answer = read_answer(question, answer)
                .map_err(|why| DecisionError::Malformed(format!("answer to `{name}`: {why}")))?;
            judgments.answers.insert(name.clone(), answer);
        }
        if let Some(model) = reply.get("model").and_then(Value::as_str) {
            judgments.model = model.to_owned();
        }
        let tokens = |key: &str| reply["usage"][key].as_u64().unwrap_or(0);
        judgments.input_tokens = tokens("input_tokens");
        judgments.output_tokens = tokens("output_tokens");
        judgments.latency = started.elapsed();
        Ok(judgments)
    }
}

/// Too many requests, or a provider that is overloaded.
fn is_busy(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 529)
}

/// How long the provider asks us to wait, when it says so in seconds and
/// the wait is one we can afford. A number is held to that before it becomes
/// a duration: one too large to be a duration is a header like any other.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let seconds: f64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (0.0..=MAX_RETRY_WAIT.as_secs_f64())
        .contains(&seconds)
        .then(|| Duration::from_secs_f64(seconds))
}

/// A question as the wire has it.
fn question_wire(question: &Question) -> Value {
    match question {
        Question::Noul { instructions } => json!({ "type": "noul", "instructions": instructions }),
        Question::Choice {
            instructions,
            options,
        } => json!({
            "type": "choice",
            "instructions": instructions,
            "criteria": options
                .iter()
                .map(|(name, meaning)| (name.clone(), json!(meaning)))
                .collect::<Map<String, Value>>(),
        }),
        Question::Score {
            instructions,
            levels,
        } => json!({ "type": "score", "instructions": instructions, "criteria": levels }),
    }
}

/// The answer to `question`, held to what was asked: a number that is a
/// probability, an option that was offered, a place that is on the scale.
fn read_answer(question: &Question, answer: &Value) -> Result<Answer, String> {
    let odds = |key: &str| -> Result<f64, String> {
        answer
            .get(key)
            .and_then(Value::as_f64)
            .filter(|p| (0.0..=1.0).contains(p))
            .ok_or_else(|| format!("`{key}` is not a number from 0 to 1"))
    };
    match question {
        Question::Noul { .. } => Ok(Answer::Noul { yes: odds("noul")? }),
        Question::Choice { options, .. } => {
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .filter(|choice| options.iter().any(|(name, _)| name == choice))
                .ok_or("`choice` is not one of the options")?;
            let probabilities = answer
                .get("probabilities")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(name, p)| Some((name.clone(), p.as_f64()?)))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Answer::Choice {
                choice: choice.to_owned(),
                confidence: odds("confidence")?,
                probabilities,
            })
        }
        Question::Score { levels, .. } => {
            let top = levels.len().saturating_sub(1) as f64;
            let score = answer
                .get("score")
                .and_then(Value::as_f64)
                .filter(|score| (0.0..=top).contains(score))
                .ok_or("`score` is not on the scale")?;
            Ok(Answer::Score {
                score,
                confidence: odds("confidence")?,
                levels: levels.len(),
            })
        }
    }
}

/// `value` with every text value in it masked for secrets. The names of
/// fields are not masked: a caller puts no data of a person's there.
fn redacted(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_secrets(text)),
        Value::Array(items) => Value::Array(items.iter().map(redacted).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), redacted(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// What a provider said about a request it refused, short enough to log.
/// It may repeat what was sent, so it is masked like anything else.
fn refusal_detail(body: &str) -> String {
    let detail = match serde_json::from_str::<Value>(body) {
        Ok(value) => match &value["detail"] {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(|item| {
                    let msg = item["msg"].as_str()?;
                    let at = item["loc"]
                        .as_array()
                        .map(|loc| {
                            loc.iter()
                                .map(|part| match part {
                                    Value::String(part) => part.clone(),
                                    other => other.to_string(),
                                })
                                .collect::<Vec<_>>()
                                .join(".")
                        })
                        .unwrap_or_default();
                    Some(if at.is_empty() {
                        msg.to_owned()
                    } else {
                        format!("{at}: {msg}")
                    })
                })
                .collect::<Vec<_>>()
                .join("; "),
            Value::Null => body.to_owned(),
            other => other.to_string(),
        },
        Err(_) => body.to_owned(),
    };
    let detail = redact_secrets(detail.trim());
    match detail.char_indices().nth(DETAIL_CHARS) {
        Some((cut, _)) => format!("{}…", &detail[..cut]),
        None => detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::secrets_resolve::{ApiKeyRouting, SecretRef};
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn client(server: &MockServer, timeout_ms: u64) -> Client {
        Client {
            http: reqwest::Client::new(),
            endpoint: format!("{}{ASK_PATH}", server.uri()),
            api_key: "dk-test".to_owned(),
            provider: "typesafe".to_owned(),
            model: "jev-test".to_owned(),
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    fn questions() -> BTreeMap<String, Question> {
        BTreeMap::from([
            (
                "billing".to_owned(),
                Question::Noul {
                    instructions: "The message is about billing.".to_owned(),
                },
            ),
            (
                "tone".to_owned(),
                Question::Choice {
                    instructions: "What is the tone of the message?".to_owned(),
                    options: vec![
                        ("angry".to_owned(), "An upset message".to_owned()),
                        ("calm".to_owned(), "A polite message".to_owned()),
                    ],
                },
            ),
            (
                "urgency".to_owned(),
                Question::Score {
                    instructions: "How urgent is the message?".to_owned(),
                    levels: vec![
                        "Can wait".to_owned(),
                        "Needs attention this week".to_owned(),
                        "Needs attention today".to_owned(),
                    ],
                },
            ),
        ])
    }

    fn answers() -> Value {
        json!({
            "model": "jev-1.14.0",
            "answers": {
                "billing": { "type": "noul", "noul": 0.98 },
                "tone": {
                    "type": "choice", "choice": "calm", "confidence": 0.7,
                    "probabilities": { "angry": 0.15, "calm": 0.85 }
                },
                "urgency": {
                    "type": "score", "score": 1.7, "confidence": 0.55,
                    "legend": { "0": "Can wait", "1": "Needs attention this week", "2": "Needs attention today" },
                    "probabilities": { "0": 0.1, "1": 0.1, "2": 0.8 }
                }
            },
            "usage": { "input_tokens": 212, "output_tokens": 3 }
        })
    }

    #[tokio::test]
    async fn every_question_is_sent_in_its_wire_form_and_answered_in_kind() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(header("authorization", "Bearer dk-test"))
            .and(body_partial_json(json!({
                "model": "jev-test",
                "state": { "message": "I was charged twice." },
                "questions": {
                    "billing": { "type": "noul", "instructions": "The message is about billing." },
                    "tone": { "type": "choice", "criteria": { "angry": "An upset message", "calm": "A polite message" } },
                    "urgency": { "type": "score", "criteria": ["Can wait", "Needs attention this week", "Needs attention today"] },
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(answers()))
            .expect(1)
            .mount(&server)
            .await;

        let got = client(&server, 2_000)
            .ask(&json!({ "message": "I was charged twice." }), &questions())
            .await
            .unwrap();
        assert_eq!(got.answers["billing"], Answer::Noul { yes: 0.98 });
        assert_eq!(got.answers["tone"].choice(), Some(("calm", 0.7)));
        // 1.7 on a scale of three levels is 85% of the way up.
        assert!((got.answers["urgency"].share().unwrap() - 0.85).abs() < 1e-9);
        // The model that answered, not the name that was asked for.
        assert_eq!(got.model, "jev-1.14.0");
        let usage = got.usage();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (212, 3));
        assert_eq!(usage.total_tokens, 215);
        assert_eq!(usage.provider, "typesafe");
    }

    #[tokio::test]
    async fn a_secret_in_the_state_or_in_a_question_does_not_leave_the_machine() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": "m", "answers": { "q": { "type": "noul", "noul": 0.5 } },
                "usage": { "input_tokens": 1, "output_tokens": 1 }
            })))
            .mount(&server)
            .await;
        let secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
        let asked = BTreeMap::from([(
            "q".to_owned(),
            Question::Noul {
                instructions: format!("The text names the key {secret}."),
            },
        )]);
        client(&server, 2_000)
            .ask(
                &json!({ "rows": [{ "note": format!("key {secret}") }] }),
                &asked,
            )
            .await
            .unwrap();
        let sent: Vec<Request> = server.received_requests().await.unwrap();
        let body = String::from_utf8(sent[0].body.clone()).unwrap();
        assert!(!body.contains(secret), "{body}");
        // The rest of the state is as it was given.
        assert!(body.contains("\"note\""), "{body}");
    }

    #[tokio::test]
    async fn a_model_is_named_only_when_there_is_one_to_name() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answers()))
            .mount(&server)
            .await;
        let mut unnamed = client(&server, 2_000);
        unnamed.model = String::new();
        let got = unnamed.ask(&json!("s"), &questions()).await.unwrap();
        let sent = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
        assert!(body.get("model").is_none(), "{body}");
        // The answer still says which model it was.
        assert_eq!(got.model, "jev-1.14.0");
    }

    #[tokio::test]
    async fn no_question_is_no_request() {
        let server = MockServer::start().await;
        let got = client(&server, 2_000)
            .ask(&json!("state"), &BTreeMap::new())
            .await
            .unwrap();
        assert!(got.answers.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_busy_provider_is_asked_once_more_after_the_wait_it_names() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answers()))
            .mount(&server)
            .await;
        let got = client(&server, 2_000)
            .ask(&json!("s"), &questions())
            .await
            .unwrap();
        assert_eq!(got.answers.len(), 3);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_provider_that_stays_busy_or_names_a_long_wait_is_given_up_on() {
        let cases = [
            (429, Some("0"), 2),
            (529, Some("30"), 1),
            (429, None, 1),
            // No wait at all: too large to be a time, less than none, no number.
            (429, Some("1e20"), 1),
            (429, Some("inf"), 1),
            (429, Some("-1"), 1),
            (429, Some("NaN"), 1),
            (429, Some("soon"), 1),
        ];
        for (status, wait, calls) in cases {
            let server = MockServer::start().await;
            let mut busy = ResponseTemplate::new(status);
            if let Some(wait) = wait {
                busy = busy.insert_header("retry-after", wait);
            }
            Mock::given(method("POST"))
                .respond_with(busy)
                .mount(&server)
                .await;
            let got = client(&server, 2_000).ask(&json!("s"), &questions()).await;
            assert_eq!(got, Err(DecisionError::Busy(status)), "{status} {wait:?}");
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                calls,
                "{status} {wait:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_slow_provider_is_cut_off_at_the_time_limit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(answers())
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        let started = Instant::now();
        let got = client(&server, 150).ask(&json!("s"), &questions()).await;
        assert_eq!(got, Err(DecisionError::Timeout(150)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_refusal_keeps_what_the_provider_said_out_of_what_a_model_reads() {
        let cases = [
            (
                422,
                json!({ "detail": [{ "loc": ["body", "state"], "msg": "Field required", "type": "missing" }] }),
                DecisionError::Refused {
                    status: 422,
                    detail: "body.state: Field required".to_owned(),
                },
            ),
            (
                400,
                json!({ "detail": "unknown model" }),
                DecisionError::Refused {
                    status: 400,
                    detail: "unknown model".to_owned(),
                },
            ),
            (
                401,
                json!({ "detail": "bad key" }),
                DecisionError::KeyRefused,
            ),
        ];
        for (status, body, expected) in cases {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .mount(&server)
                .await;
            let got = client(&server, 2_000).ask(&json!("s"), &questions()).await;
            assert_eq!(got, Err(expected.clone()));
            // The words of the error are what a model is told. They name
            // the status and nothing the other machine wrote.
            let told = expected.to_string();
            for theirs in ["Field required", "unknown model", "bad key"] {
                assert!(!told.contains(theirs), "{told}");
            }
        }
        assert_eq!(
            DecisionError::Refused {
                status: 422,
                detail: "body.state: Field required".to_owned()
            }
            .to_string(),
            "the decision model refused the request (status 422)"
        );
    }

    #[test]
    fn a_client_does_not_print_its_key() {
        let client = Client {
            http: reqwest::Client::new(),
            endpoint: "https://decide.example/v1/systemone".to_owned(),
            api_key: "dk-very-secret".to_owned(),
            provider: "custom".to_owned(),
            model: String::new(),
            timeout: Duration::from_secs(1),
        };
        let printed = format!("{client:?}");
        assert!(!printed.contains("dk-very-secret"), "{printed}");
        assert!(printed.contains("decide.example"), "{printed}");
    }

    #[tokio::test]
    async fn an_answer_that_is_not_what_was_asked_fails_the_whole_call() {
        // Each of these would move a layout on a number that means nothing.
        let broken: [(&str, Value); 5] = [
            ("billing", json!({ "type": "noul", "noul": 1.4 })),
            ("billing", json!({ "type": "noul" })),
            (
                "tone",
                json!({ "type": "choice", "choice": "furious", "confidence": 0.9, "probabilities": {} }),
            ),
            (
                "urgency",
                json!({ "type": "score", "score": 7.0, "confidence": 0.9 }),
            ),
            ("urgency", Value::Null),
        ];
        for (name, answer) in broken {
            let mut reply = answers();
            if answer.is_null() {
                reply["answers"].as_object_mut().unwrap().remove(name);
            } else {
                reply["answers"][name] = answer.clone();
            }
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                .mount(&server)
                .await;
            let got = client(&server, 2_000).ask(&json!("s"), &questions()).await;
            assert!(
                matches!(&got, Err(DecisionError::Malformed(why)) if why.contains(name)),
                "{name} {answer}: {got:?}"
            );
        }
    }

    fn settings(provider: &str) -> Config {
        let mut config = Config::default();
        config.decision.provider = provider.to_owned();
        config
    }

    #[tokio::test]
    async fn the_settings_say_whether_there_is_a_decision_model_and_what_it_lacks() {
        assert!(Client::from_config(&Config::default())
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            Client::from_config(&settings("nobody")).await.unwrap_err(),
            DecisionError::UnknownProvider("nobody".to_owned())
        );
        assert_eq!(
            Client::from_config(&settings("custom")).await.unwrap_err(),
            DecisionError::NoAddress
        );
        // A plain-http address is taken on this machine only.
        let mut far = settings("custom");
        far.decision.base_url = "http://8.8.8.8:8080".to_owned();
        assert_eq!(
            Client::from_config(&far).await.unwrap_err(),
            DecisionError::BadAddress
        );
        let mut near = settings("custom");
        near.decision.base_url = "http://127.0.0.1:8080/".to_owned();
        near.decision.model = " my-model ".to_owned();
        let client = Client::from_config(&near).await.unwrap().unwrap();
        assert_eq!(client.endpoint, "http://127.0.0.1:8080/v1/systemone");
        assert_eq!(client.model, "my-model");
        // The custom provider asks for no key.
        if std::env::var("DECISION_API_KEY").is_err() {
            assert_eq!(client.api_key, "");
        }
    }

    #[tokio::test]
    async fn outbound_calls_off_leaves_only_a_decision_model_on_this_network() {
        let mut hosted = settings("typesafe");
        hosted.decision.api_key = Some(SecretRef::Literal {
            value: "dk-1".to_owned(),
        });
        hosted.providers.outbound_allowed = false;
        assert_eq!(
            Client::from_config(&hosted).await.unwrap_err(),
            DecisionError::AirGapped
        );
        let mut local = settings("custom");
        local.decision.base_url = "http://127.0.0.1:9".to_owned();
        local.providers.outbound_allowed = false;
        assert!(Client::from_config(&local).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_key_comes_from_the_setting_before_the_one_saved_in_the_apps() {
        // The hosted provider is refused without a key before any call.
        let bare = settings("typesafe");
        if std::env::var("TYPESAFE_API_KEY").is_err() {
            assert_eq!(
                Client::from_config(&bare).await.unwrap_err(),
                DecisionError::NoKey
            );
        }
        let mut saved = settings("custom");
        saved.decision.base_url = "http://127.0.0.1:9".to_owned();
        saved.stored_api_keys.insert(
            "decision-custom".to_owned(),
            ApiKeyRouting::Literal {
                value: "from-the-apps".to_owned(),
            },
        );
        // The chat provider of the same name keeps its key to itself.
        saved.stored_api_keys.insert(
            "custom".to_owned(),
            ApiKeyRouting::Literal {
                value: "the-chat-key".to_owned(),
            },
        );
        if std::env::var("DECISION_API_KEY").is_err() {
            let client = Client::from_config(&saved).await.unwrap().unwrap();
            assert_eq!(client.api_key, "from-the-apps");
        }
        saved.decision.api_key = Some(SecretRef::Literal {
            value: "from-the-setting".to_owned(),
        });
        let client = Client::from_config(&saved).await.unwrap().unwrap();
        assert_eq!(client.api_key, "from-the-setting");
    }
}
