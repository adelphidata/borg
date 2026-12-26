//! One run: every event of a subscription that waited together, one agent
//! turn in the subscription's own session, one report.
//!
//! Digesting is what turns a burst into a handful of turns. While a run is in
//! flight no other run of the same subscription can start (the claim refuses
//! it), so everything that arrives meanwhile waits and is handled by the next
//! run, together.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use cortex::config::Config;
use cortex::db::{Database, SubscriptionEventRow, SubscriptionRow};
use cortex::subscriptions::prompt::{build_run_prompt, PromptContext, PromptEvent};
use cortex::subscriptions::{event_status, presets, session_key, EventOrigin};
use gateway::{InboundTurn, TurnKind};

use super::bus::{kind, SubscriptionActivity, SubscriptionBus};
use super::RunHost;
use crate::heartbeat::{collect_turn, CollectOutcome};
use crate::session::backend::TURN_OVERLAP;
use crate::task_runner::{with_skipped_actions, SkippedActions};

/// Events handled by one run, the first one included. The rest wait for the
/// next run; they are never dropped here.
pub(crate) const DIGEST_LIMIT: u32 = 50;

/// How long a run waits for the user to finish a turn in the subscription's
/// session before it hands its events back to the queue.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(600);

/// How often a waiting run looks at the session again.
const BUSY_POLL: Duration = Duration::from_secs(1);

/// What a run ended as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOutcome {
    /// One of [`event_status`].
    pub status: &'static str,
    /// The reply, when there was one worth keeping.
    pub result: Option<String>,
    /// Why it failed, or what went wrong after it succeeded.
    pub error: Option<String>,
}

/// How a subscription gets its skipped steps run.
const SKIPPED_WAY_OUT: &str = "Turn off \"Ask before making changes\" in Settings to let subscription runs act on their own, or run these steps from a chat.";

/// The approvals one run asked for, by whether anybody could answer.
#[derive(Debug, Default)]
pub(crate) struct Approvals {
    /// Asked with nobody there: the turn went on without these actions.
    pub skipped: SkippedActions,
    /// Asked while a window had the conversation open: the card was there,
    /// and the turn waited for the person.
    pub awaited: SkippedActions,
}

/// Map how the turn ended to a run outcome. Pure, so the mapping is tested
/// without an agent.
///
/// The actions the turn went on without are reported even when the reply is
/// the silence marker: a run that could not do what it tried is not one
/// where nothing needed attention. They are the run's error too, so the
/// subscription shows that it needs a person, run after run, and not a row
/// of runs that are done.
pub(crate) fn outcome_of(
    collected: CollectOutcome,
    timeout_secs: u64,
    approvals: &Approvals,
) -> RunOutcome {
    let skipped = &approvals.skipped;
    match collected {
        CollectOutcome::Completed(text) => {
            let text = text.trim();
            let silent = text.is_empty() || cortex::agent::silence::is_silent_autonomous(text);
            if silent && skipped.is_empty() {
                RunOutcome {
                    status: event_status::SILENT,
                    result: None,
                    error: None,
                }
            } else {
                let reply = if silent { "" } else { text };
                RunOutcome {
                    status: event_status::SUCCEEDED,
                    result: Some(with_skipped_actions(reply, skipped, SKIPPED_WAY_OUT)),
                    error: (!skipped.is_empty()).then(|| skipped.count_words()),
                }
            }
        }
        CollectOutcome::Timeout => RunOutcome {
            status: event_status::FAILED,
            result: None,
            // More time does not help a run that sat on a card nobody
            // answered. Whether the card was answered is not known here, so
            // both ways out are named.
            error: Some(match approvals.awaited.last() {
                Some(action) => format!(
                    "Took longer than {timeout_secs} seconds and was stopped. It asked for approval in the open conversation ({action}). If nobody answered there, that is what it waited for; if not, give it more time in Advanced, or narrow the instruction."
                ),
                None => format!(
                    "Took longer than {timeout_secs} seconds and was stopped. Give it more time in Advanced, or narrow the instruction."
                ),
            }),
        },
        CollectOutcome::Failed(error) => RunOutcome {
            status: event_status::FAILED,
            result: None,
            error: Some(error),
        },
        // Only a question for input ends a run here: an approval nobody can
        // give is skipped and the turn goes on (see `execute`).
        CollectOutcome::InteractivePromptRequested(_) => RunOutcome {
            status: event_status::FAILED,
            result: None,
            error: Some(
                "Stopped to ask a question, but nobody answers a subscription run. Say in the instruction what to do instead of asking."
                    .to_string(),
            ),
        },
    }
}

/// Where a finished run's reply goes, besides the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// The session only.
    SessionOnly,
    /// A channel and a stored target.
    Channel {
        /// Channel name.
        channel: String,
        /// Bare recipient id or `{sender, thread_id, session_key}` JSON.
        target: String,
    },
}

/// Resolve the subscription's delivery against the event that led the run.
///
/// `origin` means "reply where it came from": the chat and thread of the
/// channel message that fired it. The reply goes to the chat, not the
/// sender's direct messages.
pub(crate) fn resolve_route(
    sub: &SubscriptionRow,
    lead: &SubscriptionEventRow,
) -> std::result::Result<Route, String> {
    let Some(channel) = sub.delivery_channel.as_deref().filter(|c| !c.is_empty()) else {
        return Ok(Route::SessionOnly);
    };
    if channel == cortex::heartbeat_task::ORIGIN_DELIVERY {
        // A test has no conversation; its result stays in the session.
        if lead.kind.as_deref() == Some(cortex::subscriptions::TEST_KIND) {
            return Ok(Route::SessionOnly);
        }
        let origin: EventOrigin = lead
            .origin
            .as_deref()
            .and_then(|o| serde_json::from_str(o).ok())
            .ok_or_else(|| "There is no conversation to reply to for this event.".to_string())?;
        let target = serde_json::json!({
            "sender": origin.reply_address(),
            "thread_id": origin.thread_id,
            "session_key": origin.session_key,
        })
        .to_string();
        return Ok(Route::Channel {
            channel: origin.channel,
            target,
        });
    }
    match sub.delivery_target.as_deref().filter(|t| !t.is_empty()) {
        Some(target) => Ok(Route::Channel {
            channel: channel.to_string(),
            target: target.to_string(),
        }),
        None => Err(format!("No recipient is set for {channel}.")),
    }
}

/// The delivery in plain words, for the prompt.
fn delivery_words(sub: &SubscriptionRow) -> String {
    match sub.delivery_channel.as_deref() {
        None | Some("") => "this session".to_string(),
        Some(cortex::heartbeat_task::ORIGIN_DELIVERY) => {
            "this session and the conversation the event came from".to_string()
        }
        Some(channel) => format!("this session and {channel}"),
    }
}

/// Create the subscription's session with its name as the title, so the
/// conversation list shows "Sentry errors", not the first run prompt.
pub(crate) fn materialize_session(key: &str, name: &str) {
    if cortex::session::Session::load(key).is_ok() {
        return;
    }
    let mut session = cortex::session::Session::new_with_id(key.to_string());
    session.meta.title = name.to_string();
    if let Err(e) = session.save() {
        tracing::warn!(session = %key, "subscription: could not create its session: {e}");
    }
}

/// How a run task ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The run finished (or had nothing left to run).
    Ran,
    /// No turn could start; the events wait again. The dispatcher holds the
    /// subscription back for a moment, or it would claim the same events
    /// again at once, in a loop, while the cause lasts.
    Deferred,
}

/// Run the events of `lead`'s run. Errors are returned to the dispatcher,
/// which closes the run as failed with the message.
pub(crate) async fn execute(
    host: Arc<dyn RunHost>,
    config: Config,
    bus: SubscriptionBus,
    lead: SubscriptionEventRow,
) -> Result<Ended> {
    let Some(run_id) = lead.run_id.clone() else {
        anyhow::bail!("claimed event {} has no run", lead.id);
    };
    let db = Database::open().await?;
    let Some(sub) = db.get_subscription(&lead.subscription_id).await? else {
        // Deleted while it waited; its events went with it.
        return Ok(Ended::Ran);
    };
    let key = session_key(&sub.id);

    // The user may be chatting in the subscription's session. An internal
    // turn never interrupts a live one; it would be dropped instead, and the
    // events with it. Wait for the session, then hand the events back.
    let waited = Instant::now();
    while host.is_busy(&key) {
        if waited.elapsed() >= BUSY_WAIT {
            db.release_subscription_run(&run_id).await?;
            tracing::info!(subscription = %sub.id, "subscription run waited for a busy session; events wait again");
            return Ok(Ended::Deferred);
        }
        tokio::time::sleep(BUSY_POLL).await;
    }

    let now = chrono::Utc::now().timestamp();
    // One reply per run: when it goes back where the events came from, the
    // digest keeps to the lead's conversation.
    let same_origin = (sub.delivery_channel.as_deref()
        == Some(cortex::heartbeat_task::ORIGIN_DELIVERY))
    .then_some(lead.origin.as_deref())
    .flatten();
    let events = db
        .claim_subscription_batch(&sub.id, &run_id, DIGEST_LIMIT - 1, now, same_origin)
        .await?;
    let count = events.len().max(1) as u32;

    let started = Instant::now();
    materialize_session(&key, &sub.name);
    let preset = presets::get(&sub.provider);
    let label = preset.map_or(sub.provider.as_str(), |p| p.label);
    let delivery = delivery_words(&sub);
    let ctx = PromptContext {
        name: &sub.name,
        source_label: label,
        instruction: &sub.instruction,
        delivery: &delivery,
    };
    let views: Vec<PromptView> = events
        .iter()
        .map(|e| prompt_view(preset, &e.payload))
        .collect();
    let prompt_events: Vec<PromptEvent<'_>> = events
        .iter()
        .zip(&views)
        .map(|(e, view)| PromptEvent {
            kind: e.kind.as_deref(),
            summary: &e.summary,
            payload: view.payload.as_deref().unwrap_or(&e.payload),
            received_at: e.received_at,
            urgent: view.urgent,
        })
        .collect();
    let prompt = build_run_prompt(&ctx, &prompt_events);

    let timeout_secs = u64::try_from(sub.timeout_secs).unwrap_or(1).max(1);
    let turn = InboundTurn {
        session_key: key.clone(),
        text: prompt,
        images: Vec::new(),
        kind: TurnKind::Internal,
    };
    let mut approvals = Approvals::default();
    let collected = match host.start_turn(turn).await {
        // A pre-cancelled token is the executor's "deferred": the emergency
        // stop holds, or the user started a turn in the session after the
        // busy check. No turn ran, so the events wait again; closing them
        // would report thousands of alerts as handled.
        Ok((_, cancel)) if cancel.is_cancelled() => {
            db.release_subscription_run(&run_id).await?;
            tracing::info!(subscription = %sub.id, "subscription run deferred; events wait again");
            return Ok(Ended::Deferred);
        }
        Ok((rx, cancel)) => {
            publish_started(&bus, &sub, &lead, &run_id, count, now);
            // A run dropped mid-turn (shutdown, supervisor restart) stops
            // its turn too. Left running, the turn would keep acting while
            // the boot reset hands the same events to a second run.
            let stop_turn = cancel.clone().drop_guard();
            // An approval nobody can give does not end the run: the turn's
            // bridge has answered it "nobody here" and the agent goes on
            // without that action. With the session open in a window the
            // card is there, and the run waits for the answer.
            let collected = collect_turn(rx, cancel, Duration::from_secs(timeout_secs), |ask| {
                if host.is_watched(&key) {
                    approvals.awaited.note(ask);
                } else {
                    approvals.skipped.note(ask);
                }
                true
            })
            .await;
            stop_turn.disarm();
            collected
        }
        Err(e) => {
            publish_started(&bus, &sub, &lead, &run_id, count, now);
            CollectOutcome::Failed(format!("Borg could not start the run: {e}"))
        }
    };
    // Something that is not a turn held the session past the turn's short
    // wait: a compaction, or a shell command typed there. No turn ran, so
    // the events wait again; failing the run would use them up.
    if matches!(&collected, CollectOutcome::Failed(why) if why == TURN_OVERLAP) {
        db.release_subscription_run(&run_id).await?;
        tracing::info!(subscription = %sub.id, "subscription run found its session held; events wait again");
        // The run was announced as started; say that it did not go on, so a
        // window does not show the events as running until the next one.
        bus.publish(SubscriptionActivity {
            subscription_id: sub.id.clone(),
            kind: kind::DEFERRED.to_string(),
            run_id: Some(run_id),
            status: Some(event_status::PENDING.to_string()),
            summary: "Waiting: the conversation is in use.".to_string(),
            event_count: count,
            emitted_at_unix: chrono::Utc::now().timestamp(),
        });
        return Ok(Ended::Deferred);
    }
    let mut outcome = outcome_of(collected, timeout_secs, &approvals);

    if outcome.status == event_status::SUCCEEDED {
        if let Some(reply) = outcome.result.as_deref() {
            match resolve_route(&sub, &lead) {
                Ok(Route::SessionOnly) => {}
                Ok(Route::Channel { channel, target }) => {
                    let text = format!("[{}]\n{reply}", sub.name);
                    if let Err(e) = host.deliver(&config, &channel, &target, &text).await {
                        tracing::warn!(subscription = %sub.id, "subscription delivery to {channel} failed: {e}");
                        outcome.error =
                            Some(format!("The reply could not be sent to {channel}: {e}"));
                    }
                }
                Err(why) => outcome.error = Some(why),
            }
        }
    }

    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    db.finish_subscription_run(
        &sub.id,
        &run_id,
        outcome.status,
        outcome.result.as_deref(),
        outcome.error.as_deref(),
        duration_ms,
    )
    .await?;

    if outcome.status == event_status::FAILED {
        if let Some(reason) = failure_breaker(&db, &sub, &config).await? {
            super::announce_pause(&host, &db, &config, &bus, &sub, &reason).await;
        }
    }
    if let Err(e) = db
        .prune_subscription_events(&sub.id, config.subscriptions.event_retention, now)
        .await
    {
        tracing::warn!(subscription = %sub.id, "subscription: prune failed: {e}");
    }

    bus.publish(SubscriptionActivity {
        subscription_id: sub.id.clone(),
        kind: kind::FINISHED.to_string(),
        run_id: Some(run_id),
        status: Some(outcome.status.to_string()),
        summary: outcome
            .error
            .clone()
            .or(outcome.result.clone())
            .unwrap_or_else(|| "Nothing needed attention.".to_string()),
        event_count: count,
        emitted_at_unix: chrono::Utc::now().timestamp(),
    });
    Ok(Ended::Ran)
}

/// How one stored event is shown to the run.
struct PromptView {
    /// The payload cut down by its source's preset; `None` shows it as stored.
    payload: Option<String>,
    /// The source rates the event an error or worse.
    urgent: bool,
}

/// Read a stored payload the way its source's preset does. A payload the
/// storage cap already cut is no longer the source's JSON, so it is shown as
/// stored and never rated.
fn prompt_view(preset: Option<&presets::Preset>, payload: &str) -> PromptView {
    let parsed = preset.zip(serde_json::from_str::<serde_json::Value>(payload).ok());
    let Some((preset, value)) = parsed.filter(|(_, v)| v.get("_truncated").is_none()) else {
        return PromptView {
            payload: None,
            urgent: false,
        };
    };
    PromptView {
        payload: preset.for_prompt(&value).map(|v| v.to_string()),
        urgent: preset
            .severity(&value)
            .is_some_and(|s| s >= presets::Severity::Error),
    }
}

fn publish_started(
    bus: &SubscriptionBus,
    sub: &SubscriptionRow,
    lead: &SubscriptionEventRow,
    run_id: &str,
    count: u32,
    now: i64,
) {
    bus.publish(SubscriptionActivity {
        subscription_id: sub.id.clone(),
        kind: kind::STARTED.to_string(),
        run_id: Some(run_id.to_string()),
        status: None,
        summary: if count == 1 {
            lead.summary.clone()
        } else {
            format!("{count} events")
        },
        event_count: count,
        emitted_at_unix: now,
    });
}

/// Pause the subscription when its last `storm_failures` runs since it was
/// last resumed all failed. Returns the reason when this call paused it.
pub(crate) async fn failure_breaker(
    db: &Database,
    sub: &SubscriptionRow,
    config: &Config,
) -> Result<Option<String>> {
    let n = config.subscriptions.storm_failures;
    if n == 0 {
        return Ok(None);
    }
    let recent = db.recent_subscription_run_statuses(&sub.id, n).await?;
    let all_failed = recent.len() == n as usize && recent.iter().all(|s| s == event_status::FAILED);
    if !all_failed {
        return Ok(None);
    }
    let reason = format!(
        "Paused itself: the last {n} runs failed. Fix the cause in the instruction or the source, then resume it."
    );
    Ok(db
        .trip_subscription_storm(&sub.id, &reason)
        .await?
        .then_some(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_sees_github_payloads_cut_down_and_failed_runs_rated_urgent() {
        let github = presets::get("github");
        let failed = r#"{"action":"completed","workflow_run":{"name":"CI","conclusion":"failure","jobs_url":"https://api.github.com/x"}}"#;
        let view = prompt_view(github, failed);
        assert!(view.urgent, "a failed workflow run is urgent");
        let shown = view.payload.expect("github payloads are cut down");
        assert!(shown.contains("\"conclusion\":\"failure\""), "{shown}");
        assert!(!shown.contains("jobs_url"), "{shown}");

        let passed = r#"{"workflow_run":{"conclusion":"success"}}"#;
        assert!(!prompt_view(github, passed).urgent);

        // A payload the storage cap cut is no longer GitHub's JSON.
        let cut = r#"{"_truncated":true,"_original_bytes":90000,"_head":"{\"workflow_run\":{\"conclusion\":\"failure\""}"#;
        let view = prompt_view(github, cut);
        assert!(view.payload.is_none() && !view.urgent);

        // Other sources show the payload as stored, and still rate it.
        let custom = prompt_view(
            presets::get("custom"),
            r#"{"severity":"critical","hook_url":"x"}"#,
        );
        assert!(custom.payload.is_none() && custom.urgent);
        let unknown = prompt_view(None, r#"{"severity":"critical"}"#);
        assert!(unknown.payload.is_none() && !unknown.urgent);
        assert!(!prompt_view(github, "not json").urgent);
    }

    fn skipped(requests: &[&str]) -> Approvals {
        let mut approvals = Approvals::default();
        requests.iter().for_each(|r| approvals.skipped.note(r));
        approvals
    }

    /// A run that could not take an action still reports: what it found, then
    /// what it left undone and how to let it act.
    #[test]
    fn a_run_names_the_actions_it_went_on_without() {
        let done = |text: &str, requests: &[&str]| {
            outcome_of(
                CollectOutcome::Completed(text.into()),
                300,
                &skipped(requests),
            )
        };
        let got = done(
            "The build broke on a missing import.",
            &["gh run view 7 --log"],
        );
        assert_eq!(got.status, event_status::SUCCEEDED);
        let reply = got.result.expect("a reply");
        assert!(
            reply.starts_with("The build broke on a missing import.\n\nNot run,"),
            "{reply}"
        );
        assert!(reply.contains("- gh run view 7 --log"), "{reply}");
        assert!(
            reply.contains("subscription runs act on their own"),
            "{reply}"
        );
        // The subscription shows that it needs a person.
        assert_eq!(
            got.error.as_deref(),
            Some("1 step was not run: it needs approval.")
        );
        assert_eq!(
            done("Done.", &["rm a", "rm b"]).error.as_deref(),
            Some("2 steps were not run: they need approval.")
        );
        assert_eq!(done("Done.", &[]).error, None);

        // A secret in a skipped action is masked before it is stored or sent.
        let reply = done(
            "Done.",
            &["curl -H 'Authorization: Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789' x"],
        )
        .result
        .expect("a reply");
        assert!(
            !reply.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "{reply}"
        );

        // Silence with an action left undone is not "nothing needed
        // attention": the note goes out, without the marker.
        for quiet in ["[SILENT]", "   "] {
            let got = done(quiet, &["rm -rf build"]);
            assert_eq!(got.status, event_status::SUCCEEDED, "{quiet:?}");
            let reply = got.result.expect("a reply");
            assert!(reply.starts_with("Not run,"), "{reply}");
            assert!(!reply.contains("SILENT"), "{reply}");
        }

        // A private read is asked about with the setting off too.
        let private = format!("cat .env\n(.env {})", cortex::approval::PROTECTED_READ_NOTE);
        let reply = done("Done.", &[&private]).result.expect("a reply");
        assert!(!reply.contains("Ask before making changes"), "{reply}");
        assert!(reply.contains("keeps private"), "{reply}");

        // A failed run stays failed, whatever it skipped on the way.
        let failed = outcome_of(CollectOutcome::Timeout, 300, &skipped(&["rm -rf build"]));
        assert_eq!(failed.status, event_status::FAILED);
        assert_eq!(failed.result, None);
        assert!(failed.error.unwrap().contains("Give it more time"));
    }

    /// With the conversation open the card waits for a person. A run that
    /// ran out of time there says so, and does not advise more time.
    #[test]
    fn a_run_that_timed_out_on_an_open_approval_card_says_what_it_waited_for() {
        let mut approvals = Approvals::default();
        approvals.awaited.note("gh run view 7 --log");
        let failed = outcome_of(CollectOutcome::Timeout, 300, &approvals);
        assert_eq!(failed.status, event_status::FAILED);
        assert_eq!(
            failed.error.as_deref(),
            Some("Took longer than 300 seconds and was stopped. It asked for approval in the open conversation (gh run view 7 --log). If nobody answered there, that is what it waited for; if not, give it more time in Advanced, or narrow the instruction.")
        );
        // An approval that was answered is not something left undone.
        let done = outcome_of(CollectOutcome::Completed("Done.".into()), 300, &approvals);
        assert_eq!(
            (done.status, done.result.as_deref(), done.error),
            (event_status::SUCCEEDED, Some("Done."), None)
        );
    }

    #[test]
    fn turn_endings_map_to_run_statuses() {
        let cases = [
            (
                CollectOutcome::Completed("  Found the cause.  ".into()),
                event_status::SUCCEEDED,
                true,
            ),
            (
                CollectOutcome::Completed("[SILENT]".into()),
                event_status::SILENT,
                false,
            ),
            (
                CollectOutcome::Completed("   ".into()),
                event_status::SILENT,
                false,
            ),
            (CollectOutcome::Timeout, event_status::FAILED, false),
            (
                CollectOutcome::Failed("provider down".into()),
                event_status::FAILED,
                false,
            ),
            (
                CollectOutcome::InteractivePromptRequested("x".into()),
                event_status::FAILED,
                false,
            ),
        ];
        for (collected, want, has_result) in cases {
            let label = format!("{collected:?}");
            let got = outcome_of(collected, 300, &Approvals::default());
            assert_eq!(got.status, want, "{label}");
            assert_eq!(got.result.is_some(), has_result, "{label}");
            assert_eq!(got.error.is_some(), want == event_status::FAILED, "{label}");
        }
        assert_eq!(
            outcome_of(
                CollectOutcome::Completed(" ok ".into()),
                1,
                &Approvals::default()
            )
            .result
            .as_deref(),
            Some("ok")
        );
        assert!(
            outcome_of(CollectOutcome::Timeout, 42, &Approvals::default())
                .error
                .unwrap()
                .contains("42 seconds")
        );
    }

    fn sub_row(channel: Option<&str>, target: Option<&str>) -> SubscriptionRow {
        SubscriptionRow {
            id: "sub_x".into(),
            name: "ops".into(),
            source: "channel".into(),
            provider: "slack".into(),
            auth_scheme: "none".into(),
            secret_ref: None,
            signing_secret_ref: None,
            filter: "{}".into(),
            instruction: "x".into(),
            delivery_channel: channel.map(str::to_string),
            delivery_target: target.map(str::to_string),
            status: "active".into(),
            rate_limit_per_hour: 60,
            timeout_secs: 60,
            dropped_count: 0,
            created_at: 0,
            updated_at: 0,
            last_event_at: None,
            last_run_status: None,
            last_error: None,
        }
    }

    fn event_row(origin: Option<&str>) -> SubscriptionEventRow {
        SubscriptionEventRow {
            id: "evt_1".into(),
            subscription_id: "sub_x".into(),
            kind: Some("message".into()),
            dedup_key: None,
            summary: "s".into(),
            payload: "{}".into(),
            payload_truncated: false,
            origin: origin.map(str::to_string),
            status: "running".into(),
            run_id: Some("run_1".into()),
            received_at: 0,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            result: None,
            error: None,
        }
    }

    #[test]
    fn origin_replies_go_to_the_chat_thread_not_the_sender() {
        let origin = r#"{"channel":"slack","sender":"U1","chat":"C9","thread_id":"1.0","session_key":"U1:1.0"}"#;
        let route =
            resolve_route(&sub_row(Some("origin"), None), &event_row(Some(origin))).unwrap();
        let Route::Channel { channel, target } = route else {
            panic!("expected a channel route");
        };
        assert_eq!(channel, "slack");
        let t: serde_json::Value = serde_json::from_str(&target).unwrap();
        assert_eq!(t["sender"], "C9");
        assert_eq!(t["thread_id"], "1.0");
        assert_eq!(t["session_key"], "U1:1.0");
        let parsed = crate::task_runner::parse_delivery_target(&target);
        assert_eq!(
            parsed.sender, "C9",
            "the task runner's parser reads the same route"
        );
    }

    #[test]
    fn routes_without_somewhere_to_go_say_why() {
        assert_eq!(
            resolve_route(&sub_row(None, None), &event_row(None)),
            Ok(Route::SessionOnly)
        );
        assert!(resolve_route(&sub_row(Some("origin"), None), &event_row(None)).is_err());
        let mut test_event = event_row(None);
        test_event.kind = Some(cortex::subscriptions::TEST_KIND.into());
        assert_eq!(
            resolve_route(&sub_row(Some("origin"), None), &test_event),
            Ok(Route::SessionOnly),
            "a test has no conversation to reply to; its result stays in the session"
        );
        assert!(resolve_route(&sub_row(Some("telegram"), None), &event_row(None)).is_err());
        assert_eq!(
            resolve_route(&sub_row(Some("telegram"), Some("42")), &event_row(None)),
            Ok(Route::Channel {
                channel: "telegram".into(),
                target: "42".into()
            })
        );
    }
}
