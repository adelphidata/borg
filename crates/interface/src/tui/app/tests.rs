use super::*;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn make_app() -> App<'static> {
    let config = Config::default();
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    App::new(config, None, None, None, client, None)
}

// build_doctor_warning_lines — pure rendering helper for the startup
// amber warning card. Drives the formatter directly without touching the
// daemon or SQLite.

fn warns(s: &[&str]) -> Vec<String> {
    s.iter().map(|w| (*w).to_string()).collect()
}

fn flatten(lines: &[ratatui::text::Line<'_>]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn doctor_card_empty_for_no_warnings() {
    assert!(super::super::history::build_doctor_warning_lines(&[], 80).is_empty());
}

#[test]
fn doctor_card_singular_for_one_category() {
    let lines =
        super::super::history::build_doctor_warning_lines(&warns(&["Memory:Index staleness"]), 80);
    let text = flatten(&lines);
    assert!(text.contains("⚠ 1 Warning "), "label: {text}");
    assert!(text.contains("Issue with Memory."), "summary: {text}");
    assert!(text.contains("/doctor"), "footer cta: {text}");
}

#[test]
fn doctor_card_two_categories_uses_and() {
    let lines =
        super::super::history::build_doctor_warning_lines(&warns(&["Memory:a", "Gateway:b"]), 80);
    let text = flatten(&lines);
    assert!(
        text.contains("Issues with Memory and Gateway."),
        "got: {text}"
    );
}

#[test]
fn doctor_card_three_categories_uses_oxford_and() {
    let lines = super::super::history::build_doctor_warning_lines(
        &warns(&["Memory:a", "Gateway:b", "Heartbeat:c"]),
        80,
    );
    let text = flatten(&lines);
    assert!(
        text.contains("Issues with Memory, Gateway, and Heartbeat."),
        "got: {text}"
    );
}

#[test]
fn doctor_card_overflow_collapses_extra_categories() {
    // 8 warnings spanning 5 distinct categories — first 3 listed, the
    // remaining 2 collapse into "and 2 more". Label still shows the raw
    // warning total (8), not the deduped category count.
    let lines = super::super::history::build_doctor_warning_lines(
        &warns(&[
            "Embeddings:provider",
            "Embeddings:cache",
            "Gateway:dir",
            "Heartbeat:age",
            "Memory:idx",
            "Memory:cap",
            "Sandbox:profile",
            "Sandbox:bin",
        ]),
        80,
    );
    let text = flatten(&lines);
    assert!(text.contains("⚠ 8 Warnings "), "label: {text}");
    assert!(
        text.contains("Issues with Embeddings, Gateway, Heartbeat, and 2 more."),
        "summary: {text}"
    );
}

#[test]
fn doctor_card_dedupes_repeated_categories() {
    // Three warnings, all under one category — should render as a single
    // "Issue with Memory" (singular) since only one category remains.
    let lines = super::super::history::build_doctor_warning_lines(
        &warns(&["Memory:a", "Memory:b", "Memory:c"]),
        80,
    );
    let text = flatten(&lines);
    assert!(text.contains("⚠ 3 Warnings "), "label: {text}");
    assert!(text.contains("Issue with Memory."), "summary: {text}");
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn pwd_reports_the_real_working_directory_under_both_spellings() {
    // The directory a session writes into is not always the one the user
    // launched from — `borg --worktree` moves it to a sibling checkout — so
    // `/pwd` has to answer from the process, never from a remembered string.
    // `/cwd` is the alias muscle memory reaches for; both must work, and
    // neither may leave a turn queued.
    // Compared after the same normalization the command applies. A raw
    // `current_dir()` differs from the reported path whenever the checkout is
    // reached through a symlink (`/tmp` on macOS is one), which would fail the
    // test for a difference that is not a defect.
    let cwd = std::env::current_dir().expect("cwd");
    let (expected, _) = cortex::session::workspace_identity(&cwd);
    for spelling in ["/pwd", "/cwd"] {
        let mut app = make_app();
        let before = app.cells.len();
        let action = app
            .handle_submit(spelling)
            .expect("command must be handled");
        assert!(
            matches!(action, AppAction::Continue),
            "{spelling} is a local query and must not start a turn"
        );
        assert_eq!(
            app.cells.len(),
            before + 1,
            "{spelling} must answer with exactly one cell"
        );
        let text = match app.cells.last() {
            Some(crate::tui::history::HistoryCell::System { text }) => text.clone(),
            _ => panic!("{spelling} must answer as a system cell"),
        };
        assert!(
            text.contains(&expected.display().to_string()),
            "{spelling} must name the actual directory; got: {text}"
        );
    }
}

// /btw routing — popup visibility does not disturb main agent state, late
// results against a dismissed/superseded popup are discarded.

#[test]
fn cmd_btw_empty_pushes_usage_does_not_open_popup() {
    // Regression: /btw with no question must not fire the background task,
    // otherwise it would spin up an LLM call (and burn tokens) on typos.
    let mut app = make_app();
    let action = app.handle_submit("/btw").unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(!app.btw_popup.is_visible());
}

#[test]
fn cmd_btw_with_question_opens_loading_and_emits_start_action() {
    let mut app = make_app();
    let action = app.handle_submit("/btw what is X?").unwrap();
    match action {
        AppAction::StartBtw { question, .. } => assert_eq!(question, "what is X?"),
        _ => panic!("expected StartBtw action"),
    }
    assert!(app.btw_popup.is_visible());
}

#[test]
fn cmd_btw_during_streaming_does_not_touch_app_state() {
    // Hard requirement: /btw never cancels or otherwise alters the main
    // turn. If this regresses, typing /btw mid-stream kills the user's
    // in-progress answer.
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    let _ = app.handle_submit("/btw quick thing").unwrap();
    assert!(matches!(app.state, AppState::Streaming { .. }));
    assert!(app.btw_popup.is_visible());
}

#[test]
fn btw_result_for_superseded_question_is_discarded() {
    // A second /btw while one is in flight supersedes the first. The
    // old result must not overwrite the new Loading state.
    let mut app = make_app();
    app.btw_popup.show_loading("new question".to_string());
    app.process_btw_result(BtwResult {
        question: "old question".to_string(),
        outcome: Ok("stale answer".to_string()),
    });
    match app.btw_popup.state() {
        super::super::btw_popup::BtwState::Loading { question } => {
            assert_eq!(question, "new question");
        }
        other => panic!("expected Loading to persist, got {other:?}"),
    }
}

#[test]
fn btw_result_for_dismissed_popup_does_not_resurrect_it() {
    // User hit Esc — don't pop the window back up when the background
    // task finally finishes.
    let mut app = make_app();
    app.btw_popup.show_loading("q".to_string());
    app.btw_popup.dismiss();
    app.process_btw_result(BtwResult {
        question: "q".to_string(),
        outcome: Ok("late answer".to_string()),
    });
    assert!(!app.btw_popup.is_visible());
}

#[test]
fn btw_result_ok_transitions_popup_to_ready() {
    let mut app = make_app();
    app.btw_popup.show_loading("q".to_string());
    app.process_btw_result(BtwResult {
        question: "q".to_string(),
        outcome: Ok("the answer".to_string()),
    });
    match app.btw_popup.state() {
        super::super::btw_popup::BtwState::Ready { answer, .. } => {
            assert_eq!(answer, "the answer");
        }
        other => panic!("expected Ready, got {other:?}"),
    }
}

#[test]
fn btw_result_err_transitions_popup_to_error() {
    let mut app = make_app();
    app.btw_popup.show_loading("q".to_string());
    app.process_btw_result(BtwResult {
        question: "q".to_string(),
        outcome: Err("provider down".to_string()),
    });
    match app.btw_popup.state() {
        super::super::btw_popup::BtwState::Error { error, .. } => {
            assert_eq!(error, "provider down");
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

// Transcript pager (Ctrl+T) — opening, routing, dismissal.

#[test]
fn ctrl_t_opens_transcript_pager_from_idle() {
    let mut app = make_app();
    assert!(matches!(app.state, AppState::Idle));
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    assert!(matches!(app.state, AppState::TranscriptPager));
    assert!(app.transcript_pager.visible);
}

#[test]
fn keys_route_to_pager_while_open_and_skip_composer() {
    let mut app = make_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    // While the pager is open, typing 'q' must dismiss the pager rather
    // than appearing in the composer (which would happen if dispatch leaked).
    app.handle_key(key(KeyCode::Char('q'))).unwrap();
    assert!(matches!(app.state, AppState::Idle));
    assert!(!app.transcript_pager.visible);
    assert!(app.composer.is_empty(), "composer must not receive 'q'");
}

#[test]
fn esc_in_pager_dismisses_back_to_idle() {
    let mut app = make_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert!(matches!(app.state, AppState::Idle));
    assert!(!app.transcript_pager.visible);
}

// Alt-screen wrap — emit EnterAltScreen / LeaveAltScreen and
// surface the desired alt-screen state to the event loop.
//
// Regression guard: if any of these break, large popups will paint into
// the inline viewport and clip / overwrite the composer.

#[test]
fn ctrl_t_emits_enter_alt_screen() {
    let mut app = make_app();
    let action = app
        .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    assert!(
        matches!(action, AppAction::EnterAltScreen),
        "Ctrl+T must emit EnterAltScreen so run_event_loop can call tui.enter_alt_screen()"
    );
    assert!(app.wants_alt_screen());
}

#[test]
fn dismissing_pager_emits_leave_alt_screen() {
    let mut app = make_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    let action = app.handle_key(key(KeyCode::Esc)).unwrap();
    assert!(
        matches!(action, AppAction::LeaveAltScreen),
        "Dismissing the pager must emit LeaveAltScreen so the inline viewport restores"
    );
    assert!(!app.wants_alt_screen());
}

#[test]
fn settings_popup_show_drives_wants_alt_screen() {
    let mut app = make_app();
    assert!(!app.wants_alt_screen());
    let client = app.client.clone();
    app.settings_popup.show(&app.config, &client);
    assert!(
        app.wants_alt_screen(),
        "settings popup must request alt-screen surface"
    );
    app.settings_popup.dismiss();
    assert!(!app.wants_alt_screen());
}

#[test]
fn anchored_popups_do_not_request_alt_screen() {
    // Genuinely inline popups — command_popup / file_popup / plan_overlay —
    // render via `popup_rect_above` (anchored above the composer, clamped to
    // the viewport), so they must NOT flip wants_alt_screen.
    let mut app = make_app();
    app.command_popup.update_filter("/");
    assert!(app.command_popup.is_visible());
    assert!(
        !app.wants_alt_screen(),
        "command_popup is anchored/inline; alt-screen must not be requested"
    );
}

/// Regression: `/model` panicked ratatui ("index outside of buffer") because
/// `model_popup` renders through the centered `popup_area` overlay — exactly
/// like `settings_popup` — yet was missing from `wants_alt_screen`. Without the
/// alt-screen surface it rendered into the short, bottom-anchored inline
/// viewport, and the centered modal landed above the buffer. Any popup using
/// `popup_area` (the centered 60%×80% modal) MUST request the alt-screen
/// surface so the modal has a full-terminal buffer to center within.
#[test]
fn centered_overlay_popups_request_alt_screen() {
    let mut app = make_app();
    let client = app.client.clone();

    app.model_popup.show(&app.config, &client);
    assert!(app.model_popup.is_visible());
    assert!(
        app.wants_alt_screen(),
        "model_popup renders the centered popup_area modal; it must request alt-screen"
    );
    app.model_popup.dismiss();
    assert!(!app.wants_alt_screen());

    app.theme_popup.show(&app.config);
    assert!(app.theme_popup.is_visible());
    assert!(
        app.wants_alt_screen(),
        "theme_popup renders the centered popup_area modal; it must request alt-screen"
    );
}

#[test]
fn ctrl_t_in_pager_dismisses_back_to_idle() {
    let mut app = make_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    assert!(matches!(app.state, AppState::Idle));
}

#[test]
fn slash_in_pager_enters_search_mode_not_composer() {
    let mut app = make_app();
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .unwrap();
    app.handle_key(key(KeyCode::Char('/'))).unwrap();
    assert!(app.transcript_pager.is_searching());
    assert!(app.composer.is_empty(), "composer must not receive '/'");
}

/// Inline-viewport mode: Up arrow with an empty composer falls through
/// to composer history navigation (no app-side scroll model intercepts
/// it). Pre-port this would have been hijacked by Rule B for wheel
/// scrolling — that branch is gone now that the terminal owns scrolling.
#[test]
fn up_arrow_with_empty_composer_recalls_history() {
    let mut app = make_app();
    app.composer.set_text("first");
    app.composer.handle_key(key(KeyCode::Enter));
    app.composer.set_text("second");
    app.composer.handle_key(key(KeyCode::Enter));
    assert!(
        app.composer.is_empty(),
        "composer must be empty after submit"
    );

    app.handle_key(key(KeyCode::Up)).unwrap();

    assert_eq!(
        app.composer.text(),
        "second",
        "Up with empty composer must recall most recent history entry"
    );
    assert!(app.composer.is_browsing_history());
}

/// A draft that starts with `/` but names no command (a path, a typo) shows
/// no popup rows, so the composer keeps its keys: Up still recalls history.
#[test]
fn a_slash_draft_that_matches_no_command_leaves_the_keys_with_the_composer() {
    let mut app = make_app();
    app.composer.set_text("first");
    app.composer.handle_key(key(KeyCode::Enter));

    // Set, not typed: keys this fast would be held as a paste burst.
    app.composer.set_text("/zzzzzz");
    app.sync_popups_with_composer();
    assert!(
        !app.command_popup.is_visible(),
        "no command matches, so no popup is open"
    );

    app.handle_key(key(KeyCode::Up)).unwrap();
    assert_eq!(
        app.composer.text(),
        "first",
        "Up must reach the composer's history, not an empty popup"
    );
}

// --- Reverse-incremental history search (Ctrl+R) routing ---

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

#[test]
fn ctrl_r_enters_history_search_mode() {
    let mut app = make_app();
    app.composer.set_text("prev");
    app.composer.handle_key(key(KeyCode::Enter));

    app.handle_key(ctrl('r')).unwrap();
    assert!(app.composer.is_searching());
    // Empty query yields preview of newest entry.
    assert_eq!(app.composer.text(), "prev");
}

#[test]
fn ctrl_p_escape_hatch_preserved_after_cancel() {
    // Regression guard: after canceling search, Ctrl+P must still
    // navigate composer history (existing invariant).
    let mut app = make_app();
    app.composer.set_text("recalled");
    app.composer.handle_key(key(KeyCode::Enter));

    app.handle_key(ctrl('r')).unwrap();
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert!(!app.composer.is_searching());

    app.handle_key(ctrl('p')).unwrap();
    assert_eq!(app.composer.text(), "recalled");
    assert!(app.composer.is_browsing_history());
}

#[test]
fn search_enter_accepts_then_next_enter_submits() {
    let mut app = make_app();
    app.composer.set_text("prev cmd");
    app.composer.handle_key(key(KeyCode::Enter));

    app.handle_key(ctrl('r')).unwrap();
    app.handle_key(key(KeyCode::Char('p'))).unwrap();
    assert_eq!(app.composer.text(), "prev cmd");
    // First Enter accepts and exits search, keeps text in composer.
    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert!(!app.composer.is_searching());
    assert_eq!(app.composer.text(), "prev cmd");
}

// --- Context-usage % (surfaced in footer) ---
//
// Regression guards for the "ctx 100% but autocompaction never ran" bug.
// The footer percent must reflect the *current* context window
// (last_prompt_tokens) — not cumulative session token counts. If anyone
// reintroduces `+=` accumulation in handle_event_usage these tests fail.

fn usage(prompt_tokens: u64) -> cortex::llm::UsageData {
    cortex::llm::UsageData {
        prompt_tokens,
        ..Default::default()
    }
}

/// The model's whole window: the footer's denominator.
fn window(app: &App<'_>) -> u64 {
    cortex::llm::model_registry::context_window_for(&app.config.llm.model) as u64
}

#[test]
fn ctx_pct_zero_by_default() {
    let app = make_app();
    assert_eq!(app.compute_context_pct(), 0);
}

#[test]
fn ctx_pct_reflects_current_context_not_cumulative_session_tokens() {
    // Bug being guarded: `compute_context_pct` summed
    // session_prompt_tokens + session_completion_tokens, both `+=` per
    // turn, so ten turns at 25% each saturated the gauge to 100% even
    // though the live context was still ~25%.
    let mut app = make_app();
    let max = window(&app);
    let quarter = max / 4;
    for _ in 0..10 {
        app.process_agent_event(AgentEvent::Usage(usage(quarter)));
    }
    // Cumulative would be 250%-clamped-to-100. Correct is ~25%.
    let pct = app.compute_context_pct();
    assert!(
        (24..=26).contains(&pct),
        "expected ~25%, got {pct}% (cumulative regression)"
    );
}

#[test]
fn ctx_pct_drops_after_history_compacted_event() {
    let mut app = make_app();
    let max = window(&app);
    // Drive the gauge up to 90%.
    app.process_agent_event(AgentEvent::Usage(usage((max * 90) / 100)));
    assert!(app.compute_context_pct() >= 89);
    // Compaction event should snap the gauge to the post-compaction size.
    app.process_agent_event(AgentEvent::HistoryCompacted {
        dropped: 5,
        before_tokens: ((max * 90) / 100) as usize,
        after_tokens: (max / 4) as usize,
        iterative: false,
    });
    let pct = app.compute_context_pct();
    assert!(
        (24..=26).contains(&pct),
        "expected ctx % to drop to ~25% after compaction, got {pct}%"
    );
}

#[test]
fn ctx_pct_clamps_to_100_on_overflow() {
    let mut app = make_app();
    let max = window(&app);
    app.last_prompt_tokens = max * 5;
    assert_eq!(app.compute_context_pct(), 100);
}

fn qm(text: &str) -> QueuedMessage {
    QueuedMessage {
        text: text.to_string(),
        images: Vec::new(),
    }
}

// --- Mention expansion wiring (regression guard) ---
//
// If submit stops running `cortex::mentions::expand_mentions`, the TUI
// silently falls back to firing `read_file`/`list_dir` tool calls (slow,
// one extra turn per mention). These tests assert:
//   1. the outgoing `AppAction::SendMessage.input` contains the
//      `<attached_file>` block for an `@path` in the user text,
//   2. a `HistoryCell::MentionCard` is inserted for each resolved
//      mention so the user sees the `Read foo (N lines)` row.
// Both conditions must hold together; either alone is a regression.

#[test]
fn handle_submit_expands_at_file_mention_into_outgoing_message() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("note.md");
    std::fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();
    let mut app = make_app();
    let input = format!("summarize @{} please", file.display());

    let action = app.handle_submit(&input).unwrap();

    match action {
        AppAction::SendMessage { input: sent, .. } => {
            assert!(
                sent.contains("<attached_file"),
                "outgoing input missing <attached_file>: {sent}"
            );
            assert!(
                sent.contains("alpha\nbeta\ngamma"),
                "outgoing input missing file content"
            );
        }
        _ => panic!("expected SendMessage"),
    }

    let has_card = app.cells.iter().any(|c| {
        matches!(c, HistoryCell::MentionCard { label } if label.starts_with("Read ") && label.contains("(3 lines)"))
    });
    let card_labels: Vec<String> = app
        .cells
        .iter()
        .filter_map(|c| match c {
            HistoryCell::MentionCard { label } => Some(label.clone()),
            _ => None,
        })
        .collect();
    assert!(
        has_card,
        "expected a `Read … (3 lines)` MentionCard in transcript; got cards: {card_labels:?}"
    );
}

#[test]
fn handle_submit_without_mentions_emits_no_cards() {
    // Guard against the expander accidentally injecting a card or
    // block for plain text (e.g. email addresses, words with `@`).
    let mut app = make_app();
    let action = app.handle_submit("ping foo@bar.com how are you").unwrap();
    match action {
        AppAction::SendMessage { input, .. } => {
            assert!(
                !input.contains("<attached_file"),
                "email must not trigger an attachment: {input}"
            );
        }
        _ => panic!("expected SendMessage"),
    }
    assert!(app
        .cells
        .iter()
        .all(|c| !matches!(c, HistoryCell::MentionCard { .. })));
}

#[test]
fn handle_queued_submit_also_expands_mentions() {
    // Queued sends go through a different function; must also expand.
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("q.md");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let mut app = make_app();
    let text = format!("@{} ?", file.display());
    let action = app.handle_queued_submit(qm(&text)).unwrap();
    match action {
        AppAction::SendMessage { input, .. } => {
            assert!(
                input.contains("<attached_file"),
                "queued submit must also expand mentions: {input}"
            );
        }
        _ => panic!("expected SendMessage"),
    }
    assert!(app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::MentionCard { .. })));
}

#[test]
fn drain_pushes_user_cell_to_history() {
    // Queued messages are not echoed to scrollback at queue time —
    // the user cell is pushed when the queued message actually drains.
    let mut app = make_app();
    let before = app.cells.len();
    app.handle_queued_submit(qm("hello queued")).unwrap();
    let user_cell = app
        .cells
        .iter()
        .find_map(|c| match c {
            HistoryCell::User { text } if text == "hello queued" => Some(text.clone()),
            _ => None,
        })
        .expect("drain must push the queued message as a User cell");
    assert_eq!(user_cell, "hello queued");
    // User cell + Assistant streaming cell, at minimum.
    assert!(app.cells.len() > before);
}

#[test]
fn queueing_during_streaming_does_not_push_history_cell() {
    // While streaming, pressing Enter on text should add to the queue
    // only — no echo cells in scrollback. Bug regression: dual-render
    // path produced only a thin highlight sliver in the transcript.
    use crossterm::event::{KeyEvent, KeyModifiers};
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    // No steer_tx → fallback queue path.
    app.steer_tx = None;
    app.composer.set_text("queued while busy");
    let cells_before = app.cells.len();

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();

    assert_eq!(
        app.cells.len(),
        cells_before,
        "queueing must not push any cells to scrollback"
    );
    assert_eq!(app.queued_messages.len(), 1);
    assert_eq!(app.queued_messages[0].text, "queued while busy");
    assert!(app.composer.text().is_empty());
}

#[test]
fn test_tab_queues_multiple() {
    let mut app = make_app();
    app.queued_messages.push_back(qm("first"));
    app.queued_messages.push_back(qm("second"));
    app.queued_messages.push_back(qm("third"));

    assert_eq!(app.queued_messages.len(), 3);
    assert_eq!(app.pop_next_queued().unwrap().text, "first");
    assert_eq!(app.pop_next_queued().unwrap().text, "second");
    assert_eq!(app.pop_next_queued().unwrap().text, "third");
    assert!(app.pop_next_queued().is_none());
}

#[test]
fn test_esc_clears_queue() {
    let mut app = make_app();
    app.queued_messages.push_back(qm("a"));
    app.queued_messages.push_back(qm("b"));

    app.queued_messages.clear();

    assert!(app.queued_messages.is_empty());
}

#[test]
fn test_alt_up_pops_last() {
    let mut app = make_app();
    app.queued_messages.push_back(qm("a"));
    app.queued_messages.push_back(qm("b"));
    app.queued_messages.push_back(qm("c"));

    let last = app.queued_messages.pop_back().unwrap();
    assert_eq!(last.text, "c");
    assert_eq!(app.queued_messages.len(), 2);
    assert_eq!(app.queued_messages[0].text, "a");
    assert_eq!(app.queued_messages[1].text, "b");
}

#[test]
fn test_drain_pops_front() {
    let mut app = make_app();
    app.queued_messages.push_back(qm("first"));
    app.queued_messages.push_back(qm("second"));

    let popped = app.pop_next_queued().unwrap();
    assert_eq!(popped.text, "first");
    assert_eq!(app.queued_messages.len(), 1);
    assert_eq!(app.queued_messages[0].text, "second");
}

#[test]
fn test_queue_preview_height() {
    let mut app = make_app();
    let w = 80u16;

    // Empty queue
    assert_eq!(app.compute_queue_preview_height(w), 0);

    // 1 short message: header(1) + body(1) + hint(1) = 3
    app.queued_messages.push_back(qm("a"));
    assert_eq!(app.compute_queue_preview_height(w), 3);

    // 3 short messages: header(1) + body(3) + hint(1) = 5
    app.queued_messages.push_back(qm("b"));
    app.queued_messages.push_back(qm("c"));
    assert_eq!(app.compute_queue_preview_height(w), 5);

    // 5 messages: only first 3 shown (no overflow line), height unchanged
    app.queued_messages.push_back(qm("d"));
    app.queued_messages.push_back(qm("e"));
    assert_eq!(app.compute_queue_preview_height(w), 5);
}

#[test]
fn test_queue_preview_height_wraps_long_message() {
    let mut app = make_app();
    // inner width = 20 - 4 = 16; message of 50 chars wraps to ~4 lines,
    // capped at 3 + 1 overflow line.
    let long = "a".repeat(50);
    app.queued_messages.push_back(qm(&long));
    let h = app.compute_queue_preview_height(20);
    // header(1) + 3 wrapped + 1 overflow + hint(1) = 6
    assert_eq!(h, 6);
}

// --- Interrupt preserves queued messages ---

#[test]
fn interrupt_restores_queued_to_composer() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    app.cancel_token = Some(CancellationToken::new());
    app.queued_messages.push_back(qm("msg1"));
    app.queued_messages.push_back(qm("msg2"));
    app.queued_messages.push_back(qm("msg3"));

    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert!(app.queued_messages.is_empty());
    assert_eq!(app.composer.text(), "msg1\nmsg2\nmsg3");
    let sys = last_system_text(&app).unwrap();
    assert!(sys.contains("restored to composer"));
}

#[test]
fn interrupt_empty_queue_shows_interrupted() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    app.cancel_token = Some(CancellationToken::new());

    app.handle_key(key(KeyCode::Esc)).unwrap();

    let sys = last_system_text(&app).unwrap();
    assert_eq!(sys, "[interrupted]");
}

// --- /cancel slash command ---

#[test]
fn cmd_cancel_with_in_flight_token_cancels_and_clears() {
    let mut app = make_app();
    let token = CancellationToken::new();
    app.cancel_token = Some(token.clone());

    let action = app.cmd_cancel().unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(token.is_cancelled());
    assert!(app.cancel_token.is_none());
    let sys = last_system_text(&app).unwrap();
    assert_eq!(sys, "[cancelled]");
}

#[test]
fn cmd_cancel_without_in_flight_token_reports_nothing() {
    let mut app = make_app();
    app.cancel_token = None;

    let action = app.cmd_cancel().unwrap();
    assert!(matches!(action, AppAction::Continue));
    let sys = last_system_text(&app).unwrap();
    assert_eq!(sys, "Nothing to cancel.");
}

#[test]
fn cancel_typed_mid_stream_interrupts_instead_of_steering() {
    // /cancel typed into the composer during streaming must not be sent
    // as a mid-turn steer — it should behave the same as pressing Esc.
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    let token = CancellationToken::new();
    app.cancel_token = Some(token.clone());
    app.composer.set_text("/cancel");

    app.handle_key(key(KeyCode::Enter)).unwrap();

    assert!(token.is_cancelled());
    assert!(app.cancel_token.is_none());
    assert!(matches!(app.state, AppState::Idle));
    let sys = last_system_text(&app).unwrap();
    assert_eq!(sys, "[cancelled]");
}

#[test]
fn interrupt_with_existing_composer_text() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    app.cancel_token = Some(CancellationToken::new());
    app.composer.set_text("draft");
    app.queued_messages.push_back(qm("queued"));

    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert_eq!(app.composer.text(), "draft\nqueued");
}

#[test]
fn esc_during_streaming_cancels_even_with_event_rx_backlog() {
    // Regression: a hot LLM stream keeps `event_rx` perpetually ready.
    // The fix lives in `run_event_loop`'s biased select! (terminal-input
    // arm now polled before the agent-event arm) — this test pins the
    // App-level contract the fix relies on: handle_key(Esc) cancels the
    // turn synchronously without depending on `event_rx` being drained.
    // If a future change makes Esc handling consume from event_rx or
    // otherwise gate on it, this test will fail.
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    let token = CancellationToken::new();
    app.cancel_token = Some(token.clone());

    // Backlog of agent events sitting in the channel — simulating a
    // mid-stream burst of TextDelta tokens that biased select would
    // otherwise prefer.
    let (tx, rx) = mpsc::channel::<AgentEvent>(256);
    for i in 0..100 {
        tx.try_send(AgentEvent::TextDelta(format!("tok{i}")))
            .expect("backlog send");
    }
    app.event_rx = Some(rx);

    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert!(token.is_cancelled(), "Esc must cancel the turn token");
    assert!(app.cancel_token.is_none(), "cancel_token must be taken");
    assert!(
        matches!(app.state, AppState::Idle),
        "Esc must drop streaming state to Idle"
    );
    assert!(app.event_rx.is_none(), "Esc must drop event_rx");
    assert_eq!(last_system_text(&app).unwrap(), "[interrupted]");

    // Dropping event_rx without draining must close the channel — i.e.
    // Esc handling did not pull events off the queue. If a future change
    // routes Esc through the agent-event path, the receiver would still
    // be alive and the sender would not see the close.
    assert!(
        tx.is_closed(),
        "event_rx must be dropped, closing the channel"
    );
}

// --- Channel close robustness ---

#[test]
fn channel_close_with_queue_pauses() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    app.queued_messages.push_back(qm("pending"));

    app.handle_agent_channel_closed();

    assert!(app.last_turn_errored);
    assert_eq!(app.queued_messages.len(), 1);
    let sys = last_system_text(&app).unwrap();
    assert!(sys.contains("queue paused"));
}

#[test]
fn channel_close_empty_queue_no_error() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };

    app.handle_agent_channel_closed();

    assert!(!app.last_turn_errored);
}

// --- Backtrack mode ---

#[test]
fn backtrack_enters_on_esc_empty_composer() {
    let mut app = make_app();
    app.cells.push(HistoryCell::User {
        text: "hello".to_string(),
    });
    app.cells
        .push(HistoryCell::assistant("hi".to_string(), false));
    app.cells.push(HistoryCell::User {
        text: "world".to_string(),
    });

    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert!(matches!(
        app.backtrack,
        BacktrackPhase::Selecting { cursor: 0, .. }
    ));
}

#[test]
fn backtrack_no_user_messages_noop() {
    let mut app = make_app();
    app.cells.push(HistoryCell::System {
        text: "welcome".to_string(),
    });

    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert!(matches!(app.backtrack, BacktrackPhase::Inactive));
}

#[test]
fn backtrack_esc_cancels() {
    let mut app = make_app();
    app.cells.push(HistoryCell::User {
        text: "hello".to_string(),
    });

    app.handle_key(key(KeyCode::Esc)).unwrap(); // enter backtrack
    assert!(matches!(app.backtrack, BacktrackPhase::Selecting { .. }));

    app.handle_key(key(KeyCode::Esc)).unwrap(); // cancel
    assert!(matches!(app.backtrack, BacktrackPhase::Inactive));
}

#[test]
fn backtrack_navigate_and_select() {
    let mut app = make_app();
    app.cells.push(HistoryCell::User {
        text: "first".to_string(),
    });
    app.cells
        .push(HistoryCell::assistant("resp1".to_string(), false));
    app.cells.push(HistoryCell::User {
        text: "second".to_string(),
    });
    app.cells
        .push(HistoryCell::assistant("resp2".to_string(), false));

    // Enter backtrack (cursor starts at 0 = most recent)
    app.handle_key(key(KeyCode::Esc)).unwrap();

    // Navigate up to select first (older) message
    app.handle_key(key(KeyCode::Up)).unwrap();

    // Select it
    let action = app.handle_key(key(KeyCode::Enter)).unwrap();

    assert!(matches!(
        action,
        AppAction::RewindTo {
            nth_user_message: 0
        }
    ));
    assert_eq!(app.composer.text(), "first");
    // Cells should be truncated to before the first user message
    assert_eq!(app.cells.len(), 0);
    assert!(matches!(app.backtrack, BacktrackPhase::Inactive));
}

#[test]
fn backtrack_not_triggered_with_text_in_composer() {
    let mut app = make_app();
    app.cells.push(HistoryCell::User {
        text: "hello".to_string(),
    });
    app.composer.set_text("draft");

    // Esc with text in composer should NOT enter backtrack — it goes to composer's Esc handler
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert!(matches!(app.backtrack, BacktrackPhase::Inactive));
}

// --- /tools command ---

fn last_system_text(app: &App) -> Option<String> {
    app.cells.iter().rev().find_map(|c| match c {
        HistoryCell::System { text } => Some(text.clone()),
        _ => None,
    })
}

#[test]
fn preparing_event_adds_thinking_cell() {
    let mut app = make_app();
    app.process_agent_event(AgentEvent::Preparing);
    assert!(matches!(
        app.cells.last(),
        Some(HistoryCell::Thinking { text }) if text.is_empty()
    ));
}

/// Spec: the transcript shows the text of the attempt that completes. The
/// text of an earlier tool iteration stays.
#[test]
fn a_text_retraction_removes_the_streamed_partial() {
    let assistant_texts = |app: &App| -> Vec<String> {
        app.cells
            .iter()
            .filter_map(|cell| match cell {
                HistoryCell::Assistant { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };

    let mut app = make_app();
    app.process_agent_event(AgentEvent::TextDelta("The answer is f\u{f6}".into()));
    app.process_agent_event(AgentEvent::TextRetracted { bytes: 17 });
    assert!(
        assistant_texts(&app).is_empty(),
        "an empty assistant cell must not stay"
    );
    app.process_agent_event(AgentEvent::TextDelta("The answer is forty-two.".into()));
    assert_eq!(assistant_texts(&app), vec!["The answer is forty-two."]);

    let mut app = make_app();
    app.process_agent_event(AgentEvent::TextDelta("I will check. ".into()));
    app.process_agent_event(AgentEvent::TextDelta("It is fo".into()));
    app.process_agent_event(AgentEvent::TextRetracted { bytes: 8 });
    app.process_agent_event(AgentEvent::TextDelta("It is forty-two.".into()));
    assert_eq!(
        assistant_texts(&app),
        vec!["I will check. It is forty-two."]
    );

    // With no assistant cell there is nothing to remove.
    let mut app = make_app();
    app.process_agent_event(AgentEvent::TextRetracted { bytes: 5 });
    assert!(assistant_texts(&app).is_empty());
}

#[test]
fn text_delta_removes_preparing_placeholder() {
    let mut app = make_app();
    app.process_agent_event(AgentEvent::Preparing);
    app.process_agent_event(AgentEvent::TextDelta("Hello".into()));
    // The empty Thinking cell should be gone, replaced with Assistant
    assert!(!matches!(
        app.cells.first(),
        Some(HistoryCell::Thinking { text }) if text.is_empty()
    ));
    assert!(matches!(
        app.cells.last(),
        Some(HistoryCell::Assistant { text, .. }) if text == "Hello"
    ));
}

#[test]
fn text_delta_preserves_nonempty_thinking() {
    let mut app = make_app();
    app.cells.push(HistoryCell::Thinking {
        text: "some thought".into(),
    });
    app.process_agent_event(AgentEvent::TextDelta("Hello".into()));
    // Thinking cell should still be there (non-empty, not a placeholder)
    assert!(matches!(
        &app.cells[0],
        HistoryCell::Thinking { text } if text == "some thought"
    ));
    assert!(matches!(
        app.cells.last(),
        Some(HistoryCell::Assistant { text, .. }) if text == "Hello"
    ));
}

#[test]
fn preparing_then_thinking_delta_appends() {
    let mut app = make_app();
    app.process_agent_event(AgentEvent::Preparing);
    app.process_agent_event(AgentEvent::ThinkingDelta("reasoning...".into()));
    assert_eq!(app.cells.len(), 1);
    assert!(matches!(
        app.cells.last(),
        Some(HistoryCell::Thinking { text }) if text == "reasoning..."
    ));
}

// --- Slash command handling ---

#[test]
fn unknown_slash_command_rejected() {
    let mut app = make_app();
    let result = app.handle_submit("/foobar").unwrap();
    assert!(matches!(result, AppAction::Continue));
    let has_unknown_msg = app.cells.iter().any(|c| {
        matches!(
            c, HistoryCell::System { text } if text.contains("Unknown command")
        )
    });
    assert!(has_unknown_msg, "should show unknown command message");
}

#[test]
fn unknown_slash_command_not_sent_to_agent() {
    let mut app = make_app();
    app.handle_submit("/notacommand").unwrap();
    // Should NOT create a User cell (which would mean it was sent to the agent)
    let has_user_cell = app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::User { .. }));
    assert!(
        !has_user_cell,
        "unknown slash command should not be sent to agent"
    );
}

#[test]
fn help_command_works() {
    let mut app = make_app();
    let result = app.handle_submit("/help").unwrap();
    assert!(matches!(result, AppAction::Continue));
    let has_help = app.cells.iter().any(|c| {
        matches!(
            c, HistoryCell::System { text } if text.contains("/help")
        )
    });
    assert!(has_help, "should show help text");
}

#[test]
fn mode_prefix_command_not_rejected() {
    let mut app = make_app();
    let result = app.handle_submit("/mode execute").unwrap();
    assert!(matches!(result, AppAction::Continue));
    // Should show mode change message, not "Unknown command"
    let has_unknown = app.cells.iter().any(|c| {
        matches!(
            c, HistoryCell::System { text } if text.contains("Unknown command")
        )
    });
    assert!(
        !has_unknown,
        "/mode execute should not be treated as unknown"
    );
}

#[test]
fn settings_prefix_not_rejected() {
    let mut app = make_app();
    let _ = app.handle_submit("/settings temperature 0.5").unwrap();
    // Should either update or error, not "Unknown command"
    let has_unknown = app.cells.iter().any(|c| {
        matches!(
            c, HistoryCell::System { text } if text.contains("Unknown command")
        )
    });
    assert!(
        !has_unknown,
        "/settings key value should not be treated as unknown"
    );
}

#[test]
fn plan_prefix_not_rejected() {
    let mut app = make_app();
    let _result = app.handle_submit("/plan hello").unwrap();
    let has_unknown = app.cells.iter().any(|c| {
        matches!(
            c, HistoryCell::System { text } if text.contains("Unknown command")
        )
    });
    assert!(!has_unknown, "/plan <msg> should not be treated as unknown");
}

#[test]
fn plan_toggle_sets_collaboration_mode_to_plan() {
    let mut app = make_app();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Execute
    );
    let _ = app.handle_submit("/plan").unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan,
        "/plan should switch collaboration mode to Plan"
    );
    assert_eq!(
        app.previous_collab_mode,
        Some(CollaborationMode::Execute),
        "/plan should stash the previous mode for restore"
    );
}

#[test]
fn plan_toggle_twice_restores_previous_mode() {
    let mut app = make_app();
    app.config.conversation.collaboration_mode = CollaborationMode::Execute;
    let _ = app.handle_submit("/plan").unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan
    );
    let _ = app.handle_submit("/plan").unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Execute,
        "toggling /plan a second time should restore the prior mode"
    );
    assert_eq!(app.previous_collab_mode, None);
}

#[test]
fn mode_plan_stashes_previous_mode() {
    let mut app = make_app();
    app.config.conversation.collaboration_mode = CollaborationMode::Execute;
    let _ = app.handle_submit("/mode plan").unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan
    );
    assert_eq!(app.previous_collab_mode, Some(CollaborationMode::Execute));
}

#[test]
fn mode_switch_away_from_plan_clears_previous() {
    let mut app = make_app();
    let _ = app.handle_submit("/plan").unwrap();
    assert_eq!(app.previous_collab_mode, Some(CollaborationMode::Execute));
    let _ = app.handle_submit("/mode execute").unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Execute
    );
    assert_eq!(
        app.previous_collab_mode, None,
        "leaving Plan via /mode should clear the stashed prior mode"
    );
}

#[test]
fn shift_tab_cycles_modes_and_manages_previous_collab_mode() {
    // Shift+Tab (BackTab) is the only keyboard path through
    // `cycle_collaboration_mode`. Cycle is Execute ↔ Plan only — there is
    // no Default mode. Invariant: stash the prior mode when *entering*
    // Plan so the post-turn review overlay can restore it; clear when
    // leaving Plan.
    let mut app = make_app();
    let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);

    // Execute → Plan. Entering Plan stashes Execute.
    app.handle_key(back_tab).unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan
    );
    assert_eq!(
        app.previous_collab_mode,
        Some(CollaborationMode::Execute),
        "entering Plan must stash the prior mode for restore"
    );

    // Plan → Execute. Leaving Plan must clear the stash.
    app.handle_key(back_tab).unwrap();
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Execute
    );
    assert_eq!(
        app.previous_collab_mode, None,
        "leaving Plan via cycle must clear the stashed mode"
    );
}

/// One way the mode can change, applied to an app.
type ModeChange = Box<dyn Fn(&mut App<'static>)>;

#[test]
fn every_mode_change_is_queued_for_the_daemon() {
    // The daemon's tool gate reads its own settings, not the TUI's config.
    // A mode change that is not queued for the daemon leaves Plan mode
    // read-write: the agent ran `touch` under a TUI that said [plan].
    let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
    let cases: Vec<(&str, ModeChange, CollaborationMode)> = vec![
        (
            "/mode plan",
            Box::new(|a| drop(a.try_handle_command("/mode plan"))),
            CollaborationMode::Plan,
        ),
        (
            "/plan",
            Box::new(|a| drop(a.try_handle_command("/plan"))),
            CollaborationMode::Plan,
        ),
        (
            "shift+tab",
            Box::new(move |a| drop(a.handle_key(back_tab).unwrap())),
            CollaborationMode::Plan,
        ),
        (
            "failed plan turn rolls back",
            Box::new(|a| {
                a.previous_collab_mode = Some(CollaborationMode::Execute);
                a.config.conversation.collaboration_mode = CollaborationMode::Plan;
                a.process_agent_event(AgentEvent::Error("boom".into()));
            }),
            CollaborationMode::Execute,
        ),
    ];
    for (label, act, expected) in cases {
        let mut app = make_app();
        act(&mut app);
        assert_eq!(
            app.config.conversation.collaboration_mode, expected,
            "{label}: wrong local mode"
        );
        assert!(
            app.mode_sync_pending,
            "{label}: mode not queued for the daemon"
        );
    }

    // Asking for the mode already in force changes nothing and sends nothing.
    let mut app = make_app();
    drop(app.try_handle_command("/mode execute"));
    assert!(
        !app.mode_sync_pending,
        "a no-op /mode must not write a setting"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_command_returns_at_once_and_reports_when_done() {
    // `/heal` used to block the event loop for its whole RPC: keys and
    // redraws stopped for tens of seconds with no sign of life.
    let mut app = make_app();
    let (release, gate) = tokio::sync::oneshot::channel::<()>();
    app.run_in_background("Working on it.", |_c| async move {
        gate.await.unwrap();
        "Done.".to_string()
    });
    // Returned while the work is still waiting: the loop was not held.
    let shown = |app: &App<'_>| {
        app.cells
            .iter()
            .filter_map(|c| match c {
                HistoryCell::System { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&app), ["Working on it."]);
    let rx = app.notice_rx.as_mut().unwrap();
    assert!(rx.try_recv().is_err(), "no result before the work ends");

    release.send(()).unwrap();
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .unwrap();
    assert_eq!(done.as_deref(), Some("Done."));
}

/// Text and thinking that precede a tool call can never receive another
/// delta: the next response opens its own cells after the tool result. They
/// used to stay marked as streaming all turn, so the stability walk stopped
/// at them and every tool cell behind them sat in the height-capped viewport
/// until the turn ended. A long tool-heavy turn then clipped its own history.
#[test]
fn cells_before_a_tool_call_flush_to_scrollback_mid_turn() {
    for thinking_first in [false, true] {
        let mut app = make_app();
        app.process_external_event(AgentEvent::Preparing);
        if thinking_first {
            app.process_external_event(AgentEvent::ThinkingDelta("weighing it".into()));
        }
        app.process_external_event(AgentEvent::TextDelta("Let me look.".into()));
        app.process_external_event(AgentEvent::ToolExecuting {
            tool_call_id: "t1".into(),
            name: "read_file".into(),
            args: "{}".into(),
        });
        app.process_external_event(AgentEvent::ToolResult {
            tool_call_id: "t1".into(),
            name: "read_file".into(),
            result: "ok".into(),
            images: Vec::new(),
        });
        // Second call in the same turn: the first call's cells are history.
        app.process_external_event(AgentEvent::Preparing);
        app.process_external_event(AgentEvent::ToolExecuting {
            tool_call_id: "t2".into(),
            name: "read_file".into(),
            args: "{}".into(),
        });
        assert!(matches!(app.state, AppState::Streaming { .. }));

        app.flush_stable_cells(80);

        let last_tool_start = app
            .cells
            .iter()
            .rposition(|c| matches!(c, HistoryCell::ToolStart { .. }))
            .unwrap();
        assert_eq!(
            app.cells_emitted,
            last_tool_start,
            "everything before the open tool call must be in scrollback \
             (thinking_first={thinking_first}, {} cells)",
            app.cells.len()
        );
    }
}

#[test]
fn switching_conversations_drops_input_written_for_the_old_one() {
    // Every path into another conversation leaves the old one's input behind:
    // a queued follow-up would submit into the wrong conversation, and an
    // unacknowledged steer would linger in the new one's pending preview.
    for cmd in ["/new", "/resume abc123"] {
        let mut app = make_app();
        app.queued_messages.push_back(qm("for the old chat"));
        app.pending_steers.push_back("steer the old turn".into());
        app.session_prompt_tokens = 900;

        drop(app.try_handle_command(cmd));

        assert!(app.queued_messages.is_empty(), "{cmd}");
        assert!(app.pending_steers.is_empty(), "{cmd}");
        assert_eq!(app.session_prompt_tokens, 0, "{cmd}");
    }
}

#[test]
fn a_tool_call_after_new_or_resume_does_not_index_past_the_transcript() {
    // `/new` cleared the cells but kept the scrollback watermark, so the
    // next tool result sliced `cells[watermark..]` past the end and the TUI
    // crashed ("watermark past end").
    for cmd in ["/new", "/resume abc123"] {
        let mut app = make_app();
        for i in 0..5 {
            app.push_system_message(format!("line {i}"));
        }
        app.flush_cell_range_to_scrollback(0, app.cells.len(), 80);
        assert_eq!(app.cells_emitted, 5);

        drop(app.try_handle_command(cmd));
        app.enter_streaming();
        app.process_agent_event(AgentEvent::ToolExecuting {
            tool_call_id: "t1".into(),
            name: "memory_search".into(),
            args: "{}".into(),
        });
        app.process_agent_event(AgentEvent::ToolResult {
            tool_call_id: "t1".into(),
            name: "memory_search".into(),
            result: "none".into(),
            images: Vec::new(),
        });
        assert!(app.cells_emitted <= app.cells.len(), "{cmd}");
    }
}

/// The pause after a 429 is not a network fault. Saying "waiting for
/// network" sends the user to check a connection that is fine; the status
/// must name the rate limit, and the next streamed text must replace it.
#[test]
fn rate_limit_reconnect_reads_as_server_busy_until_text_resumes() {
    use cortex::llm::ReconnectReason;
    let mut app = make_app();
    app.process_external_event(AgentEvent::Preparing);
    app.process_external_event(AgentEvent::LlmReconnecting {
        attempt: 0,
        delay_secs: 30,
        reason: ReconnectReason::RateLimited,
    });
    assert_eq!(app.stream_status.header, "Server is busy");
    let details = app.stream_status.details.clone().unwrap_or_default();
    assert!(details.contains("30s"), "{details}");
    assert!(!details.contains("network"), "{details}");

    app.process_external_event(AgentEvent::LlmReconnecting {
        attempt: 0,
        delay_secs: 5,
        reason: ReconnectReason::ConnectionLost,
    });
    assert_eq!(app.stream_status.header, "Reconnecting");
    assert!(
        app.stream_status
            .details
            .as_deref()
            .is_some_and(|d| d.contains("network")),
        "{:?}",
        app.stream_status.details
    );

    app.process_external_event(AgentEvent::TextDelta("back".into()));
    assert_eq!(app.stream_status.header, "Responding");
    assert_eq!(app.stream_status.details, None);

    // The announced attempt starting is sign enough that the pause is over:
    // a one-second back-off before a long think must not read as "busy".
    app.process_external_event(AgentEvent::LlmReconnecting {
        attempt: 1,
        delay_secs: 1,
        reason: ReconnectReason::RateLimited,
    });
    assert_eq!(app.stream_status.header, "Server is busy");
    app.process_external_event(AgentEvent::LlmAttemptStarted { attempt: 2 });
    assert_eq!(app.stream_status.header, "Working");
    assert_eq!(app.stream_status.details, None);
}

#[test]
fn a_daemon_started_turn_opens_and_closes_like_an_own_one() {
    // A `/heartbeat` fire used to run unseen: the reply only reached the
    // TUI's history on the next launch.
    let mut app = make_app();
    app.process_external_event(AgentEvent::TextDelta("mango-fired".into()));
    assert!(matches!(app.state, AppState::Streaming { .. }));
    assert!(app.cells.iter().any(
        |c| matches!(c, HistoryCell::System { text } if text.contains("started a turn on its own"))
    ));
    app.process_external_event(AgentEvent::TurnComplete);
    assert!(matches!(app.state, AppState::Idle));
    let notices = app
        .cells
        .iter()
        .filter(|c| matches!(c, HistoryCell::System { text } if text.contains("on its own")))
        .count();
    assert_eq!(notices, 1, "one notice per turn, not per event");
}

#[test]
fn an_out_of_band_event_while_idle_opens_no_turn() {
    // Posture and budget notices are broadcast between turns, and a finished
    // turn can trail a TurnComplete after its Error. Neither may leave the
    // view streaming with nothing coming to end it.
    let mut app = make_app();
    app.process_external_event(AgentEvent::SystemNotice {
        category: "posture".into(),
        text: "posture-kiwi".into(),
    });
    app.process_external_event(AgentEvent::TurnComplete);
    assert!(matches!(app.state, AppState::Idle));
    assert!(app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text == "posture-kiwi")));
    assert!(!app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("on its own"))));
}

#[test]
fn channel_close_after_a_finished_plan_turn_keeps_plan_and_its_review() {
    // The event channel closes after every turn. A finished Plan turn must
    // stay in Plan with its review open; only a turn cut off mid-flight
    // rolls the transient Plan flow back.
    let mut app = make_app();
    drop(app.try_handle_command("/plan"));
    app.mode_sync_pending = false;
    app.process_agent_event(AgentEvent::TurnComplete);
    app.handle_agent_channel_closed();
    assert!(matches!(app.state, AppState::PlanReview));
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan
    );
    assert!(!app.mode_sync_pending, "nothing changed, nothing to send");

    let mut app = make_app();
    drop(app.try_handle_command("/plan"));
    app.state = AppState::Streaming {
        start: std::time::Instant::now(),
    };
    app.handle_agent_channel_closed();
    assert!(matches!(app.state, AppState::Idle));
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Execute
    );
    assert!(app.mode_sync_pending, "the rollback must reach the daemon");
}

#[test]
fn turn_complete_in_plan_mode_opens_review_overlay() {
    let mut app = make_app();
    app.config.conversation.collaboration_mode = CollaborationMode::Plan;
    app.process_agent_event(AgentEvent::TurnComplete);
    assert!(
        matches!(app.state, AppState::PlanReview),
        "TurnComplete while in Plan mode should enter PlanReview"
    );
    assert_eq!(
        app.config.conversation.collaboration_mode,
        CollaborationMode::Plan,
        "mode should stay Plan until the user picks Proceed on the overlay"
    );
}

#[test]
fn turn_complete_in_default_mode_returns_to_idle() {
    let mut app = make_app();
    app.process_agent_event(AgentEvent::TurnComplete);
    assert!(matches!(app.state, AppState::Idle));
}

#[test]
fn turn_complete_notification_gating_table() {
    // (enabled, streaming, elapsed_secs, expect_notification)
    let cases: &[(bool, bool, u64, bool)] = &[
        (true, true, 30, true),
        (true, true, 1, false),
        (false, true, 30, false),
        // Already idle: no turn was in flight, nothing to announce.
        (true, false, 30, false),
    ];
    for (enabled, streaming, secs, expected) in cases {
        let mut app = make_app();
        app.config.ui.notify_on_complete = *enabled;
        if *streaming {
            app.state = AppState::Streaming {
                start: Instant::now() - std::time::Duration::from_secs(*secs),
            };
        }
        app.process_agent_event(AgentEvent::TurnComplete);
        let got = app.take_pending_notification();
        assert_eq!(
            got.is_some(),
            *expected,
            "enabled={enabled} streaming={streaming} secs={secs} got={got:?}"
        );
        if let Some(seq) = got {
            assert!(seq.ends_with('\x07'), "sequence must end in BEL: {seq:?}");
            assert!(!seq.contains("\x1b["), "no CSI in a notification: {seq:?}");
        }
        assert!(
            app.take_pending_notification().is_none(),
            "take must drain the queue"
        );
        assert!(matches!(app.state, AppState::Idle));
    }
}

#[test]
fn turn_complete_moves_final_assistant_tail_into_pending_scrollback() {
    let mut app = make_app();
    app.last_viewport_width = 80;
    app.cells
        .push(HistoryCell::assistant("done".to_string(), true));

    app.process_agent_event(AgentEvent::TurnComplete);

    assert_eq!(app.cells_emitted, app.cells.len());
    let pending_text = app
        .pending_scrollback
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        pending_text.contains("done"),
        "finalized assistant tail must move into pending scrollback, got: {pending_text:?}"
    );
}

// --- Update command ---

fn assert_self_update(input: &str, want_pre: bool, want_check: bool) {
    let mut app = make_app();
    let result = app.handle_submit(input).unwrap();
    match result {
        AppAction::SelfUpdate { prerelease, check } => {
            assert_eq!(prerelease, want_pre, "input {input:?}: prerelease");
            assert_eq!(check, want_check, "input {input:?}: check");
        }
        _ => panic!("input {input:?}: expected SelfUpdate"),
    }
}

#[test]
fn update_command_full_flag_matrix() {
    let cases: &[(&str, bool, bool)] = &[
        ("/update", false, false),
        ("/update --prerelease", true, false),
        ("/update --pre", true, false),
        ("/update -p", true, false),
        ("/update --check", false, true),
        ("/update -c", false, true),
        ("/update -pc", true, true),
        ("/update --prerelease --check", true, true),
        ("/update --check --pre", true, true),
    ];
    for (input, pre, check) in cases {
        assert_self_update(input, *pre, *check);
    }
}

/// The `--dev` alias was removed with the rest of the back-compat surface. It
/// must now be refused like any other unknown flag — a silently-ignored flag
/// would install a stable build for a user who asked for a pre-release.
#[test]
fn update_command_no_longer_accepts_dev() {
    let mut app = make_app();
    let result = app.handle_submit("/update --dev").unwrap();
    assert!(
        matches!(result, AppAction::Continue),
        "a removed flag must not trigger SelfUpdate"
    );
}

#[test]
fn update_command_unknown_flag_does_not_invoke_update() {
    let mut app = make_app();
    let result = app.handle_submit("/update --bogus").unwrap();
    assert!(
        matches!(result, AppAction::Continue),
        "unknown flag must not trigger SelfUpdate"
    );
    assert!(
        app.cells.iter().any(|c| matches!(
            c,
            HistoryCell::System { text } if text.starts_with("/update:")
        )),
        "expected a /update error message in transcript"
    );
}

#[test]
fn update_command_does_not_swallow_similar_prefix() {
    // `/updateXYZ` (no space) must NOT be treated as `/update`. Otherwise the
    // prefix handler would silently eat unrelated user input.
    let mut app = make_app();
    let result = app.handle_submit("/updateNOPE").unwrap();
    assert!(
        !matches!(result, AppAction::SelfUpdate { .. }),
        "/updateNOPE must not match /update"
    );
}

// --- Status popup integration ---

#[test]
fn status_popup_opens_on_slash_status() {
    let mut app = make_app();
    assert!(!app.status_popup.is_visible());
    let _result = app.handle_submit("/status").unwrap();
    assert!(app.status_popup.is_visible());
}

#[test]
fn status_popup_esc_closes() {
    let mut app = make_app();
    let _ = app.handle_submit("/status").unwrap();
    assert!(app.status_popup.is_visible());
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert!(!app.status_popup.is_visible());
}

#[test]
fn status_popup_consumes_keys() {
    let mut app = make_app();
    let _ = app.handle_submit("/status").unwrap();
    assert!(app.status_popup.is_visible());
    // A random key should be consumed by the popup, not the composer.
    let initial_text = app.composer.text().to_string();
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    assert_eq!(app.composer.text(), initial_text);
    assert!(app.status_popup.is_visible());
}

// --- /mcp + /plugin alias dispatch ---

/// Table-driven coverage that `/mcp` opens the dedicated MCP
/// popup, and that `/plugin` is a live alias of `/plugins`
/// (operators routinely type the singular form). One row per
/// alias keeps any future per-variant divergence obvious in the
/// failure message.
#[test]
fn mcp_and_plugin_alias_open_their_popups() {
    struct Case {
        input: &'static str,
        opens_mcp: bool,
        opens_plugins: bool,
    }
    let cases = [
        Case {
            input: "/mcp",
            opens_mcp: true,
            opens_plugins: false,
        },
        Case {
            input: "/plugins",
            opens_mcp: false,
            opens_plugins: true,
        },
        Case {
            input: "/plugin",
            opens_mcp: false,
            opens_plugins: true,
        },
        Case {
            input: "/skills",
            opens_mcp: false,
            opens_plugins: true,
        },
    ];

    for case in &cases {
        let mut app = make_app();
        assert!(
            !app.mcp_popup.is_visible(),
            "{}: mcp_popup should start hidden",
            case.input
        );
        assert!(
            !app.plugins_popup.is_visible(),
            "{}: plugins_popup should start hidden",
            case.input
        );

        let _ = app
            .handle_submit(case.input)
            .unwrap_or_else(|e| panic!("{} submit failed: {e}", case.input));

        assert_eq!(
            app.mcp_popup.is_visible(),
            case.opens_mcp,
            "{}: mcp_popup visibility mismatch",
            case.input
        );
        assert_eq!(
            app.plugins_popup.is_visible(),
            case.opens_plugins,
            "{}: plugins_popup visibility mismatch",
            case.input
        );
    }
}

/// Esc must close the `/mcp` popup the same way it closes every
/// other routed popup, so muscle memory stays consistent. The
/// popup also has to absorb the key — otherwise it would leak to
/// the composer and the operator would see an `Esc`-shaped artifact
/// in their input line.
#[test]
fn mcp_popup_esc_dismisses_and_consumes_key() {
    let mut app = make_app();
    let _ = app.handle_submit("/mcp").unwrap();
    assert!(app.mcp_popup.is_visible());

    let initial_text = app.composer.text().to_string();
    app.handle_key(key(KeyCode::Esc)).unwrap();

    assert!(!app.mcp_popup.is_visible(), "Esc must close /mcp popup");
    assert_eq!(
        app.composer.text(),
        initial_text,
        "Esc routed to /mcp popup must not leak into composer"
    );
}

// --- /uninstall ---

#[test]
fn uninstall_shows_warning_and_enters_confirming_state() {
    let mut app = make_app();
    let action = app.handle_submit("/uninstall").unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(matches!(app.state, AppState::ConfirmingUninstall));
    // It names the folder that will really be deleted, which BORG_HOME moves.
    let dir = cortex::config::Config::data_dir()
        .unwrap()
        .display()
        .to_string();
    assert!(app.cells.iter().any(|c| matches!(
        c,
        HistoryCell::System { text } if text.contains("WARNING") && text.contains(&dir)
    )));
}

#[test]
fn uninstall_confirm_y_returns_uninstall_action() {
    let mut app = make_app();
    app.state = AppState::ConfirmingUninstall;
    let action = app
        .handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Char('y'),
        ))
        .unwrap();
    assert!(matches!(action, AppAction::Uninstall));
}

#[test]
fn uninstall_confirm_n_returns_to_idle() {
    let mut app = make_app();
    app.state = AppState::ConfirmingUninstall;
    let action = app
        .handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Char('n'),
        ))
        .unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(matches!(app.state, AppState::Idle));
    assert!(app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("cancelled"))));
}

#[test]
fn uninstall_enter_defaults_to_cancel() {
    let mut app = make_app();
    app.state = AppState::ConfirmingUninstall;
    let action = app
        .handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Enter,
        ))
        .unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(matches!(app.state, AppState::Idle));
}

#[test]
fn uninstall_release_event_is_ignored() {
    // REPORT_EVENT_TYPES delivers both Press and Release. The Enter that
    // submits `/uninstall` must not re-fire as "cancel" via its Release
    // event inside ConfirmingUninstall. Regression guard for the
    // auto-cancel bug.
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
    let mut app = make_app();
    app.state = AppState::ConfirmingUninstall;
    let release = KeyEvent::new_with_kind_and_state(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Release,
        KeyEventState::NONE,
    );
    let action = app.handle_key(release).unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert!(matches!(app.state, AppState::ConfirmingUninstall));
    assert!(!app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("cancelled"))));
}

/// `/uninstall` is destructive — it must not surface from the autocomplete
/// popup either by listing all commands or by typing the prefix, so users
/// can't tab-complete into it by accident.
#[test]
fn uninstall_hidden_from_autocomplete_in_both_full_list_and_prefix_filter() {
    let popup_all = crate::tui::command_popup::CommandPopup::new();
    assert!(
        !popup_all.filtered().iter().any(|c| c.name == "/uninstall"),
        "/uninstall must not appear in the unfiltered command list"
    );

    let mut popup_prefix = crate::tui::command_popup::CommandPopup::new();
    popup_prefix.update_filter("/unins");
    assert!(
        popup_prefix.filtered().is_empty(),
        "typing '/unins' must not surface /uninstall as a fuzzy/prefix match"
    );
}

// --- /poke command ---

#[test]
fn poke_with_channel_sends_and_continues() {
    let config = Config::default();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, Some(tx), client, None);
    let result = app.try_handle_command("/poke");
    assert!(result.is_some());
    let action = result.unwrap().unwrap();
    assert!(matches!(action, AppAction::Continue));
    let sys = last_system_text(&app).unwrap();
    assert!(sys.contains("heartbeat triggered"));
}

#[test]
fn poke_without_channel_returns_poke_action() {
    let mut app = make_app(); // poke_tx is None
    let result = app.try_handle_command("/poke");
    assert!(result.is_some());
    let action = result.unwrap().unwrap();
    assert!(matches!(action, AppAction::Poke));
    // No pre-send chatter — the confirmation is emitted by the
    // AppAction::Poke handler in tui::mod.rs after the request fires,
    // not by the command dispatcher.
}

#[test]
fn poke_full_channel_shows_pending_message() {
    let config = Config::default();
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    // Fill the channel
    tx.try_send(()).unwrap();
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, Some(tx), client, None);
    let result = app.try_handle_command("/poke");
    assert!(result.is_some());
    let action = result.unwrap().unwrap();
    assert!(matches!(action, AppAction::Continue));
    let sys = last_system_text(&app).unwrap();
    assert!(sys.contains("already pending"));
}

// --- /clear and Ctrl+L clear pre-flush state so terminal scrollback
// ---  purge isn't re-polluted by stale `pending_scrollback` lines on the
// ---  next draw. Regression guard: a prior implementation cleared `cells`
// ---  + `queued_messages` only, leaving `pending_scrollback` and
// ---  `banner_emitted` set, so the freshly-purged scrollback was
// ---  immediately repainted with the branded header + stale tail.
#[test]
fn slash_clear_drains_pending_scrollback_and_banner_state() {
    let mut app = make_app();
    app.pending_scrollback
        .push(ratatui::text::Line::from("stale-history"));
    app.banner_emitted = true;
    app.cells_emitted = 5;
    app.queued_messages.push_back(qm("queued"));
    // Also seed a cell so we can verify cells get cleared too.
    app.push_system_message("about to be cleared".to_string());

    let action = app
        .try_handle_command("/clear")
        .expect("/clear is handled")
        .expect("no error");
    assert!(matches!(action, AppAction::ClearHistory));

    assert!(app.cells.is_empty(), "cells not drained by /clear");
    assert_eq!(app.cells_emitted, 0, "cells_emitted not reset by /clear");
    assert!(
        app.pending_scrollback.is_empty(),
        "pending_scrollback must be drained — otherwise the next \
         draw repaints stale history into the freshly-purged terminal scrollback"
    );
    assert!(
        !app.banner_emitted,
        "banner_emitted must reset so the next session re-emits the header \
         into the now-empty scrollback"
    );
    assert!(
        app.queued_messages.is_empty(),
        "queued_messages not drained by /clear"
    );
}

#[test]
fn ctrl_l_emits_clear_transcript_action() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = make_app();
    app.pending_scrollback
        .push(ratatui::text::Line::from("stale"));
    let key = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
    let action = app.handle_key(key).expect("ctrl+l handled");
    // The event-loop handler for `ClearTranscript` calls
    // `tui.clear_terminal_scrollback()` — without this variant Ctrl+L
    // would silently leave the terminal's native scrollback intact,
    // which is the same bug `/clear` had.
    assert!(matches!(action, AppAction::ClearTranscript));
    assert!(app.pending_scrollback.is_empty());
}

/// A pasted path becomes an image attachment only when it names a regular
/// image file within the size cap. A FIFO named like an image would block the
/// input loop on its first read, so it — like an oversized file — must paste
/// as plain text, and return at once.
#[cfg(unix)]
#[test]
fn pasted_image_path_attaches_only_regular_files_within_the_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let photo = tmp.path().join("photo.PNG");
    std::fs::write(&photo, b"png bytes").unwrap();
    let fifo = tmp.path().join("pipe.png");
    let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo");
    let huge = tmp.path().join("huge.jpg");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(cortex::constants::MAX_IMAGE_FILE_SIZE as u64 + 1)
        .unwrap();
    let notes = tmp.path().join("notes.txt");
    std::fs::write(&notes, b"text").unwrap();

    let pasted = format!("  {}\n", photo.display());
    assert_eq!(
        read_pasted_image_path(&pasted),
        Some((b"png bytes".to_vec(), "image/png"))
    );
    for path in [&fifo, &huge, &notes, &tmp.path().join("missing.png")] {
        assert_eq!(
            read_pasted_image_path(&path.display().to_string()),
            None,
            "{} must paste as text",
            path.display()
        );
    }
}

/// Ctrl+V pastes what the clipboard holds. An image wins; text naming an
/// image file attaches the file; other text must paste as text, because a
/// terminal that passes Ctrl+V through raw sends no paste event of its own.
#[test]
fn clipboard_read_attaches_images_and_pastes_other_text() {
    let tmp = tempfile::tempdir().unwrap();
    let photo = tmp.path().join("shot.png");
    std::fs::write(&photo, b"file png").unwrap();
    let photo_text = photo.display().to_string();

    type Case<'a> = (Option<Vec<u8>>, Option<&'a str>, Option<ClipboardPaste>);
    let cases: Vec<Case> = vec![
        (
            Some(b"raw png".to_vec()),
            Some("ignored text"),
            Some(ClipboardPaste::Image(
                b"raw png".to_vec(),
                "image/png".into(),
            )),
        ),
        (
            None,
            Some(&photo_text),
            Some(ClipboardPaste::Image(
                b"file png".to_vec(),
                "image/png".into(),
            )),
        ),
        (
            None,
            Some("fn main() {}\n"),
            Some(ClipboardPaste::Text("fn main() {}\n".into())),
        ),
        (None, Some(""), None),
        (None, None, None),
    ];
    for (png, text, expected) in cases {
        let label = format!("png={:?} text={text:?}", png.is_some());
        assert_eq!(
            classify_clipboard(png, text.map(str::to_string)),
            expected,
            "{label}"
        );
    }
}

/// Clipboard text lands in the composer exactly as a terminal paste does.
#[test]
fn clipboard_text_pastes_into_the_composer() {
    let mut app = make_app();
    app.apply_clipboard_paste(ClipboardPaste::Text("hello from the clipboard".into()));
    assert_eq!(app.composer.text(), "hello from the clipboard");
    assert!(app
        .composer
        .take_image_attachments_in("[Image #1]")
        .is_empty());
}

/// A terminal sends an empty paste when the clipboard holds an image. The
/// idle composer attaches it; clipboard text is not pasted, and the clipboard
/// is not read where an image cannot go.
#[test]
fn an_empty_paste_attaches_the_clipboard_image() {
    let image = || Some(ClipboardPaste::Image(b"png".to_vec(), "image/png".into()));

    let mut app = make_app();
    app.handle_empty_paste(image);
    assert_eq!(
        app.composer.take_image_attachments_in("[Image #1]").len(),
        1
    );

    app.handle_empty_paste(|| Some(ClipboardPaste::Text("not asked for".into())));
    app.handle_empty_paste(|| None);
    assert_eq!(app.composer.text(), "[Image #1]");
    assert!(app
        .composer
        .take_image_attachments_in("[Image #1]")
        .is_empty());

    let not_read = || panic!("clipboard read while the composer does not have the keys");
    app.state = AppState::PlanReview;
    app.handle_empty_paste(not_read);

    let mut app = make_app();
    app.handle_paste("/mod".into());
    assert!(app.command_popup.is_visible());
    app.handle_empty_paste(not_read);

    let mut app = make_app();
    app.backtrack = BacktrackPhase::Selecting {
        user_message_indices: vec![0],
        cursor: 0,
    };
    app.handle_empty_paste(not_read);
}

/// Recalling an earlier prompt replaces the text and the image marker in it.
/// The image must not go out with the recalled prompt.
#[test]
fn an_image_whose_marker_is_gone_is_not_sent() {
    let mut app = make_app();
    let image = || Some(ClipboardPaste::Image(b"png".to_vec(), "image/png".into()));
    let sent = |app: &mut App, text: &str| match app.handle_submit(text).unwrap() {
        AppAction::SendMessage { images, .. } => images.len(),
        _ => panic!("expected a message to be sent"),
    };

    app.handle_empty_paste(image);
    app.composer.set_text("an earlier prompt");
    assert_eq!(sent(&mut app, "an earlier prompt"), 0);

    let mut app = make_app();
    app.handle_empty_paste(image);
    assert_eq!(sent(&mut app, "what is [Image #1]"), 1);
}

/// Ctrl+L clears the screen, not the conversation: earlier exchanges stay in
/// the transcript Ctrl+T pages through, and output still streaming into the
/// live viewport keeps its place.
#[test]
fn ctrl_l_keeps_earlier_exchanges_for_the_transcript_pager() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = make_app();
    app.cells.push(HistoryCell::User {
        text: "before the clear".to_string(),
    });
    app.flush_cell_range_to_scrollback(0, 1, 80);
    app.push_system_message("still live".to_string());

    let key = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
    app.handle_key(key).expect("ctrl+l handled");

    assert!(
        matches!(&app.cells[0], HistoryCell::User { text } if text == "before the clear"),
        "the earlier exchange must survive for Ctrl+T"
    );
    assert_eq!(app.cells.len(), 2, "the live cell keeps its place");
    assert_eq!(app.cells_emitted, 1, "only the live cell is left to draw");
    assert!(
        !app.banner_emitted,
        "the cleared display starts with a header"
    );
}

// --- Popup vs Streaming: paste/key must never leak to composer ---

#[test]
fn any_popup_visible_reflects_plugins_popup() {
    let mut app = make_app();
    assert!(!app.any_popup_visible());
    let data_dir = std::env::temp_dir().join("borg-test-any-popup");
    app.plugins_popup.show(&app.config, &data_dir);
    assert!(app.any_popup_visible());
}

/// Mirror of the per-popup `wants_text_input` tests at the App level:
/// no popup open, no popup wants text input.
#[test]
fn any_popup_wants_text_input_false_when_idle() {
    let app = make_app();
    assert!(!app.any_popup_wants_text_input());
}

/// Critical gating test: when a popup is in a text-input mode (cron `*/5`,
/// API key, path setting, etc.) the global `/` interceptor MUST NOT fire.
/// Otherwise `/` mid-input dismisses the popup and silently dumps a single
/// `/` into the composer — the original bug this fix could have introduced.
#[test]
fn slash_does_not_dismiss_popup_in_text_input_mode() {
    let mut app = make_app();
    let client = app.client.clone();
    app.settings_popup.show(&app.config, &client);
    app.settings_popup
        .force_editing_for_test("cron */5".to_string());
    assert!(app.any_popup_wants_text_input());

    app.handle_key(key(KeyCode::Char('/'))).unwrap();

    assert!(
        app.settings_popup.is_visible(),
        "popup must stay open while editing — `/` is a valid value char"
    );
    assert!(
        app.composer.text().is_empty(),
        "composer must NOT receive `/` — it belongs in the value buffer"
    );
}

/// Regression: typing `/` while another popup is open must dismiss that
/// popup and reach the composer, so slash commands like `/stats` still
/// work without first hitting Esc. Previously the popup's modal capture
/// silently ate every keystroke.
#[test]
fn slash_dismisses_open_popup_and_falls_through_to_composer() {
    let mut app = make_app();
    let client = app.client.clone();
    app.settings_popup.show(&app.config, &client);
    assert!(app.settings_popup.is_visible());

    app.handle_key(key(KeyCode::Char('/'))).unwrap();

    assert!(
        !app.settings_popup.is_visible(),
        "settings popup should be dismissed by global slash"
    );
    assert_eq!(
        app.composer.text(),
        "/",
        "slash should reach composer, not be swallowed by the popup"
    );

    // Confirm the slash command itself still routes to the Status popup
    // (independent of typing mechanics — `try_handle_command` is the same
    // dispatch path the composer reaches after Enter).
    app.try_handle_command("/stats")
        .expect("/stats handled")
        .unwrap();
    assert!(
        app.status_popup.is_visible(),
        "/stats should open the status popup"
    );
}

/// Spec: what is pasted while a turn runs is kept, where typed keys go: in
/// the message being written. It used to be dropped without a trace.
#[test]
fn a_paste_during_a_turn_goes_into_the_message_being_written() {
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: std::time::Instant::now(),
    };
    app.handle_key(key(KeyCode::Char('s'))).unwrap();
    app.handle_paste("ee https://example.com/a?b=1\nand this".to_string());
    assert_eq!(
        app.composer.text(),
        "see https://example.com/a?b=1\nand this"
    );
    assert!(
        app.pending_steers.is_empty(),
        "a paste is not a steer the daemon was sent"
    );
    assert!(matches!(app.state, AppState::Streaming { .. }));
}

/// Spec: a paste never answers an approval, whatever it holds. It starts a
/// message, as a letter that is not an answer does; an answer key pressed
/// just before it was the first letter of that message.
#[test]
fn a_paste_at_an_approval_question_is_a_message_and_never_an_answer() {
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, Some("cargo test commands"));
    read_the_question(&mut app);

    app.handle_paste("y".to_string());
    app.tick_approval();
    assert!(answer.try_recv().is_err(), "a pasted y allowed the action");
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
    assert_eq!(app.composer.text(), "y");
    app.composer.set_text("");

    // `a` pressed, then the rest of the sentence pasted before it settled.
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    app.handle_paste("ctually, wait".to_string());
    let_the_answer_stand(&mut app);
    assert!(answer.try_recv().is_err(), "the pending a was applied");
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
    assert_eq!(app.composer.text(), "actually, wait");
}

#[test]
fn paste_goes_to_popup_not_composer_during_streaming() {
    let mut app = make_app();
    // Open plugins popup
    let data_dir = std::env::temp_dir().join("borg-test-paste-stream");
    app.plugins_popup.show(&app.config, &data_dir);
    // Force Streaming state (simulates drain_queued_if_idle starting a turn)
    app.state = AppState::Streaming {
        start: std::time::Instant::now(),
    };
    // Paste should be swallowed by the popup, not queued as a steer
    let action = app.handle_paste("secret-token".to_string());
    assert!(matches!(action, AppAction::Continue));
    // Composer must remain empty
    assert!(app.composer.text().is_empty());
    // pending_steers must remain empty (paste was NOT queued)
    assert!(app.pending_steers.is_empty());
}

#[test]
fn key_chars_go_to_popup_not_composer_during_streaming() {
    let mut app = make_app();
    let data_dir = std::env::temp_dir().join("borg-test-key-stream");
    app.plugins_popup.show(&app.config, &data_dir);

    // Select Telegram and enter credential input phase
    let tg_idx = app
        .plugins_popup
        .items_for_test()
        .iter()
        .position(|i| i.0 == "messaging/telegram")
        .unwrap();
    app.plugins_popup.set_cursor_for_test(tg_idx);
    // Force uninstalled so toggle + Enter enters CredentialInput
    app.plugins_popup.force_uninstalled_for_test(tg_idx);
    app.handle_key(key(KeyCode::Char(' '))).unwrap(); // toggle
    app.handle_key(key(KeyCode::Enter)).unwrap(); // enter cred input

    // Now force Streaming
    app.state = AppState::Streaming {
        start: std::time::Instant::now(),
    };

    // Type chars — they should go to the popup, not the composer
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    app.handle_key(key(KeyCode::Char('b'))).unwrap();
    app.handle_key(key(KeyCode::Char('c'))).unwrap();

    assert!(app.composer.text().is_empty());
}

#[test]
fn model_exact_opens_popup() {
    let mut app = make_app();
    assert!(!app.model_popup.is_visible());
    let _ = app.handle_submit("/model").unwrap();
    assert!(app.model_popup.is_visible(), "/model should open the popup");
    let has_unknown = app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("Unknown command")));
    assert!(!has_unknown, "/model should not be treated as unknown");
}

#[test]
fn model_prefix_sets_provider_and_model() {
    let mut app = make_app();
    let _ = app
        .handle_submit("/model openrouter/anthropic/claude-sonnet-4")
        .unwrap();
    assert_eq!(app.config.llm.provider.as_deref(), Some("openrouter"));
    assert_eq!(app.config.llm.model, "anthropic/claude-sonnet-4");
    let has_unknown = app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("Unknown command")));
    assert!(!has_unknown);
}

#[test]
fn model_prefix_rejects_malformed() {
    let mut app = make_app();
    let original_provider = app.config.llm.provider.clone();
    let original_model = app.config.llm.model.clone();
    let _ = app.handle_submit("/model no-slash-here").unwrap();
    assert_eq!(app.config.llm.provider, original_provider);
    assert_eq!(app.config.llm.model, original_model);
    let has_usage = app
        .cells
        .iter()
        .any(|c| matches!(c, HistoryCell::System { text } if text.contains("Usage: /model")));
    assert!(has_usage, "malformed /model should show usage hint");
}

#[test]
fn model_prefix_refuses_an_unknown_provider() {
    // Stored, it would only fail at the next turn with "Failed to initialize
    // LLM client"; the switch is refused and the provider stays as it was.
    let mut app = make_app();
    let original_provider = app.config.llm.provider.clone();
    let original_model = app.config.llm.model.clone();
    let action = app.handle_submit("/model nosuch/provider-x").unwrap();
    assert!(matches!(action, AppAction::Continue));
    assert_eq!(app.config.llm.provider, original_provider);
    assert_eq!(app.config.llm.model, original_model);
    let told = app.cells.iter().any(|c| {
        matches!(c, HistoryCell::System { text } if text.contains("No provider is called 'nosuch'"))
    });
    assert!(told, "the refusal names the provider");
}

// StreamStatus — the live header + details shown in the status row.

#[test]
fn stream_status_set_details_passes_short_string_through() {
    let mut s = StreamStatus::default();
    s.set_details(Some("hello world".to_string()));
    assert_eq!(s.details.as_deref(), Some("hello world"));
}

#[test]
fn stream_status_set_details_left_ellipsizes_when_over_max() {
    let mut s = StreamStatus::default();
    // 200 `a`s → tail 80 chars kept, leading `…` prefix added.
    let long: String = "a".repeat(200);
    s.set_details(Some(long));
    let out = s.details.expect("details");
    assert!(out.starts_with('…'), "expected leading ellipsis, got {out}");
    // 1 leading char (the ellipsis) + STREAM_STATUS_DETAILS_MAX_CHARS tail.
    assert_eq!(out.chars().count(), 1 + STREAM_STATUS_DETAILS_MAX_CHARS);
}

#[test]
fn stream_status_set_details_flattens_newlines() {
    let mut s = StreamStatus::default();
    s.set_details(Some("line one\nline two".to_string()));
    assert_eq!(s.details.as_deref(), Some("line one line two"));
}

#[test]
fn stream_status_set_details_none_on_empty_string() {
    let mut s = StreamStatus::default();
    s.set_details(Some(String::new()));
    assert!(s.details.is_none());
    s.set_details(Some("   \n  ".to_string()));
    assert!(s.details.is_none(), "whitespace-only should also clear");
}

#[test]
fn stream_status_reset_restores_working_header_and_clears_details() {
    let mut s = StreamStatus::default();
    s.set_header("Running run_shell");
    s.set_details(Some("cargo build".to_string()));
    s.reset();
    assert_eq!(s.header, "Working");
    assert!(s.details.is_none());
}

#[test]
fn enter_streaming_resets_stream_status() {
    let mut app = make_app();
    app.stream_status.set_header("Running run_shell");
    app.stream_status.set_details(Some("cargo build".into()));
    app.enter_streaming();
    assert!(matches!(app.state, AppState::Streaming { .. }));
    // New turn → fresh slate so stale "Running <previous-tool>" text
    // can't leak from a prior turn's last phase.
    assert_eq!(app.stream_status.header, "Working");
    assert!(app.stream_status.details.is_none());
}

#[test]
fn resume_streaming_preserves_stream_status() {
    // After a shell-approval prompt, we resume streaming — the tool is
    // still running on the agent side, so the "Running run_shell" header
    // must NOT be wiped on the UI.
    let mut app = make_app();
    app.stream_status.set_header("Running run_shell");
    app.stream_status.set_details(Some("cargo build".into()));
    app.resume_streaming();
    assert!(matches!(app.state, AppState::Streaming { .. }));
    assert_eq!(app.stream_status.header, "Running run_shell");
    assert_eq!(app.stream_status.details.as_deref(), Some("cargo build"));
}

// Event-driven header transitions ----------------------------------------

#[test]
fn preparing_event_sets_preparing_header() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::Preparing);
    assert_eq!(app.stream_status.header, "Preparing");
    assert!(app.stream_status.details.is_none());
}

#[test]
fn text_delta_flips_header_to_responding() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ThinkingDelta("reasoning about it".into()));
    assert_eq!(app.stream_status.header, "Thinking");
    app.process_agent_event(AgentEvent::TextDelta("Here's the plan".into()));
    assert_eq!(app.stream_status.header, "Responding");
    // Responding phase is driven by visible tokens, not reasoning tail,
    // so details is cleared to avoid mixing signals.
    assert!(app.stream_status.details.is_none());
}

#[test]
fn thinking_delta_populates_details() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ThinkingDelta(
        "weighing options for the migration".into(),
    ));
    assert_eq!(app.stream_status.header, "Thinking");
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("weighing options for the migration")
    );
}

/// The details row is the end of the whole thought, not the last chunk: a
/// chunk of one word must not replace the line, and a chunk of only
/// whitespace must not empty it (which changes the status height and moves
/// the transcript a row).
#[test]
fn thinking_details_show_the_tail_of_the_accumulated_thought() {
    let mut app = make_app();
    app.enter_streaming();
    for delta in ["weighing", " options", " for the", " migration"] {
        app.process_agent_event(AgentEvent::ThinkingDelta(delta.into()));
    }
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("weighing options for the migration")
    );
    let height = app.desired_status_height();

    app.process_agent_event(AgentEvent::ThinkingDelta("\n\n".into()));
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("weighing options for the migration"),
        "a whitespace chunk keeps the line"
    );
    assert_eq!(app.desired_status_height(), height);

    app.process_agent_event(AgentEvent::ThinkingDelta("Next".into()));
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("weighing options for the migration  Next")
    );
}

/// A long thought shows its last characters behind an ellipsis, cut on a
/// character boundary.
#[test]
fn thinking_details_keep_the_end_of_a_long_thought() {
    let mut app = make_app();
    app.enter_streaming();
    let long = "é".repeat(1000);
    app.process_agent_event(AgentEvent::ThinkingDelta(long));
    app.process_agent_event(AgentEvent::ThinkingDelta(" the end".into()));
    let details = app.stream_status.details.clone().expect("details");
    assert!(details.starts_with('…'), "{details}");
    assert!(details.ends_with("é the end"), "{details}");
    assert_eq!(details.chars().count(), 81, "ellipsis plus 80 characters");
}

#[test]
fn tool_executing_sets_running_header_with_arg_summary() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolExecuting {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        args: r#"{"command":"cargo test --all"}"#.into(),
    });
    assert_eq!(app.stream_status.header, "Running run_shell");
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("cargo test --all"),
        "details should prefer run_shell.command over a raw JSON blob"
    );
}

#[test]
fn tool_result_clears_details_so_turn_doesnt_look_stuck_on_old_tool() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolExecuting {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        args: r#"{"command":"ls"}"#.into(),
    });
    app.process_agent_event(AgentEvent::ToolResult {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        result: "file1\nfile2".into(),
        images: Vec::new(),
    });
    // After a tool result, header returns to a neutral "Working" state
    // until the next event decides what comes next (more reasoning /
    // another tool / final text).
    assert_eq!(app.stream_status.header, "Working");
    assert!(app.stream_status.details.is_none());
}

#[test]
fn tool_output_delta_surfaces_latest_nonempty_line_as_details() {
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolOutputDelta {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        delta: "compiling crate A\n\ncompiling crate B\n".into(),
        is_stderr: false,
    });
    // The trailing blank line must be skipped so the user sees the
    // freshest informative line.
    assert_eq!(
        app.stream_status.details.as_deref(),
        Some("compiling crate B")
    );
}

/// The live tail and the status line as drawn now, joined.
fn live_view(app: &App) -> (String, String) {
    let tail: String = app
        .cells
        .last()
        .expect("a streaming cell")
        .render(80, None)
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect::<Vec<_>>()
        .join("");
    (tail, app.stream_status.details.clone().unwrap_or_default())
}

fn stream(app: &mut App, deltas: &[&str]) {
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolExecuting {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        args: "{}".into(),
    });
    for delta in deltas {
        app.process_agent_event(AgentEvent::ToolOutputDelta {
            tool_call_id: "call-1".into(),
            name: "run_shell".into(),
            delta: (*delta).into(),
            is_stderr: false,
        });
    }
}

/// A secret a command prints must not reach the screen while the command
/// runs: not when it arrives split across two deltas, not its front half
/// while the rest is still on the way, and not a private key's body, which
/// no single line of gives away as a key.
#[test]
fn live_tool_output_never_shows_a_secret_or_part_of_one() {
    let mut app = make_app();
    stream(&mut app, &["export AWS_KEY=AKIAIOSF"]);
    let (tail, details) = live_view(&app);
    assert!(tail.contains("export"), "{tail}");
    assert!(
        !tail.contains("AKIAIOSF"),
        "half a key is on screen: {tail}"
    );
    assert!(!details.contains("AKIAIOSF"), "{details}");

    app.process_agent_event(AgentEvent::ToolOutputDelta {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        delta: "ODNN7EXAMPLE\n".into(),
        is_stderr: false,
    });
    let (tail, details) = live_view(&app);
    assert!(tail.contains("export AWS_KEY="), "{tail}");
    assert!(details.contains("[REDACTED"), "{details}");
    for shown in [&tail, &details] {
        assert!(!shown.contains("ODNN7EXAMPLE"), "{shown}");
    }

    // A key still streaming: header and body lines, no END yet.
    let body = "MIIEpAIBAAKCAQEA3Tz2mr7SZiAMfQyuvBjM9OizbxAaZvkPqLmBVuSnvS7gmBDz";
    let mut app = make_app();
    stream(
        &mut app,
        &[
            "-----BEGIN RSA PRIVATE KEY-----\n",
            &format!("{body}\n{body}\n"),
        ],
    );
    let (tail, details) = live_view(&app);
    for shown in [&tail, &details] {
        assert!(!shown.contains(body), "a key body is on screen: {shown}");
    }

    // A key longer than the retained tail: its header is evicted long before
    // the body ends, and the body must stay hidden all the same.
    let mut app = make_app();
    let long_body = format!("{body}\n").repeat(super::super::constants::TOOL_STREAM_MAX_LINES * 2);
    stream(
        &mut app,
        &["-----BEGIN OPENSSH PRIVATE KEY-----\n", &long_body],
    );
    let (tail, details) = live_view(&app);
    for shown in [&tail, &details] {
        assert!(
            !shown.contains(body),
            "a long key's body is on screen: {shown}"
        );
    }
}

#[test]
fn tool_streaming_retention_stays_bounded() {
    use super::super::constants::{TOOL_STREAM_MAX_LINES, TOOL_STREAM_MAX_LINE_BYTES};

    // A newline-free flood must not grow one String without bound: the
    // retained line clamps at TOOL_STREAM_MAX_LINE_BYTES.
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolExecuting {
        tool_call_id: "call-1".into(),
        name: "run_shell".into(),
        args: "{}".into(),
    });
    // 3-byte chars in 1023-byte deltas (341 × 3) drift the fill so the cap
    // cut eventually lands mid-char, forcing the boundary walk in
    // clamp_at_char_boundary rather than always cutting on a boundary.
    for _ in 0..64 {
        app.process_agent_event(AgentEvent::ToolOutputDelta {
            tool_call_id: "call-1".into(),
            name: "run_shell".into(),
            delta: "€".repeat(341),
            is_stderr: false,
        });
    }
    let Some(HistoryCell::ToolStreaming { lines, dropped }) = app.cells.last() else {
        panic!("expected a ToolStreaming cell at the tail");
    };
    assert_eq!(lines.len(), 1, "no newline seen, so exactly one line");
    assert!(
        lines[0].0.len() <= TOOL_STREAM_MAX_LINE_BYTES,
        "retained line grew to {} bytes past the {} cap",
        lines[0].0.len(),
        TOOL_STREAM_MAX_LINE_BYTES,
    );
    assert_eq!(*dropped, 0);

    // A long-running many-line stream keeps only the newest
    // TOOL_STREAM_MAX_LINES lines and counts what it evicted.
    let mut app = make_app();
    app.enter_streaming();
    app.process_agent_event(AgentEvent::ToolExecuting {
        tool_call_id: "call-2".into(),
        name: "run_shell".into(),
        args: "{}".into(),
    });
    let total_lines = TOOL_STREAM_MAX_LINES * 3;
    for i in 0..total_lines {
        app.process_agent_event(AgentEvent::ToolOutputDelta {
            tool_call_id: "call-2".into(),
            name: "run_shell".into(),
            delta: format!("line {i}\n"),
            is_stderr: false,
        });
    }
    let Some(HistoryCell::ToolStreaming { lines, dropped }) = app.cells.last() else {
        panic!("expected a ToolStreaming cell at the tail");
    };
    assert!(
        lines.len() <= TOOL_STREAM_MAX_LINES,
        "retained {} lines past the {} cap",
        lines.len(),
        TOOL_STREAM_MAX_LINES,
    );
    assert!(
        *dropped > 0,
        "evictions must be counted for the elision notice"
    );
    // The newest output survives; each "line {i}\n" delta also opens an
    // empty continuation line, so the last non-empty line is the final one.
    let last_content = lines
        .iter()
        .rev()
        .find(|(l, _)| !l.is_empty())
        .map(|(l, _)| l.as_str())
        .unwrap();
    assert_eq!(last_content, format!("line {}", total_lines - 1));
}

// summarize_tool_args ----------------------------------------------------

#[test]
fn summarize_tool_args_prefers_known_fields_per_tool() {
    use super::events::summarize_tool_args;
    assert_eq!(
        summarize_tool_args("read_file", r#"{"path":"src/main.rs","offset":0}"#),
        "src/main.rs",
        "path is preferred over offset for read_file"
    );
    assert_eq!(
        summarize_tool_args("web_fetch", r#"{"url":"https://example.com"}"#),
        "https://example.com"
    );
}

#[test]
fn summarize_tool_args_falls_back_to_first_string_for_unknown_tools() {
    use super::events::summarize_tool_args;
    assert_eq!(
        summarize_tool_args("custom_tool", r#"{"foo":"bar"}"#),
        "bar"
    );
}

#[test]
fn summarize_tool_args_returns_raw_on_parse_failure() {
    use super::events::summarize_tool_args;
    assert_eq!(summarize_tool_args("run_shell", "not json"), "not json");
}

#[test]
fn summarize_tool_args_empty_is_empty() {
    use super::events::summarize_tool_args;
    assert_eq!(summarize_tool_args("run_shell", ""), "");
}

// ── /think slash command ──

#[test]
fn think_bare_shows_current_and_effective_levels() {
    // `/think` must report both the global setting AND what the active
    // model actually gets — the resolution path is the whole point of
    // per-model overrides; reporting only the global value would hide
    // when the override flipped the effective level.
    let mut config = Config::default();
    config.llm.model = "claude-sonnet-4".to_string();
    config.llm.thinking = cortex::config::ThinkingLevel::Off;
    config
        .llm
        .thinking_overrides
        .insert("claude".to_string(), cortex::config::ThinkingLevel::High);
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, None, client, None);

    let result = app.try_handle_command("/think").expect("handled").unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("system message printed");
    assert!(sys.contains("global = off"), "missing global: {sys}");
    assert!(
        sys.contains("effective for claude-sonnet-4 = high"),
        "missing effective resolution: {sys}"
    );
    assert!(
        sys.contains("claude -> high"),
        "missing per-model override listing: {sys}"
    );
}

#[test]
fn think_set_persists_each_accepted_level() {
    // Every documented level must round-trip through apply_setting into
    // the in-process config. A regression in `json_quoted` parsing or
    // serde rename would silently drop variants here.
    for level in [
        "off", "minimal", "low", "medium", "high", "xhigh", "adaptive", "max",
    ] {
        let config = Config::default();
        let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
        let mut app = App::new(config, None, None, None, client, None);

        let result = app
            .try_handle_command(&format!("/think {level}"))
            .expect("handled")
            .unwrap();
        match result {
            AppAction::UpdateSetting { key, value } => {
                assert_eq!(key, "llm.thinking", "wrong key for {level}");
                assert_eq!(value, level, "wrong value for {level}");
            }
            _ => panic!("/think {level} did not return UpdateSetting"),
        }
        let parsed: cortex::config::ThinkingLevel =
            serde_json::from_value(serde_json::json!(level)).unwrap();
        assert_eq!(
            app.config.llm.thinking, parsed,
            "in-process config not updated for {level}"
        );
    }
}

#[test]
fn think_set_rejects_unknown_level_with_accepted_list() {
    // Silent success on a typo would mislead the operator — they'd
    // think they enabled adaptive thinking but actually nothing
    // changed. The error message MUST surface the accepted list so
    // the operator can fix the typo without re-reading docs.
    let config = Config::default();
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, None, client, None);

    let result = app
        .try_handle_command("/think ultra")
        .expect("handled")
        .unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("error message printed");
    assert!(sys.contains("ultra"), "error should echo bad input: {sys}");
    assert!(
        sys.contains("off|minimal|low|medium|high|xhigh|adaptive|max"),
        "error must list accepted values: {sys}"
    );
    assert_eq!(
        app.config.llm.thinking,
        cortex::config::ThinkingLevel::Off,
        "rejected input must NOT mutate config"
    );
}

#[test]
fn think_empty_arg_shows_usage_not_error() {
    // `/think ` (trailing space, no level) is an obvious near-miss —
    // surface the usage line instead of pretending the user typed
    // a bad level.
    let config = Config::default();
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, None, client, None);

    let result = app.try_handle_command("/think ").expect("handled").unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("usage line printed");
    assert!(sys.starts_with("Usage: /think"), "got: {sys}");
}

// ── /voice ─────────────────────────────────────────────────────────

#[test]
fn voice_unknown_subcommand_prints_usage_and_does_not_mutate_state() {
    let mut app = make_app();
    let result = app
        .try_handle_command("/voice xyzzy")
        .expect("handled")
        .unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("usage printed");
    assert!(
        sys.starts_with("Usage: /voice"),
        "must surface usage line for unknown subcommand, got: {sys}"
    );
    assert!(app.voice_loop.is_none());
}

#[test]
fn voice_off_when_inactive_says_so() {
    // Off when nothing is running is a benign no-op; the user
    // must still see a confirmation so they aren't left wondering
    // whether the command did anything.
    let mut app = make_app();
    let result = app
        .try_handle_command("/voice off")
        .expect("handled")
        .unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("system msg printed");
    assert!(
        sys.contains("not running"),
        "must explain that voice was already off, got: {sys}"
    );
}

#[test]
fn voice_start_when_disabled_in_config_hints_setting() {
    // /voice on with voice.enabled=false must not silently fail.
    // The user gets a one-line hint that explains exactly which
    // setting to flip.
    let mut app = make_app();
    assert!(!app.config.voice.enabled);
    let result = app
        .try_handle_command("/voice on")
        .expect("handled")
        .unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("hint printed");
    assert!(
        sys.contains("voice.enabled"),
        "hint must name the exact setting key, got: {sys}"
    );
    assert!(app.voice_loop.is_none());
}

#[test]
fn voice_tts_toggle_emits_update_setting_action() {
    // /voice tts must persist via the canonical UpdateSetting
    // pipeline so the change survives restart. A naive
    // implementation that only mutates the in-memory config would
    // lose the toggle on next startup.
    let mut app = make_app();
    let before = app.config.voice.auto_tts;
    let result = app
        .try_handle_command("/voice tts")
        .expect("handled")
        .unwrap();
    match result {
        AppAction::UpdateSetting { key, value } => {
            assert_eq!(key, "voice.auto_tts");
            assert_eq!(value, (!before).to_string());
        }
        _ => panic!("expected UpdateSetting AppAction"),
    }
    // And the in-memory config is updated for immediate /voice
    // status feedback.
    assert_eq!(app.config.voice.auto_tts, !before);
}

#[test]
fn voice_status_reports_full_state_in_one_message() {
    // /voice status is the single source of truth for "what's
    // configured". Every state row must be present so users can
    // diagnose without inspecting config files.
    let mut app = make_app();
    let result = app
        .try_handle_command("/voice status")
        .expect("handled")
        .unwrap();
    assert!(matches!(result, AppAction::Continue));
    let sys = last_system_text(&app).expect("status printed");
    for needle in [
        "Voice Mode",
        "Allowed:",
        "Mode:",
        "State:",
        "Auto-submit:",
        "Auto-TTS:",
        "STT provider:",
        "TTS provider:",
    ] {
        assert!(
            sys.contains(needle),
            "status must include {needle:?}; got:\n{sys}"
        );
    }
}

#[test]
fn voice_help_lists_command() {
    // /help is the discovery surface — /voice must show up.
    let mut app = make_app();
    let _ = app.try_handle_command("/help").expect("handled").unwrap();
    let sys = last_system_text(&app).expect("help printed");
    assert!(
        sys.contains("/voice"),
        "/help must list /voice so users can find it: {sys}"
    );
}

// extract_at_query — decides whether the composer is mid-`@file` mention.

/// Whitespace ends the mention token; punctuation must not, because paths
/// legitimately contain `.`, `-` and `/`.
#[test]
fn at_query_terminates_on_any_whitespace_not_punctuation() {
    // In progress: the query is everything after the `@`.
    for (text, expected) in [
        ("@", ""),
        ("@src", "src"),
        ("@src/main.rs", "src/main.rs"),
        ("@foo.bar", "foo.bar"),
        ("@my-file", "my-file"),
        ("look at @Cargo.toml", "Cargo.toml"),
    ] {
        assert_eq!(
            extract_at_query(text).as_deref(),
            Some(expected),
            "{text:?} should be an in-progress mention"
        );
    }

    // Terminated or not a mention at all.
    for text in [
        "@foo bar",
        "@foo\tbar",
        "@foo\nbar",
        "@foo ",
        "email@example.com",
        "no mention here",
    ] {
        assert_eq!(
            extract_at_query(text),
            None,
            "{text:?} should not be an in-progress mention"
        );
    }
}

// --- `!cmd` shell mode ---

/// A `!` line runs as typed, so an `@` in it is never a file mention: the
/// popup must stay shut, or Enter would complete a path instead of running
/// the command. With shell mode off the same line is a message and mentions
/// work as usual.
#[test]
fn at_in_a_shell_line_opens_no_file_popup() {
    for (line, shell_mode, popup) in [
        ("!echo @sr", true, false),
        ("!echo @sr", false, true),
        ("echo @sr", true, true),
    ] {
        let mut config = Config::default();
        config.ui.shell_mode_enabled = shell_mode;
        let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
        let mut app = App::new(config, None, None, None, client, None);
        app.composer.set_text(line);
        app.sync_file_popup();
        assert_eq!(
            app.file_popup.is_visible(),
            popup,
            "{line:?} with shell mode {shell_mode}"
        );
    }
}

/// Pasting a `!` in front of an open mention turns the line into a shell
/// command, so the popup must shut then too, or Enter completes a path.
#[test]
fn pasting_a_bang_before_a_mention_shuts_the_file_popup() {
    let mut app = make_app();
    app.composer.set_text("@sr");
    app.sync_file_popup();
    assert!(app.file_popup.is_visible(), "control: `@sr` is a mention");
    app.composer.set_text("");
    app.handle_paste("!echo @sr".to_string());
    assert!(!app.file_popup.is_visible());
}

#[test]
fn bang_prefix_dispatches_exec_shell_with_the_command_stripped() {
    let mut app = make_app();
    let action = app
        .try_handle_command("!ls -la")
        .expect("bang input is a command, not a message")
        .expect("dispatch succeeds");
    // Destructured, not `matches!` — the point is that the `!` is stripped
    // and the rest survives intact, which a variant check wouldn't catch.
    match action {
        AppAction::ExecShell { command } => assert_eq!(command, "ls -la"),
        _ => panic!("expected an ExecShell action"),
    }
}

#[test]
fn bang_prefix_trims_surrounding_whitespace() {
    let mut app = make_app();
    let action = app
        .try_handle_command("!  echo hi  ")
        .expect("is a command")
        .expect("dispatch succeeds");
    match action {
        AppAction::ExecShell { command } => assert_eq!(command, "echo hi"),
        _ => panic!("expected an ExecShell action"),
    }
}

#[test]
fn bare_bang_shows_help_instead_of_executing() {
    let mut app = make_app();
    let action = app
        .try_handle_command("!")
        .expect("is a command")
        .expect("dispatch succeeds");
    assert!(
        !matches!(action, AppAction::ExecShell { .. }),
        "a lone `!` must not run anything"
    );
}

#[test]
fn bang_mid_message_is_a_normal_user_message() {
    // A `contains('!')` implementation fails this — and would silently turn
    // ordinary prose into shell commands.
    let mut app = make_app();
    for input in ["tell me about !important", "what does foo!() do?", "wow!"] {
        assert!(
            app.try_handle_command(input).is_none(),
            "{input:?} must reach the LLM as a message"
        );
    }
}

/// Only a `!` in column 0 enters shell mode. Submission trims the line, so
/// whitespace before the `!` — what editing away a leading word leaves — must
/// be judged before trimming, or the prose runs as a shell command.
#[test]
fn submitted_bang_must_sit_in_column_zero() {
    let mut app = make_app();
    match app.handle_submit("!ls -la\n").unwrap() {
        AppAction::ExecShell { command } => assert_eq!(command, "ls -la"),
        _ => panic!("a column-0 `!` runs its command"),
    }

    for input in [" !important: ship it", "\t!! urgent"] {
        let mut app = make_app();
        let action = app.handle_submit(input).unwrap();
        assert!(
            !matches!(action, AppAction::ExecShell { .. }),
            "{input:?} must not run as a shell command"
        );
        assert!(
            app.cells
                .iter()
                .any(|c| matches!(c, HistoryCell::User { text } if text == input)),
            "{input:?} must reach the model as a message"
        );
    }

    // Through the composer, whose Enter used to trim the `!` into column 0.
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = make_app();
    app.composer.set_text(" !important: ship it");
    let action = app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    assert!(
        !matches!(action, AppAction::ExecShell { .. }),
        "a typed spaced `!` must not run as a shell command"
    );
}

#[test]
fn slash_commands_still_dispatch_alongside_bang_handling() {
    let mut app = make_app();
    let action = app
        .try_handle_command("/poke")
        .expect("is a command")
        .expect("dispatch succeeds");
    assert!(matches!(action, AppAction::Poke));
}

#[test]
fn bang_is_inert_when_shell_mode_is_disabled() {
    let mut config = Config::default();
    config.ui.shell_mode_enabled = false;
    let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
    let mut app = App::new(config, None, None, None, client, None);
    assert!(
        app.try_handle_command("!ls").is_none(),
        "with shell mode off, `!ls` is just text for the model"
    );
}

/// A non-bracketed paste delivers a tab as a bare `KeyCode::Tab` between the
/// burst's `Char` events. In every state that binds Tab — streaming (no-op),
/// command popup (accept completion), file popup (accept mention) — the tab
/// must land in the pasted text and no completion may fire.
#[test]
fn tab_inside_paste_burst_is_pasted_not_bound() {
    use crate::tui::file_popup::FileMatch;

    type Setup = fn(&mut App<'static>);
    let cases: &[(&str, &str, Setup)] = &[
        ("streaming", "", |app| {
            app.state = AppState::Streaming {
                start: Instant::now(),
            };
        }),
        ("command popup", "/", |app| {
            app.command_popup.update_filter("/");
            assert!(app.command_popup.selected_command().is_some());
        }),
        ("file popup", "@sr", |app| {
            app.file_popup.set_pending_query("sr");
            app.file_popup.apply_results(
                "sr".to_string(),
                vec![FileMatch {
                    display: "src/main.rs".to_string(),
                    full_path: std::path::PathBuf::from("/tmp/src/main.rs"),
                    is_dir: false,
                }],
            );
            assert!(app.file_popup.is_visible());
        }),
    ];

    for (label, prefix, setup) in cases {
        let mut app = make_app();
        app.composer.set_text(prefix);
        setup(&mut app);

        app.composer.feed_paste_burst_for_test("abc");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Tab)).unwrap();
        app.handle_key(key(KeyCode::Char('d'))).unwrap();
        // A non-char key flushes the burst into the textarea.
        app.handle_key(key(KeyCode::End)).unwrap();

        assert_eq!(
            app.composer.text(),
            format!("{prefix}abc\td"),
            "case: {label}"
        );
    }
}

/// Longer than the paste detector waits before it calls a burst finished.
const PAST_THE_BURST: std::time::Duration = std::time::Duration::from_millis(150);

/// `/r`, then the rest of `/rollback list` arriving as a paste burst: the
/// text the popup filters on is still `/r…`, and its pick is another command.
fn app_with_a_command_pasted_behind_the_popup() -> App<'static> {
    let mut app = make_app();
    app.composer.set_text("/r");
    app.command_popup.update_filter("/r");
    app.composer.feed_paste_burst_for_test("ollback list");
    let pick = app.command_popup.selected_command().expect("a pick");
    assert_ne!(pick.name, "/rollback", "the popup would pick the right one");
    app
}

fn is_rollback_list(action: &AppAction) -> bool {
    matches!(
        action,
        AppAction::RollbackFiles {
            list_only: true,
            ..
        }
    )
}

/// A whole command plus Enter written in one burst (a paste into a terminal
/// without bracketed paste, a script writing to the pty). The Enter is part
/// of the paste: nothing runs — least of all the popup's pick for the two
/// characters that had landed — and the text arrives whole.
#[test]
fn enter_inside_a_paste_burst_is_pasted_and_runs_no_command() {
    let mut app = app_with_a_command_pasted_behind_the_popup();

    let action = app.handle_key(key(KeyCode::Enter)).unwrap();

    assert!(matches!(action, AppAction::Continue));
    assert!(
        app.cells.is_empty(),
        "a command ran on an Enter that was pasted text"
    );
    std::thread::sleep(PAST_THE_BURST);
    app.tick_paste_burst();
    assert_eq!(app.composer.text(), "/rollback list\n");
    assert!(
        !app.command_popup.is_visible(),
        "the popup kept its pick for text that is no longer there"
    );

    // Pressed by hand afterwards, Enter runs what is on screen.
    let action = app.handle_key(key(KeyCode::Enter)).unwrap();
    assert!(is_rollback_list(&action), "the wrong command ran");
}

/// The same paste without its Enter, then Enter by hand before the next
/// tick: the pasted text lands first, and the command on screen runs.
#[test]
fn enter_after_a_paste_burst_runs_the_command_on_screen() {
    let mut app = app_with_a_command_pasted_behind_the_popup();
    std::thread::sleep(PAST_THE_BURST);

    let action = app.handle_key(key(KeyCode::Enter)).unwrap();

    assert!(is_rollback_list(&action), "the wrong command ran");
    assert_eq!(app.composer.text(), "");
}

/// Text that lands on a tick, with no key press, reaches the `/` popup too:
/// a popup filtered by the text from before the paste is a wrong answer
/// waiting for Enter.
#[test]
fn the_command_popup_follows_text_that_lands_on_a_tick() {
    let mut app = make_app();
    app.composer.set_text("/r");
    app.command_popup.update_filter("/r");
    app.composer.feed_paste_burst_for_test("ollback");
    std::thread::sleep(PAST_THE_BURST);

    app.tick_paste_burst();

    assert_eq!(app.composer.text(), "/rollback");
    let pick = app.command_popup.selected_command().expect("a pick");
    assert_eq!(pick.name, "/rollback");
}

/// While a turn runs, no key reaches the `/` popup, so pasted text must not
/// open it: it would keep its first pick through what is typed next and run
/// that pick, not the text on screen, on the first Enter after the turn.
#[test]
fn a_paste_during_a_turn_opens_no_popup() {
    for land in [
        (|app: &mut App<'_>| app.tick_paste_burst()) as fn(&mut App<'_>),
        |app: &mut App<'_>| {
            let _ = app.handle_key(key(KeyCode::Char(' '))).unwrap();
        },
    ] {
        let mut app = make_app();
        app.state = AppState::Streaming {
            start: std::time::Instant::now(),
        };
        app.composer.feed_paste_burst_for_test("/rollback");
        std::thread::sleep(PAST_THE_BURST);

        land(&mut app);

        assert!(app.composer.text().starts_with("/rollback"));
        assert!(
            !app.command_popup.is_visible(),
            "a popup opened where no key can reach it"
        );
    }
}

#[test]
fn mode_usage_lists_only_modes_that_mode_accepts() {
    let mut app = make_app();
    let _ = app.handle_submit("/mode").unwrap();
    let usage = app
        .cells
        .iter()
        .find_map(|c| match c {
            HistoryCell::System { text } => text
                .lines()
                .find_map(|l| l.strip_prefix("Usage: /mode <"))
                .map(|rest| rest.trim_end_matches('>').to_string()),
            _ => None,
        })
        .expect("/mode prints its usage");
    for mode in usage.split('|') {
        let _ = app.handle_submit(&format!("/mode {mode}")).unwrap();
        let rejected = app
            .cells
            .iter()
            .any(|c| matches!(c, HistoryCell::System { text } if text.starts_with("Error:")));
        assert!(
            !rejected,
            "/mode usage lists `{mode}`, but /mode rejects it"
        );
    }
}

// Approval questions: the card, the keys that answer it, and what the turn
// is told.

fn approval_request(scope: Option<&str>, destructive: bool) -> cortex::approval::ApprovalRequest {
    cortex::approval::ApprovalRequest {
        tool: "run_shell".into(),
        title: "Borg wants to run a command".into(),
        detail: "cargo test -p cortex".into(),
        session_scope: scope.map(str::to_string),
        destructive,
    }
}

/// Put a question on screen and return the end the turn is waiting on.
fn ask_for_approval(
    app: &mut App<'static>,
    scope: Option<&str>,
) -> oneshot::Receiver<cortex::approval::ApprovalDecision> {
    let (respond, answer) = oneshot::channel();
    app.process_agent_event(AgentEvent::ApprovalRequest {
        request: approval_request(scope, false),
        respond,
    });
    answer
}

/// Let the pause before a question takes keys run out.
fn read_the_question(app: &mut App<'static>) {
    if let AppState::AwaitingApproval { answerable_at, .. } = &mut app.state {
        *answerable_at = Instant::now();
    }
}

/// Let a pressed answer key stand: no second letter followed it.
fn let_the_answer_stand(app: &mut App<'static>) {
    if let AppState::AwaitingApproval {
        choice: Some(choice),
        ..
    } = &mut app.state
    {
        choice.settles_at = Instant::now();
    }
    app.tick_approval();
}

/// Press one key at an open question and let it stand.
fn answer_with(app: &mut App<'static>, code: KeyCode) {
    app.handle_key(key(code)).unwrap();
    let_the_answer_stand(app);
}

/// Type the way a person does: too slowly to be taken for a paste.
fn type_slowly(app: &mut App<'static>, text: &str) {
    for c in text.chars() {
        app.handle_key(key(KeyCode::Char(c))).unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(70));
    app.tick_paste_burst();
}

#[test]
fn a_key_that_arrives_with_the_question_does_not_answer_it() {
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, None);
    // The second `y` of a double press meant for the question before.
    app.handle_key(key(KeyCode::Char('y'))).unwrap();
    assert!(
        answer.try_recv().is_err(),
        "an unread question was answered"
    );
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));

    read_the_question(&mut app);
    answer_with(&mut app, KeyCode::Char('y'));
    assert_eq!(
        answer.try_recv().ok(),
        Some(cortex::approval::ApprovalDecision::Allow)
    );
}

fn last_cell_text(app: &App<'static>) -> String {
    flatten(&app.cells.last().expect("a cell").render(80, None))
}

/// What the terminal shows below its scrollback, drawn the way the event
/// loop draws it: settled cells leave first, then the viewport is sized.
fn screen(app: &mut App<'static>, width: u16, height: u16) -> String {
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Rect, Size};
    app.flush_stable_cells(width);
    let rows = app.compute_viewport_height(Size::new(width, height));
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, rows));
    {
        let mut frame = crate::tui::custom_terminal::Frame::__test_new(&mut buffer);
        app.render_viewport(&mut frame);
    }
    (0..rows)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Spec: a question is answered from what is on screen. Its picker gets the
/// rows it asks for when the terminal has them: the whole question, every
/// option, and the row that says how to answer. The viewport used to be
/// sized for a streaming preview, so a long question lost its end and its
/// key hints with no sign that anything was cut.
#[test]
fn a_question_from_borg_shows_all_of_itself_when_the_terminal_has_room() {
    use cortex::tool_handlers::user_input::{Question, QuestionOption};
    let mut app = make_app();
    app.state = AppState::Streaming {
        start: Instant::now(),
    };
    let question = (1..=6)
        .map(|n| format!("Line {n} of the question, long enough to need most of one row here."))
        .collect::<Vec<_>>()
        .join(" ");
    let options = ["Alpha", "Bravo", "Charlie", "Delta"]
        .iter()
        .map(|label| QuestionOption {
            label: (*label).to_string(),
            description: format!("what {label} does"),
        })
        .collect();
    let (respond, _answer) = oneshot::channel();
    app.process_agent_event(AgentEvent::UserInputRequest {
        questions: vec![Question {
            id: "pick".into(),
            header: "Pick".into(),
            question,
            options,
            multi_select: false,
        }],
        respond,
    });
    assert!(app.bottom_pane.is_active());

    let wanted = app.bottom_pane.desired_height(80);
    assert!(
        wanted > 10 && wanted < 30,
        "the fixture must need rows: {wanted}"
    );
    let text = screen(&mut app, 80, 40);
    // The question wraps, so it is read with its row ends taken out.
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for n in 1..=6 {
        assert!(
            flat.contains(&format!("Line {n} of the question")),
            "{text}"
        );
    }
    for label in ["Alpha", "Bravo", "Charlie", "Delta"] {
        assert!(text.contains(label), "{label} is missing:\n{text}");
    }
    assert!(
        text.contains("enter submit"),
        "the key hints are missing:\n{text}"
    );

    // A terminal with less room than the picker wants gives it all it has
    // and never more than the terminal.
    use ratatui::layout::Size;
    assert_eq!(app.compute_viewport_height(Size::new(80, 12)), 12);
}

#[test]
fn an_approval_question_shows_the_action_and_the_keys_that_answer_it() {
    let mut app = make_app();
    let _answer = ask_for_approval(&mut app, Some("cargo test commands"));
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
    let text = screen(&mut app, 80, 24);
    assert!(text.contains("Borg wants to run a command"), "{text}");
    assert!(text.contains("cargo test -p cortex"), "{text}");
    assert!(text.contains("y allow"), "{text}");
    assert!(
        text.contains("a allow cargo test commands in this chat"),
        "{text}"
    );
    assert!(text.contains("n deny"), "{text}");
}

#[test]
fn what_the_reply_said_before_asking_does_not_push_the_question_off_screen() {
    let mut app = make_app();
    app.process_agent_event(AgentEvent::ThinkingDelta("weighing it\n".repeat(8)));
    app.process_agent_event(AgentEvent::TextDelta(
        "First I will say what I am about to do.\n".repeat(8),
    ));
    let _answer = ask_for_approval(&mut app, Some("cargo test commands"));

    let text = screen(&mut app, 80, 24);
    assert!(text.contains("Borg wants to run a command"), "{text}");
    assert!(text.contains("cargo test -p cortex"), "{text}");
    assert!(
        text.contains("a allow cargo test commands in this chat"),
        "{text}"
    );
    // The reply is above, in the terminal's own scrollback.
    assert!(!text.contains("First I will say"), "{text}");
    assert!(!text.contains("weighing it"), "{text}");
}

#[test]
fn a_question_with_a_long_action_gets_the_rows_to_show_it() {
    let mut app = make_app();
    let (respond, _answer) = oneshot::channel();
    let detail: Vec<String> = (1..=20).map(|n| format!("Edit src/file{n}.rs")).collect();
    app.process_agent_event(AgentEvent::ApprovalRequest {
        request: cortex::approval::ApprovalRequest {
            detail: detail.join("\n"),
            ..approval_request(Some("file changes"), false)
        },
        respond,
    });

    let text = screen(&mut app, 80, 30);
    assert!(text.contains("Borg wants to run a command"), "{text}");
    assert!(text.contains("Edit src/file1.rs"), "{text}");
    assert!(text.contains("Edit src/file20.rs"), "{text}");
    assert!(!text.contains("more lines"), "{text}");
    assert!(text.contains("a allow file changes in this chat"), "{text}");
}

#[test]
fn a_question_on_a_short_terminal_keeps_the_composer_and_the_keys_row() {
    let mut app = make_app();
    let (respond, _answer) = oneshot::channel();
    let detail: Vec<String> = (1..=20).map(|n| format!("Edit src/file{n}.rs")).collect();
    app.process_agent_event(AgentEvent::ApprovalRequest {
        request: cortex::approval::ApprovalRequest {
            detail: detail.join("\n"),
            ..approval_request(None, false)
        },
        respond,
    });

    // Too short for the whole card. The rows under it still say a question
    // is waiting, which keys answer it, and that there is more to read.
    let text = screen(&mut app, 80, 10);
    assert_eq!(text.lines().count(), 10, "{text}");
    assert!(text.contains("Borg wants to run a command"), "{text}");
    assert!(text.contains("Edit src/file1.rs"), "{text}");
    assert!(!text.contains("Edit src/file20.rs"), "{text}");
    assert!(
        text.contains("↓ to read the rest, then press y or n"),
        "{text}"
    );
    assert!(text.contains("y to allow"), "{text}");

    // Scrolling brings the end of the action, and the card's last line, up.
    read_the_question(&mut app);
    for _ in 0..3 {
        app.handle_key(key(KeyCode::PageDown)).unwrap();
        screen(&mut app, 80, 10);
    }
    let text = screen(&mut app, 80, 10);
    assert!(text.contains("Edit src/file20.rs"), "{text}");
    assert!(text.contains("y allow"), "{text}");
    assert!(text.contains("— press y or n"), "{text}");
    assert!(
        matches!(app.state, AppState::AwaitingApproval { .. }),
        "scrolling answers nothing"
    );

    app.handle_key(key(KeyCode::PageUp)).unwrap();
    app.handle_key(key(KeyCode::PageUp)).unwrap();
    app.handle_key(key(KeyCode::PageUp)).unwrap();
    let text = screen(&mut app, 80, 10);
    assert!(text.contains("Borg wants to run a command"), "{text}");
}

#[test]
fn a_question_about_something_destructive_says_so_until_it_is_answered() {
    let mut app = make_app();
    let (respond, _answer) = oneshot::channel();
    app.process_agent_event(AgentEvent::ApprovalRequest {
        request: approval_request(None, true),
        respond,
    });
    assert!(
        last_cell_text(&app).contains("This may be hard to undo."),
        "{}",
        last_cell_text(&app)
    );

    read_the_question(&mut app);
    answer_with(&mut app, KeyCode::Char('n'));
    assert!(
        !last_cell_text(&app).contains("hard to undo"),
        "{}",
        last_cell_text(&app)
    );
}

#[test]
fn each_answer_key_tells_the_turn_and_the_card_what_was_decided() {
    use cortex::approval::ApprovalDecision;
    for (code, decision, shown) in [
        (KeyCode::Char('y'), ApprovalDecision::Allow, "Allowed"),
        (
            KeyCode::Char('a'),
            ApprovalDecision::AllowForSession,
            "Allowed, and cargo test commands for the rest of this chat",
        ),
        (KeyCode::Char('n'), ApprovalDecision::Deny, "Denied"),
        (KeyCode::Esc, ApprovalDecision::Deny, "Denied"),
    ] {
        let mut app = make_app();
        let mut answer = ask_for_approval(&mut app, Some("cargo test commands"));
        read_the_question(&mut app);
        answer_with(&mut app, code);
        assert_eq!(answer.try_recv().ok(), Some(decision), "{code:?}");
        // The turn is still running on the other side.
        assert!(matches!(app.state, AppState::Streaming { .. }), "{code:?}");
        let text = last_cell_text(&app);
        assert!(text.contains(shown), "{code:?}: {text}");
        assert!(
            !text.contains("n deny"),
            "{code:?}: keys still shown: {text}"
        );
    }
}

#[test]
fn an_action_asked_about_every_time_offers_no_standing_answer() {
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, None);
    read_the_question(&mut app);
    assert!(!last_cell_text(&app).contains("in this chat"));
    // `a` is no answer here. It is a letter, and starts a message.
    answer_with(&mut app, KeyCode::Char('a'));
    assert!(answer.try_recv().is_err(), "`a` answered");
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
    assert_eq!(app.composer.text(), "a");
    app.handle_key(key(KeyCode::Backspace)).unwrap();
    // Enter on its own answers nothing.
    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert!(answer.try_recv().is_err(), "Enter answered");
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));

    answer_with(&mut app, KeyCode::Char('y'));
    assert_eq!(
        answer.try_recv().ok(),
        Some(cortex::approval::ApprovalDecision::Allow)
    );
}

#[test]
fn an_open_question_shows_its_whole_action_and_an_answered_one_keeps_the_head() {
    let mut request = approval_request(None, true);
    request.detail = (1..=30)
        .map(|n| format!("Delete file{n}.txt"))
        .collect::<Vec<_>>()
        .join("\n");
    let open = HistoryCell::Approval {
        request: request.clone(),
        status: crate::tui::history::ApprovalStatus::Pending,
    };
    let text = flatten(&open.render(80, None));
    assert!(text.contains("Delete file30.txt"), "{text}");
    assert!(!text.contains("more lines"), "{text}");

    let answered = HistoryCell::Approval {
        request,
        status: crate::tui::history::ApprovalStatus::Denied,
    };
    let text = flatten(&answered.render(80, None));
    assert!(text.contains("Delete file12.txt"), "{text}");
    assert!(!text.contains("Delete file13.txt"), "{text}");
    assert!(text.contains("… 18 more lines"), "{text}");
}

/// Every approval card still in the view, as (action, what it says below).
fn cards(app: &App<'static>) -> Vec<(String, String)> {
    app.cells
        .iter()
        .filter_map(|cell| match cell {
            HistoryCell::Approval { request, .. } => {
                let text = flatten(&cell.render(80, None));
                let last = text.lines().last().unwrap_or_default().trim().to_string();
                Some((request.detail.clone(), last))
            }
            _ => None,
        })
        .collect()
}

fn ask_about(
    app: &mut App<'static>,
    detail: &str,
) -> oneshot::Receiver<cortex::approval::ApprovalDecision> {
    let (respond, answer) = oneshot::channel();
    app.process_agent_event(AgentEvent::ApprovalRequest {
        request: cortex::approval::ApprovalRequest {
            detail: detail.to_string(),
            ..approval_request(None, false)
        },
        respond,
    });
    answer
}

#[test]
fn a_second_question_waits_its_turn_instead_of_replacing_the_first() {
    use cortex::approval::ApprovalDecision;
    let mut app = make_app();
    let mut first = ask_about(&mut app, "touch one");
    let mut second = ask_about(&mut app, "touch two");
    // Replaced, the first's answer channel would be dropped, which the
    // daemon reads as "nobody is here".
    assert!(matches!(
        first.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(screen(&mut app, 100, 24).contains("(1 more waiting)"));

    read_the_question(&mut app);
    answer_with(&mut app, KeyCode::Char('y'));
    assert_eq!(first.try_recv().ok(), Some(ApprovalDecision::Allow));
    assert!(
        matches!(app.state, AppState::AwaitingApproval { .. }),
        "the second question is now the one on screen"
    );
    // The `y` that answered the first cannot also answer the second.
    answer_with(&mut app, KeyCode::Char('y'));
    assert!(second.try_recv().is_err());

    read_the_question(&mut app);
    answer_with(&mut app, KeyCode::Char('n'));
    assert_eq!(second.try_recv().ok(), Some(ApprovalDecision::Deny));
    assert!(matches!(app.state, AppState::Streaming { .. }));
    assert_eq!(
        cards(&app),
        [
            ("touch one".to_string(), "Allowed".to_string()),
            ("touch two".to_string(), "Denied".to_string()),
        ]
    );
}

#[test]
fn an_answer_given_in_another_window_settles_the_card_here() {
    let mut app = make_app();
    let answer = ask_about(&mut app, "touch one");
    // The other window's answer reaches the daemon, which retires this
    // window's end of the question and then says how it was answered.
    drop(answer);
    app.process_agent_event(AgentEvent::SystemNotice {
        category: super::PROMPT_ANSWERED_ELSEWHERE.to_string(),
        text: "always".to_string(),
    });

    assert!(
        matches!(app.state, AppState::Streaming { .. }),
        "the keys are the composer's again"
    );
    assert_eq!(
        cards(&app),
        [("touch one".to_string(), "Allowed".to_string())]
    );
    assert!(
        !app.cells
            .iter()
            .any(|c| matches!(c, HistoryCell::System { .. })),
        "the notice is not shown as a message"
    );
}

#[test]
fn an_answer_elsewhere_to_a_waiting_question_leaves_the_one_on_screen() {
    let mut app = make_app();
    let mut first = ask_about(&mut app, "touch one");
    let second = ask_about(&mut app, "touch two");
    drop(second);
    app.process_agent_event(AgentEvent::SystemNotice {
        category: super::PROMPT_ANSWERED_ELSEWHERE.to_string(),
        text: "false".to_string(),
    });

    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
    assert!(app.queued_approvals.is_empty());
    let shown = cards(&app);
    assert_eq!(shown[1], ("touch two".to_string(), "Denied".to_string()));
    assert!(shown[0].1.contains("y allow"), "{shown:?}");

    read_the_question(&mut app);
    answer_with(&mut app, KeyCode::Char('y'));
    assert_eq!(
        first.try_recv().ok(),
        Some(cortex::approval::ApprovalDecision::Allow)
    );
    assert!(matches!(app.state, AppState::Streaming { .. }));
}

#[test]
fn a_turn_that_ends_with_a_question_open_retires_the_card() {
    for end in [
        AgentEvent::TurnComplete,
        AgentEvent::Error("cancelled".into()),
    ] {
        let mut app = make_app();
        let _first = ask_about(&mut app, "touch one");
        let _second = ask_about(&mut app, "touch two");
        app.process_agent_event(end);

        assert!(!matches!(app.state, AppState::AwaitingApproval { .. }));
        assert!(app.queued_approvals.is_empty());
        for (action, says) in cards(&app) {
            assert_eq!(says, "Not answered", "{action}");
        }
    }
}

#[test]
fn letters_of_a_message_being_typed_do_not_answer_the_question() {
    let mut app = make_app();
    app.enter_streaming();
    // Typing a steer when the card comes up.
    for c in "wai".chars() {
        app.handle_key(key(KeyCode::Char(c))).unwrap();
    }
    let mut answer = ask_for_approval(&mut app, Some("cargo test commands"));
    read_the_question(&mut app);
    for c in "t, any".chars() {
        app.handle_key(key(KeyCode::Char(c))).unwrap();
    }
    assert!(answer.try_recv().is_err(), "the draft's letters answered");
    // Keys this close together are held as a possible paste until they stop.
    std::thread::sleep(std::time::Duration::from_millis(70));
    app.tick_paste_burst();
    assert_eq!(app.composer.text(), "wait, any");
    assert!(
        screen(&mut app, 100, 24).contains("send or clear your message, then press y, a or n"),
        "{}",
        screen(&mut app, 100, 24)
    );

    // Esc is the one key that is the question's even with a draft: it refuses.
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert_eq!(
        answer.try_recv().ok(),
        Some(cortex::approval::ApprovalDecision::Deny)
    );
}

#[test]
fn keys_typed_as_the_question_appears_keep_it_unanswerable_until_a_pause() {
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, Some("cargo test commands"));
    let AppState::AwaitingApproval { answerable_at, .. } = &app.state else {
        panic!("asking");
    };
    let first_deadline = *answerable_at;
    std::thread::sleep(std::time::Duration::from_millis(5));
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    assert!(answer.try_recv().is_err());
    let AppState::AwaitingApproval { answerable_at, .. } = &app.state else {
        panic!("still asking");
    };
    assert!(*answerable_at > first_deadline, "the wait starts again");
}

#[test]
fn editing_chords_are_not_answers() {
    use crossterm::event::KeyModifiers;
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, Some("cargo test commands"));
    read_the_question(&mut app);
    for c in ['a', 'y', 'n'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
            .unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT))
            .unwrap();
    }
    assert!(answer.try_recv().is_err());
    assert!(matches!(app.state, AppState::AwaitingApproval { .. }));

    app.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT))
        .unwrap();
    let_the_answer_stand(&mut app);
    assert_eq!(
        answer.try_recv().ok(),
        Some(cortex::approval::ApprovalDecision::Allow)
    );
}

/// Found by typing at a live question: "wait any" dropped its `w` and took
/// its `a` as "allow touch commands in this chat", and the command ran.
#[test]
fn a_sentence_started_at_an_open_question_is_a_message_not_an_answer() {
    for sentence in ["wait any", "actually no", "you should not", "no, use mv"] {
        let mut app = make_app();
        let mut answer = ask_for_approval(&mut app, Some("touch commands"));
        read_the_question(&mut app);
        type_slowly(&mut app, sentence);
        let_the_answer_stand(&mut app);
        assert!(answer.try_recv().is_err(), "{sentence:?} answered");
        assert!(matches!(app.state, AppState::AwaitingApproval { .. }));
        assert_eq!(app.composer.text(), sentence);
    }
}

#[test]
fn an_answer_key_counts_once_no_second_letter_follows_it() {
    use cortex::approval::ApprovalDecision;
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, Some("touch commands"));
    read_the_question(&mut app);
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    app.tick_approval();
    assert!(
        answer.try_recv().is_err(),
        "answered before the wait was over"
    );
    assert!(app.composer.text().is_empty());

    let_the_answer_stand(&mut app);
    assert_eq!(
        answer.try_recv().ok(),
        Some(ApprovalDecision::AllowForSession)
    );
}

#[test]
fn enter_or_the_same_key_again_answers_without_the_wait() {
    use cortex::approval::ApprovalDecision;
    for (second, decision) in [
        (KeyCode::Enter, ApprovalDecision::Allow),
        (KeyCode::Char('y'), ApprovalDecision::Allow),
    ] {
        let mut app = make_app();
        let mut answer = ask_for_approval(&mut app, None);
        read_the_question(&mut app);
        app.handle_key(key(KeyCode::Char('y'))).unwrap();
        app.handle_key(key(second)).unwrap();
        assert_eq!(answer.try_recv().ok(), Some(decision), "{second:?}");
        assert!(app.composer.text().is_empty(), "{second:?}");
    }
    // Esc refuses even after an allow key was pressed.
    let mut app = make_app();
    let mut answer = ask_for_approval(&mut app, None);
    read_the_question(&mut app);
    app.handle_key(key(KeyCode::Char('y'))).unwrap();
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert_eq!(answer.try_recv().ok(), Some(ApprovalDecision::Deny));
}

#[test]
fn an_answer_typed_as_a_word_and_sent_answers_the_question() {
    use cortex::approval::ApprovalDecision;
    for (word, scope, decision) in [
        ("yes", None, Some(ApprovalDecision::Allow)),
        ("No", None, Some(ApprovalDecision::Deny)),
        (
            "always",
            Some("touch commands"),
            Some(ApprovalDecision::AllowForSession),
        ),
        // Not offered for this action, so it is not an answer to it.
        ("always", None, None),
    ] {
        let mut app = make_app();
        app.enter_streaming();
        let mut answer = ask_for_approval(&mut app, scope);
        read_the_question(&mut app);
        type_slowly(&mut app, word);
        app.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(answer.try_recv().ok(), decision, "{word:?} {scope:?}");
        if decision.is_some() {
            assert!(
                app.composer.text().is_empty(),
                "{word:?} was left in the box"
            );
        }
    }
}
