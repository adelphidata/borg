//! Keyboard input handlers for each `AppState`.
//!
//! All key routing lives here. The public entry point `App::handle_key`
//! dispatches to the per-state handler, which in turn delegates to scroll
//! primitives and small extracted helpers (`scroll_up_by`, `scroll_to_bottom`,
//! `cycle_collaboration_mode`, etc.) also defined in this file.
//!
//! ⚠ Mouse tracking is intentionally disabled at the terminal level
//! (see `tui/mod.rs` — `EnableAlternateScroll`). Wheel events arrive as
//! `KeyCode::Up`/`KeyCode::Down`. See the Rule A/B/C comment inside
//! `handle_key_idle` — do NOT collapse those tiers.

use anyhow::Result;

use cortex::config::CollaborationMode;

use super::super::history::HistoryCell;
use super::super::plan_overlay::PlanOption;
use super::super::transcript_pager::PagerAction;
use super::{read_clipboard, App, AppAction, AppState, BacktrackPhase, QueuedMessage};

/// The command name of a composer line that is a slash command (`/x …`),
/// or `None` for ordinary text. A lone `/` and a `/` followed by
/// whitespace are not commands.
fn slash_command_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('/')?;
    let name = rest.split_whitespace().next()?;
    if !rest.starts_with(name) {
        return None;
    }
    Some(name)
}

/// True for a bare Ctrl+Z (the conventional shell suspend chord). Other
/// modifier combinations (Ctrl+Shift+Z, Ctrl+Alt+Z) are deliberately excluded
/// so a future binding can claim them without colliding with suspend.
pub(crate) fn is_suspend_key(key: &crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    key.code == KeyCode::Char('z')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SHIFT)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

impl<'a> App<'a> {
    // The terminal owns scrollback in inline-viewport mode (xterm Alternate
    // Scroll Mode + `insert_history_lines`). The app no longer maintains a
    // scroll model, so there are no scroll primitives here — wheel/trackpad
    // events scroll the terminal natively, and Up/Down route to composer
    // history.

    /// Enter backtrack-selection mode if there are any past user messages.
    /// Returns `true` when the mode was entered.
    fn try_enter_backtrack(&mut self) -> bool {
        let user_indices: Vec<usize> = self
            .cells
            .iter()
            .enumerate()
            .filter(|(_, c)| matches!(c, HistoryCell::User { .. }))
            .map(|(i, _)| i)
            .collect();
        if user_indices.is_empty() {
            return false;
        }
        self.backtrack = BacktrackPhase::Selecting {
            user_message_indices: user_indices,
            cursor: 0, // 0 = most recent
        };
        true
    }

    /// Cycle collaboration mode: Execute ↔ Plan.
    /// Tracks entering/leaving Plan so the post-turn review overlay can
    /// restore the user's prior mode on "Proceed".
    fn cycle_collaboration_mode(&mut self) {
        let current = self.config.conversation.collaboration_mode;
        let next = match current {
            CollaborationMode::Execute => CollaborationMode::Plan,
            CollaborationMode::Plan => CollaborationMode::Execute,
        };
        if next == CollaborationMode::Plan {
            self.previous_collab_mode = Some(current);
        } else {
            self.previous_collab_mode = None;
        }
        self.set_mode(next);
        self.push_system_message(format!("[mode: {next}]"));
        self.toast_info(format!("Mode → {next}"));
    }

    // =========================================================================
    // NO MOUSE HANDLER.
    // =========================================================================
    // We do not enable any mouse tracking mode (see tui::mod::EnableAlternateScroll),
    // so the event loop never dispatches crossterm mouse events to us. This is
    // what keeps native click+drag text selection working in all terminals with
    // no modifier keys.
    //
    // Mouse-wheel scroll still works because xterm Alternate Scroll Mode
    // (?1007h) makes the terminal translate wheel events into CUR_UP / CUR_DOWN
    // key sequences. Those arrive as KeyCode::Up / KeyCode::Down and are routed
    // by `handle_key_idle` via a three-tier heuristic: transcript scroll when
    // already scrolled up or composer is idle, composer history when the
    // composer has text or is browsing history.
    //
    // DO NOT add `fn handle_mouse`. DO NOT match `Event::Mouse` in tui/mod.rs.
    // Either would require turning on a mouse tracking mode, which breaks text
    // selection. Source-guard tests in `tui/mod.rs` enforce this.
    // =========================================================================

    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> Result<AppAction> {
        // REPORT_EVENT_TYPES (kitty keyboard protocol, requested in
        // tui_lifecycle::set_modes) delivers both Press and Release for every
        // key. Forwarding Release would double-fire Enter/Esc handling — e.g.
        // the Enter that submits `/uninstall` would immediately re-trigger as
        // "cancel" inside ConfirmingUninstall. Only Press (and Repeat) reach
        // the per-state handlers below.
        //
        // The flag is not requested on every terminal (iTerm2 and tmux's
        // `xterm` extended-keys format mishandle it — see
        // `keyboard_enhancement_flags`). There, Release simply never arrives and
        // this guard is inert; it must stay either way, since the same binary
        // runs on terminals that do report it.
        if key.kind == crossterm::event::KeyEventKind::Release {
            return Ok(AppAction::Continue);
        }
        // BottomPane host takes priority: when a modal view (e.g. the
        // request_user_input picker overlay) is active, route every key
        // there first. The host returns `true` when a view consumed the
        // key, in which case the App-level state handlers below stay out
        // of it. Ctrl-C is routed via `on_ctrl_c` so the App can decide
        // whether to ALSO cancel the in-flight turn after the overlay
        // dismisses itself.
        if self.bottom_pane.is_active() {
            use crossterm::event::{KeyCode, KeyModifiers};
            let is_ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if is_ctrl_c {
                // Let the view handle it (mark itself done with interrupt
                // markers); then we also tear down the in-flight turn,
                // matching the legacy `handle_key_awaiting_input` Ctrl-C
                // semantics. on_ctrl_c returning Handled is the signal we
                // need to also kill the turn.
                let outcome = self.bottom_pane.on_ctrl_c();
                if outcome == super::super::bottom_pane::CancellationEvent::Handled {
                    if let Some(token) = self.cancel_token.take() {
                        token.cancel();
                    }
                    self.event_rx = None;
                    self.steer_tx = None;
                    self.composer.set_text("");
                    self.cells.push(HistoryCell::System {
                        text: "[interrupted]".to_string(),
                    });
                    self.state = AppState::Idle;
                }
                return Ok(AppAction::Continue);
            }
            // Normal key path: dispatch to active view. After dispatch,
            // the host may have dropped the view (overlay submitted or
            // Esc-cancelled). In either case we resume the streaming
            // surface — the responder oneshot was already consumed
            // inside the overlay's submit/cancel paths.
            self.bottom_pane.handle_key_event(key);
            if !self.bottom_pane.is_active() {
                self.composer.set_text("");
                self.resume_streaming();
            }
            return Ok(AppAction::Continue);
        }
        // Ctrl+Z suspends to the shell — but only from an inline surface. While
        // a popup or alt-screen view owns the screen, restore/resume would fight
        // that surface's own terminal state, so we leave Ctrl+Z to it.
        if is_suspend_key(&key) && !self.any_popup_visible() && !self.wants_alt_screen() {
            return Ok(AppAction::Suspend);
        }
        if matches!(
            self.state,
            AppState::Idle | AppState::Streaming { .. } | AppState::AwaitingApproval { .. }
        ) {
            // A burst that went idle is finished text. It goes into the
            // composer before this key is routed, and the popups follow:
            // a popup still filtered by what was there before the paste
            // would run its pick for that, not for what is on screen.
            if self.composer.tick() {
                self.popups_follow_landed_text();
            }
            // A Tab or Enter inside a non-bracketed paste burst is pasted
            // text. Route it into the burst before popup completion or
            // accept (Idle) or the streaming bindings can claim it — either
            // would act on the part of the paste that has already landed.
            if self.composer.capture_burst_control(&key) {
                return Ok(AppAction::Continue);
            }
        }
        match &self.state {
            AppState::ConfirmingUninstall => self.handle_key_confirming_uninstall(key),
            AppState::AwaitingApproval { .. } => self.handle_key_awaiting_approval(key),
            AppState::PlanReview => self.handle_key_plan_review(key),
            AppState::TranscriptPager => self.handle_key_transcript_pager(key),
            AppState::Streaming { .. } => self.handle_key_streaming(key),
            AppState::Idle => self.handle_key_idle(key),
        }
    }

    fn handle_key_confirming_uninstall(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<AppAction> {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                return Ok(AppAction::Uninstall);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => {
                self.push_system_message("Uninstall cancelled.".to_string());
                self.state = AppState::Idle;
            }
            _ => {}
        }
        Ok(AppAction::Continue)
    }

    fn handle_key_awaiting_approval(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<AppAction> {
        use cortex::approval::ApprovalDecision;
        use crossterm::event::{KeyCode, KeyModifiers};
        // Ctrl+A and Ctrl+N are editing keys, not letters.
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        // A draft in the composer means the person is writing a message.
        // Their keys keep going to the draft, where the `a` of "wait" is a
        // letter and not "allow for this chat". Sending or clearing the
        // draft gives the keys back to the question. Esc stays the
        // question's: it only ever refuses.
        if self.composer.has_draft() && key.code != KeyCode::Esc {
            if key.code == KeyCode::Enter && plain {
                // "yes" and Enter is an answer, not a message to the agent.
                if let Some(decision) = self.approval_answer_in_words() {
                    self.composer.set_text("");
                    self.answer_approval(decision);
                    return Ok(AppAction::Continue);
                }
            }
            return self.key_for_the_draft(key);
        }
        let AppState::AwaitingApproval {
            answerable_at,
            choice,
            ..
        } = &mut self.state
        else {
            return Ok(AppAction::Continue);
        };
        // A key still on its way from the last question must not answer
        // this one before it has been read. Each such key starts the wait
        // again, so only a key pressed after a pause counts.
        let now = std::time::Instant::now();
        if now < *answerable_at {
            *answerable_at = now + super::APPROVAL_ARM_DELAY;
            return Ok(AppAction::Continue);
        }
        let letter = match key.code {
            KeyCode::Char(c) if plain => Some(c),
            _ => None,
        };
        if let Some(pressed) = choice.take() {
            match (key.code, letter) {
                (KeyCode::Enter, _) => {
                    self.answer_approval(pressed.decision);
                    return Ok(AppAction::Continue);
                }
                // The same key again is impatience, not a word.
                (_, Some(c)) if c.eq_ignore_ascii_case(&pressed.key) => {
                    self.answer_approval(pressed.decision);
                    return Ok(AppAction::Continue);
                }
                // A second letter this soon is a word. Both letters start
                // the message, and the question stays open.
                (_, Some(_)) => {
                    let first = crossterm::event::KeyEvent::new(
                        KeyCode::Char(pressed.key),
                        KeyModifiers::NONE,
                    );
                    self.key_for_the_draft(first)?;
                    return self.key_for_the_draft(key);
                }
                (KeyCode::Esc, _) => {}
                _ => *choice = Some(pressed),
            }
        }
        match (key.code, letter) {
            (KeyCode::Esc, _) => self.answer_approval(ApprovalDecision::Deny),
            // A card taller than the terminal is read by scrolling it.
            (KeyCode::Up, _) => return Ok(self.scroll_approval(-1)),
            (KeyCode::Down, _) => return Ok(self.scroll_approval(1)),
            (KeyCode::PageUp, _) => return Ok(self.scroll_approval(-10)),
            (KeyCode::PageDown, _) => return Ok(self.scroll_approval(10)),
            (_, Some(c)) => match self.approval_answer_for(c) {
                Some(decision) => {
                    if let AppState::AwaitingApproval { choice, .. } = &mut self.state {
                        *choice = Some(super::ApprovalChoice {
                            key: c,
                            decision,
                            settles_at: now + super::APPROVAL_SETTLE_DELAY,
                        });
                    }
                }
                // Any other letter starts a message.
                None => return self.key_for_the_draft(key),
            },
            _ => {}
        }
        Ok(AppAction::Continue)
    }

    /// What an answer key decides, if `key` is one this question offers.
    fn approval_answer_for(&self, key: char) -> Option<cortex::approval::ApprovalDecision> {
        use cortex::approval::ApprovalDecision;
        let AppState::AwaitingApproval { offers_session, .. } = &self.state else {
            return None;
        };
        match key.to_ascii_lowercase() {
            'y' => Some(ApprovalDecision::Allow),
            'a' if *offers_session => Some(ApprovalDecision::AllowForSession),
            'n' => Some(ApprovalDecision::Deny),
            _ => None,
        }
    }

    /// The draft read as an answer: a person who types "yes" and presses
    /// Enter at a question is answering it.
    fn approval_answer_in_words(&self) -> Option<cortex::approval::ApprovalDecision> {
        let text = self.composer.text();
        match text.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => self.approval_answer_for('y'),
            "a" | "always" => self.approval_answer_for('a'),
            "n" | "no" => self.approval_answer_for('n'),
            _ => None,
        }
    }

    /// Hand a key to the message being written while a question is open.
    fn key_for_the_draft(&mut self, key: crossterm::event::KeyEvent) -> Result<AppAction> {
        let action = self.handle_key_streaming(key)?;
        if !matches!(self.state, AppState::AwaitingApproval { .. }) {
            // The draft's key stopped the turn (Ctrl+C, /cancel).
            self.retire_open_approvals();
        }
        Ok(action)
    }

    fn scroll_approval(&mut self, rows: i32) -> AppAction {
        let max = i32::from(self.approval_overflow);
        let next = (i32::from(self.approval_scroll) + rows).clamp(0, max);
        self.approval_scroll = u16::try_from(next).unwrap_or(0);
        AppAction::Continue
    }

    fn handle_key_plan_review(&mut self, key: crossterm::event::KeyEvent) -> Result<AppAction> {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::BackTab => {
                self.plan_overlay.cycle();
            }
            KeyCode::Char('1') => {
                self.plan_overlay.select(PlanOption::ClearAndProceed);
            }
            KeyCode::Char('2') => {
                self.plan_overlay.select(PlanOption::ProceedWithContext);
            }
            KeyCode::Char('3') => {
                self.plan_overlay.select(PlanOption::TypeFeedback);
            }
            KeyCode::Enter => {
                let selected = self.plan_overlay.selected();
                self.plan_overlay.dismiss();
                self.state = AppState::Idle;
                match selected {
                    PlanOption::ClearAndProceed => {
                        return Ok(AppAction::PlanProceed {
                            clear_context: true,
                        });
                    }
                    PlanOption::ProceedWithContext => {
                        return Ok(AppAction::PlanProceed {
                            clear_context: false,
                        });
                    }
                    PlanOption::TypeFeedback => {
                        // Dismiss to idle so user can type feedback
                    }
                }
            }
            KeyCode::Esc => {
                self.plan_overlay.dismiss();
                self.state = AppState::Idle;
            }
            _ => {}
        }
        Ok(AppAction::Continue)
    }

    fn handle_key_transcript_pager(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<AppAction> {
        match self.transcript_pager.handle_key(key) {
            PagerAction::Dismiss => {
                self.transcript_pager.dismiss();
                self.state = AppState::Idle;
                return Ok(AppAction::LeaveAltScreen);
            }
            PagerAction::None => {}
        }
        Ok(AppAction::Continue)
    }

    fn handle_key_streaming(&mut self, key: crossterm::event::KeyEvent) -> Result<AppAction> {
        use crossterm::event::{KeyCode, KeyModifiers};
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            if let Some(token) = self.cancel_token.take() {
                token.cancel();
            }
            self.event_rx = None;
            self.steer_tx = None;
            self.pending_steers.clear();
            for cell in self.cells.iter_mut().rev() {
                if let HistoryCell::Assistant { streaming, .. } = cell {
                    *streaming = false;
                    break;
                }
            }
            // Restore queued messages to composer instead of discarding
            if !self.queued_messages.is_empty() {
                let mut dropped_images = 0usize;
                let mut messages: Vec<QueuedMessage> = self.queued_messages.drain(..).collect();
                let queued_text: String = messages
                    .iter()
                    .map(|qm| qm.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let current = self.composer.text();
                let restored = if current.trim().is_empty() {
                    queued_text
                } else {
                    format!("{}\n{}", current.trim(), queued_text)
                };
                self.composer.set_text(&restored);
                // Restore images if only one queued message had them
                if messages.len() == 1 {
                    let qm = messages.remove(0);
                    if !qm.images.is_empty() {
                        self.composer.set_image_attachments(qm.images);
                    }
                } else {
                    for qm in &messages {
                        dropped_images += qm.images.len();
                    }
                }
                if dropped_images > 0 {
                    self.cells.push(HistoryCell::System {
                        text: format!(
                            "[interrupted — queued messages restored to composer ({dropped_images} image{} discarded)]",
                            if dropped_images == 1 { "" } else { "s" }
                        ),
                    });
                } else {
                    self.cells.push(HistoryCell::System {
                        text: "[interrupted — queued messages restored to composer]".to_string(),
                    });
                }
            } else {
                self.cells.push(HistoryCell::System {
                    text: "[interrupted]".to_string(),
                });
            }
            self.previous_collab_mode = None;
            self.retire_open_approvals();
            self.state = AppState::Idle;
        } else if key.code == KeyCode::Up && key.modifiers.contains(KeyModifiers::ALT) {
            // Pop last queued message back into composer for editing
            if let Some(qm) = self.queued_messages.pop_back() {
                self.composer.set_text(&qm.text);
                self.composer.set_image_attachments(qm.images);
                // Remove the User + System cells that were added when it was queued
                let len = self.cells.len();
                if len >= 2
                    && matches!(self.cells[len - 1], HistoryCell::System { .. })
                    && matches!(self.cells[len - 2], HistoryCell::User { .. })
                {
                    self.truncate_cells(len - 2);
                }
            }
        } else if key.code == KeyCode::Enter {
            // Send as a steer (mid-turn injection at tool boundary)
            let text = self.composer.text().trim().to_string();
            // Intercept /cancel mid-stream so it doesn't get sent to
            // the agent as a steer. Equivalent to pressing Esc.
            if matches!(text.as_str(), "/cancel" | "/stop" | "/abort") {
                self.composer.set_text("");
                if let Some(token) = self.cancel_token.take() {
                    token.cancel();
                }
                self.event_rx = None;
                self.steer_tx = None;
                self.pending_steers.clear();
                for cell in self.cells.iter_mut().rev() {
                    if let HistoryCell::Assistant { streaming, .. } = cell {
                        *streaming = false;
                        break;
                    }
                }
                self.cells.push(HistoryCell::System {
                    text: "[cancelled]".to_string(),
                });
                self.previous_collab_mode = None;
                self.state = AppState::Idle;
                return Ok(AppAction::Continue);
            }
            // Any other slash command is a client-side instruction, not
            // something to inject into the model's context as a steer.
            // Keep the composer intact so the user can resend it once
            // the turn ends.
            if let Some(command) = slash_command_name(&text) {
                self.cells.push(HistoryCell::System {
                    text: format!("[busy — run /{command} when the turn finishes]"),
                });
                return Ok(AppAction::Continue);
            }
            if !text.is_empty() {
                if let Some(ref steer_tx) = self.steer_tx {
                    let _ = steer_tx.send(text.clone());
                    self.cells.push(HistoryCell::User { text: text.clone() });
                    self.cells.push(HistoryCell::System {
                        text: "[steer queued — will be sent at next tool boundary]".to_string(),
                    });
                    self.pending_steers.push_back(text);
                } else {
                    // Fallback: queue normally if no steer channel.
                    // The message is shown only in the queue preview widget
                    // until the agent finishes; on drain it gets pushed
                    // to scrollback as a normal user cell.
                    let images = self.composer.take_image_attachments_in(&text);
                    self.queued_messages
                        .push_back(QueuedMessage { text, images });
                }
                self.composer.set_text("");
            }
        } else if key.code == KeyCode::Char('e') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.toggle_last_collapsible();
        } else if key.code == KeyCode::Tab {
            // No-op during streaming
        } else if self.any_popup_visible() {
            // A popup can be open during Streaming if
            // drain_queued_if_idle started a turn while a popup was
            // visible. Route keys to the popup, not the composer.
            // Discard the returned action — we only need Continue during streaming.
            let _ = self.dispatch_key_to_popup(key)?;
        } else {
            // Pass other keys to composer so user can type ahead
            self.composer.handle_key(key);
        }
        Ok(AppAction::Continue)
    }

    fn handle_key_idle(&mut self, key: crossterm::event::KeyEvent) -> Result<AppAction> {
        use crossterm::event::{KeyCode, KeyModifiers};

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(AppAction::Quit);
        }

        // Popups get first priority for all key events (including Esc)
        if let Some(action) = self.dispatch_key_to_popup(key)? {
            return Ok(action);
        }

        // Reverse-incremental history search owns every key while active,
        // ahead of Esc/scroll/shortcut routing. Ctrl+C still quits because
        // it was already matched above.
        if self.composer.is_searching() {
            if let Some(text) = self.composer.handle_key(key) {
                return self.handle_submit(&text);
            }
            return Ok(AppAction::Continue);
        }

        // Handle backtrack mode (selecting a past user message to rewind to)
        if let Some(action) = self.handle_backtrack_key(key)? {
            return Ok(action);
        }

        // Handle error-paused queue: Enter resumes, Esc clears
        if self.last_turn_errored && !self.queued_messages.is_empty() {
            match key.code {
                KeyCode::Enter => {
                    self.last_turn_errored = false;
                    self.queue_pause_notified = false;
                    if let Some(qm) = self.queued_messages.pop_front() {
                        return self.handle_queued_submit(qm);
                    }
                    return Ok(AppAction::Continue);
                }
                KeyCode::Esc => {
                    self.last_turn_errored = false;
                    self.queue_pause_notified = false;
                    self.queued_messages.clear();
                    self.push_system_message("[queue cleared]".to_string());
                    return Ok(AppAction::Continue);
                }
                _ => {}
            }
        }

        // Esc with empty composer enters backtrack mode
        if key.code == KeyCode::Esc
            && self.composer.is_empty()
            && !self.last_turn_errored
            && self.try_enter_backtrack()
        {
            return Ok(AppAction::Continue);
        }

        // Ctrl+L — clear the screen. `cells` is the transcript Ctrl+T pages
        // through, so it keeps every earlier exchange; only what is queued for
        // the terminal goes, and a fresh header starts the cleared display.
        if key.code == KeyCode::Char('l') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.pending_scrollback.clear();
            self.banner_emitted = false;
            self.toast_info("Screen cleared — Ctrl+T shows earlier messages");
            return Ok(AppAction::ClearTranscript);
        }

        // Ctrl+T — open full-screen transcript pager (scrollable + searchable)
        if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.transcript_pager.show();
            self.state = AppState::TranscriptPager;
            return Ok(AppAction::EnterAltScreen);
        }

        // Ctrl+B / Ctrl+F / Ctrl+U intentionally fall through — the terminal
        // owns scrollback in inline-viewport mode, so app-level page scrolls
        // are no-ops. Trackpad/wheel scrolls the terminal pane natively.

        // Ctrl+D — quit when composer is empty (EOF)
        if key.code == KeyCode::Char('d')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.composer.is_empty()
        {
            return Ok(AppAction::Quit);
        }

        // Ctrl+G — launch external editor
        if key.code == KeyCode::Char('g') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(AppAction::LaunchExternalEditor);
        }

        // Ctrl+E — toggle collapse on the most recent expandable tool result
        if key.code == KeyCode::Char('e')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.toggle_last_collapsible()
        {
            return Ok(AppAction::Continue);
        }

        // Ctrl+V — paste the clipboard: an image attaches, text goes through
        // the same path as a terminal paste. An empty or unreadable clipboard
        // falls through to the composer.
        if key.code == KeyCode::Char('v') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if let Some(paste) = read_clipboard() {
                return Ok(self.apply_clipboard_paste(paste));
            }
        }

        // Shift+Tab — cycle collaboration mode (default → execute → plan → default)
        if key.code == KeyCode::BackTab {
            self.cycle_collaboration_mode();
            return Ok(AppAction::Continue);
        }

        // Voice push-to-talk hotkey — matches `voice.record_key`
        // (default `ctrl-b`). Fires a single-shot
        // recording; VAD silence detection auto-stops and transcribes.
        // Press-to-toggle rather than hold-to-record so it works on
        // terminals that don't emit KeyEventKind::Release reliably.
        // Only active when `voice.enabled` so the default Ctrl+B
        // doesn't shadow terminal page-back for users not using voice.
        if self.config.voice.enabled && matches_voice_record_key(key, &self.config.voice.record_key)
        {
            return Ok(self.cmd_voice("rec").unwrap_or(AppAction::Continue));
        }

        if let Some(action) = self.handle_command_popup_key(key)? {
            return Ok(action);
        }
        if let Some(action) = self.handle_file_popup_key(key)? {
            return Ok(action);
        }

        // Up / Down / Page / Home / End fall through to the composer.
        // Inline-viewport mode delegates transcript scrolling to the
        // terminal (xterm Alternate Scroll Mode). The composer's
        // history navigation handles Up/Down; PageUp/PageDown/Home/End
        // are no-ops at the App level — the terminal owns scrolling.
        // Ctrl+P / Ctrl+N remain the explicit history-recall keys.

        if let Some(text) = self.composer.handle_key(key) {
            return self.handle_submit(&text);
        }
        self.sync_popups_with_composer();
        Ok(AppAction::Continue)
    }

    /// Text reached the composer without a key press (a finished paste
    /// burst). The popups follow it only in `Idle`, the one state whose keys
    /// keep them current: a popup opened while a turn runs would hold its
    /// first pick through whatever is typed next, and run it on Enter once
    /// the turn ends.
    pub(super) fn popups_follow_landed_text(&mut self) {
        if matches!(self.state, AppState::Idle) {
            self.sync_popups_with_composer();
        }
    }

    /// Bring the `/` and `@` popups in line with the composer's text, unless
    /// a history search is active — the preview text isn't a user query and
    /// shouldn't open either.
    pub(super) fn sync_popups_with_composer(&mut self) {
        if !self.composer.is_searching() {
            let text = self.composer.text();
            self.command_popup.update_filter(&text);
            if !self.command_popup.is_visible() {
                self.sync_file_popup();
            }
        }
    }

    /// Handle keys during backtrack mode (selecting a past user message to rewind to).
    /// Returns `Some(action)` if handled, `None` if backtrack is inactive.
    fn handle_backtrack_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<Option<AppAction>> {
        use crossterm::event::KeyCode;

        if let BacktrackPhase::Selecting {
            ref user_message_indices,
            ref mut cursor,
        } = self.backtrack
        {
            match key.code {
                KeyCode::Up => {
                    if *cursor + 1 < user_message_indices.len() {
                        *cursor += 1;
                    }
                }
                KeyCode::Down => {
                    if *cursor > 0 {
                        *cursor -= 1;
                    }
                }
                KeyCode::Enter => {
                    let indices = user_message_indices.clone();
                    let cur = *cursor;
                    let cell_idx = indices[indices.len() - 1 - cur];
                    let text = if let HistoryCell::User { text } = &self.cells[cell_idx] {
                        text.clone()
                    } else {
                        String::new()
                    };
                    let nth = self.cells[..=cell_idx]
                        .iter()
                        .filter(|c| matches!(c, HistoryCell::User { .. }))
                        .count()
                        - 1;
                    self.backtrack = BacktrackPhase::Inactive;
                    self.truncate_cells(cell_idx);
                    self.composer.set_text(&text);
                    return Ok(Some(AppAction::RewindTo {
                        nth_user_message: nth,
                    }));
                }
                KeyCode::Esc => {
                    self.backtrack = BacktrackPhase::Inactive;
                }
                _ => {}
            }
            return Ok(Some(AppAction::Continue));
        }
        Ok(None)
    }

    /// Handle keys when the command popup is visible.
    /// Returns `Some(action)` if handled, `None` if popup not visible.
    fn handle_command_popup_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<Option<AppAction>> {
        use crossterm::event::KeyCode;

        if !self.command_popup.is_visible() {
            return Ok(None);
        }
        match key.code {
            KeyCode::Up => {
                self.command_popup.move_up();
            }
            KeyCode::Down => {
                self.command_popup.move_down();
            }
            KeyCode::Tab => {
                if let Some(cmd) = self.command_popup.selected_command() {
                    let name = cmd.name.to_string();
                    self.composer.set_text(&name);
                    self.command_popup.dismiss();
                }
            }
            KeyCode::Enter => {
                if let Some(cmd) = self.command_popup.selected_command() {
                    let name = cmd.name.to_string();
                    self.composer.set_text("");
                    self.command_popup.dismiss();
                    return Ok(Some(self.handle_submit(&name)?));
                }
                let text = self.composer.text().trim().to_string();
                self.composer.set_text("");
                self.command_popup.dismiss();
                if text.is_empty() {
                    return Ok(Some(AppAction::Continue));
                }
                return Ok(Some(self.handle_submit(&text)?));
            }
            KeyCode::Esc => {
                self.command_popup.dismiss();
                self.composer.set_text("");
            }
            _ => {
                if let Some(text) = self.composer.handle_key(key) {
                    self.command_popup.dismiss();
                    return Ok(Some(self.handle_submit(&text)?));
                }
                let text = self.composer.text();
                self.command_popup.update_filter(&text);
            }
        }
        Ok(Some(AppAction::Continue))
    }

    /// Handle keys when the file popup is visible.
    /// Returns `Some(action)` if handled, `None` if popup not visible.
    fn handle_file_popup_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Result<Option<AppAction>> {
        use crossterm::event::KeyCode;

        if !self.file_popup.is_visible() {
            return Ok(None);
        }
        match key.code {
            KeyCode::Up => {
                self.file_popup.move_up();
            }
            KeyCode::Down => {
                self.file_popup.move_down();
            }
            KeyCode::Tab | KeyCode::Enter => {
                if let Some(file) = self.file_popup.selected_file() {
                    let display = file.display.clone();
                    let path = file.full_path.clone();
                    let is_dir = file.is_dir;
                    if is_dir {
                        self.composer.set_partial_mention(display);
                        self.sync_file_popup();
                    } else {
                        let _ = path; // mentions expander re-resolves from display at submit
                        self.composer.complete_file_mention(&display);
                        self.file_popup.dismiss();
                    }
                }
            }
            KeyCode::Esc => {
                self.file_popup.dismiss();
            }
            _ => {
                self.composer.handle_key(key);
                self.sync_file_popup();
            }
        }
        Ok(Some(AppAction::Continue))
    }
}

/// Check whether `event` matches the configured `voice.record_key` spec.
///
/// Spec format: `<modifier>-<key>` lowercase. Recognized modifiers:
/// `ctrl`, `alt`, `shift`. Keys: single chars (`b`, `v`) or named keys
/// (`f1`-`f12`, `enter`, `space`, `tab`, `esc`). Unrecognized specs
/// return false so a misconfigured record_key fails closed rather than
/// hijacking a random key.
///
/// Examples: `ctrl-b`, `alt-v`, `ctrl-shift-r`, `f5`.
fn matches_voice_record_key(event: crossterm::event::KeyEvent, spec: &str) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    let spec = spec.trim().to_ascii_lowercase();
    if spec.is_empty() {
        return false;
    }
    let parts: Vec<&str> = spec.split('-').collect();
    let (mods_parts, key_part) = parts.split_at(parts.len() - 1);
    let key_part = key_part[0];

    let mut want = KeyModifiers::NONE;
    for m in mods_parts {
        match *m {
            "ctrl" | "control" => want |= KeyModifiers::CONTROL,
            "alt" | "meta" | "option" => want |= KeyModifiers::ALT,
            "shift" => want |= KeyModifiers::SHIFT,
            _ => return false, // unknown modifier — don't match anything
        }
    }
    let code_matches = match key_part {
        "enter" | "return" => event.code == KeyCode::Enter,
        "space" => event.code == KeyCode::Char(' '),
        "tab" => event.code == KeyCode::Tab,
        "esc" | "escape" => event.code == KeyCode::Esc,
        s if s.starts_with('f') && s.len() > 1 => s[1..]
            .parse::<u8>()
            .map(KeyCode::F)
            .is_ok_and(|c| c == event.code),
        s if s.chars().count() == 1 => {
            // Single character. Crossterm reports Ctrl+letter as
            // KeyCode::Char(<lower>) on most terminals — compare both
            // cases so an uppercased spec ("ctrl-B") still works.
            let Some(want_c) = s.chars().next() else {
                return false;
            };
            event.code == KeyCode::Char(want_c)
                || event.code == KeyCode::Char(want_c.to_ascii_uppercase())
        }
        _ => false,
    };
    // SHIFT is allowed-extra for letter keys because some terminals
    // pass it through even when the user typed lowercase; require exact
    // match on CTRL/ALT but be lenient on SHIFT.
    let got_relevant = event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    let want_relevant = want & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    code_matches && got_relevant == want_relevant
}

#[cfg(test)]
mod voice_key_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn slash_command_name_recognises_only_real_commands() {
        let cases: &[(&str, Option<&str>)] = &[
            ("/model gpt-5", Some("model")),
            ("/settings", Some("settings")),
            ("/", None),
            ("/ x", None),
            ("plain text", None),
            ("a /b", None),
            ("", None),
        ];
        for (input, expected) in cases {
            assert_eq!(slash_command_name(input), *expected, "input {input:?}");
        }
    }

    /// Spec: a slash command typed while a turn is streaming is a client
    /// instruction, never a steer into the model context. The TUI tells
    /// the user to retry after the turn and leaves the composer intact.
    #[test]
    fn slash_command_mid_turn_is_not_steered() {
        use crate::daemon_client::DaemonClient;
        use cortex::config::Config;
        use std::sync::Arc;
        use tokio::sync::{mpsc, Mutex};

        let client = Arc::new(Mutex::new(DaemonClient::lazy_for_tests()));
        let mut app = App::new(Config::default(), None, None, None, client, None);
        app.state = AppState::Streaming {
            start: std::time::Instant::now(),
        };
        let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<String>();
        app.steer_tx = Some(steer_tx);
        app.composer.set_text("/model gpt-5");

        app.handle_key(ev(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();

        assert!(
            steer_rx.try_recv().is_err(),
            "slash command must not be sent as a steer"
        );
        assert!(app.pending_steers.is_empty());
        assert!(app.queued_messages.is_empty(), "must not be queued either");
        assert_eq!(
            app.composer.text(),
            "/model gpt-5",
            "composer must keep the command for a later resend"
        );
        let notice = app
            .cells
            .iter()
            .rev()
            .find_map(|c| match c {
                HistoryCell::System { text } => Some(text.clone()),
                _ => None,
            })
            .expect("a notice must be shown");
        assert_eq!(notice, "[busy — run /model when the turn finishes]");
        assert!(matches!(app.state, AppState::Streaming { .. }));

        // Ordinary text still steers.
        app.composer.set_text("keep going");
        app.handle_key(ev(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(steer_rx.try_recv().as_deref(), Ok("keep going"));
    }

    #[test]
    fn ctrl_b_matches_default_spec() {
        // Default record_key is "ctrl-b" — the most common chord users
        // see on terminals; the matcher must accept the canonical event.
        let e = ev(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(matches_voice_record_key(e, "ctrl-b"));
    }

    #[test]
    fn plain_b_does_not_match_ctrl_b() {
        // No modifier on the event → must not hijack normal typing.
        let e = ev(KeyCode::Char('b'), KeyModifiers::NONE);
        assert!(!matches_voice_record_key(e, "ctrl-b"));
    }

    #[test]
    fn alt_v_matches_alt_dash_v() {
        let e = ev(KeyCode::Char('v'), KeyModifiers::ALT);
        assert!(matches_voice_record_key(e, "alt-v"));
    }

    #[test]
    fn f5_matches_function_key_spec() {
        let e = ev(KeyCode::F(5), KeyModifiers::NONE);
        assert!(matches_voice_record_key(e, "f5"));
    }

    #[test]
    fn unknown_modifier_fails_closed() {
        // Garbage spec → never matches; better than hijacking a random
        // event because the user typoed their config.
        let e = ev(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(!matches_voice_record_key(e, "hyper-b"));
    }

    #[test]
    fn empty_spec_does_not_match_anything() {
        let e = ev(KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(!matches_voice_record_key(e, ""));
    }

    #[test]
    fn is_suspend_key_matches_only_the_bare_ctrl_z_chord() {
        let ctrl = KeyModifiers::CONTROL;
        let cases: &[(&str, KeyCode, KeyModifiers, bool)] = &[
            ("bare ctrl+z suspends", KeyCode::Char('z'), ctrl, true),
            // Plain "z" must stay normal typing, not suspend.
            ("plain z", KeyCode::Char('z'), KeyModifiers::NONE, false),
            // Decorated variants stay free for future bindings (e.g. redo).
            (
                "ctrl+shift+z",
                KeyCode::Char('z'),
                ctrl | KeyModifiers::SHIFT,
                false,
            ),
            (
                "ctrl+alt+z",
                KeyCode::Char('z'),
                ctrl | KeyModifiers::ALT,
                false,
            ),
            // A different ctrl chord must not be mistaken for suspend.
            ("ctrl+c", KeyCode::Char('c'), ctrl, false),
        ];
        for (label, code, mods, expected) in cases {
            assert_eq!(
                is_suspend_key(&ev(*code, *mods)),
                *expected,
                "case: {label}"
            );
        }
    }
}
