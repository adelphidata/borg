use tokio::sync::Mutex;

use super::echo::EchoCache;
use super::types::{EventCallback, SlackAttachment};
use crate::constants::{PEER_KIND_DIRECT, PEER_KIND_GROUP};
use crate::handler::{InboundAttachment, InboundMessage};

/// Remove bot @mention tokens from Slack message text.
///
/// Slack encodes user mentions as `<@U0BOT>` or `<@U0BOT|display-name>`. When the
/// bot is mentioned in a channel, the raw token arrives in the inbound text and
/// pollutes the agent's prompt. This strips every occurrence of the bot's own
/// mention (including the optional `|name` display form) and trims surrounding
/// whitespace. Mentions of other users are left intact.
///
/// Returns the cleaned text and whether at least one bot mention was removed —
/// downstream activation checks need that signal because the mention token no
/// longer exists in the cleaned text.
pub(super) fn strip_bot_mention(text: &str, bot_user_id: &str) -> (String, bool) {
    if bot_user_id.is_empty() || text.is_empty() {
        return (text.trim().to_string(), false);
    }

    let prefix = format!("<@{bot_user_id}");
    let mut out = String::with_capacity(text.len());
    let mut remaining = text;
    let mut stripped = false;

    while let Some(idx) = remaining.find(&prefix) {
        out.push_str(&remaining[..idx]);
        let after_prefix = &remaining[idx + prefix.len()..];
        // The character after `<@BOTID` must be either `>` or `|` for this to be
        // the bot mention (and not a longer user id that happens to share a prefix).
        match after_prefix.chars().next() {
            Some('>') => {
                remaining = &after_prefix[1..];
                stripped = true;
            }
            Some('|') => {
                // Skip through the closing `>`
                if let Some(end) = after_prefix.find('>') {
                    remaining = &after_prefix[end + 1..];
                    stripped = true;
                } else {
                    // Malformed — no closing `>`. Keep the rest verbatim and stop.
                    out.push_str(&remaining[idx..]);
                    return (out.trim().to_string(), stripped);
                }
            }
            _ => {
                // Not our mention (e.g. `<@U0BOTX>` where X makes it a different user).
                // Emit one char of the match and continue scanning after it.
                out.push_str(&remaining[idx..idx + 1]);
                remaining = &remaining[idx + 1..];
            }
        }
    }
    out.push_str(remaining);
    // Collapse any runs of whitespace created by the removal, then trim.
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (collapsed, stripped)
}

/// Rewrite the bot's own mention token (`<@BOT>` / `<@BOT|name>`) as plain
/// `@BOT`, leaving every other character — line breaks included — in place.
///
/// Group activation looks for the token in the message text, so a forwarded
/// message that happened to mention the bot would otherwise summon it on
/// behalf of someone who never addressed it.
fn defang_bot_mention(text: &str, bot_user_id: &str) -> String {
    if bot_user_id.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(idx) = remaining.find("<@") {
        out.push_str(&remaining[..idx]);
        let after_open = &remaining[idx + 2..];
        // Activation compares case-insensitively, so this must too.
        let is_bot = after_open
            .get(..bot_user_id.len())
            .is_some_and(|id| id.eq_ignore_ascii_case(bot_user_id));
        let after_id = after_open.get(bot_user_id.len()..).unwrap_or_default();
        let token_end = match after_id.chars().next() {
            Some('>') if is_bot => Some(0),
            Some('|') if is_bot => after_id.find('>'),
            _ => None,
        };
        match token_end {
            Some(end) => {
                out.push('@');
                out.push_str(&after_open[..bot_user_id.len()]);
                remaining = &after_id[end + 1..];
            }
            None if is_bot && after_id.starts_with('|') => {
                // Unterminated `<@BOT|…`: drop the opening bracket so no
                // later `>` can complete the token.
                out.push('@');
                remaining = after_open;
            }
            None => {
                out.push_str("<@");
                remaining = after_open;
            }
        }
    }
    out.push_str(remaining);
    out
}

/// A reaction added to a message, for subscriptions that triage what gets a
/// given emoji. It has no text and never starts a turn; the channel fills in
/// the text of the message it is on. `message_id` is that message, so a
/// reply lands in its thread, and the same emoji on it again is a repeat.
fn parse_reaction(event: &super::types::SlackEvent) -> Option<InboundMessage> {
    let item = event.item.as_ref().filter(|i| i.item_type == "message")?;
    Some(InboundMessage {
        sender_id: event.user.clone()?,
        text: String::new(),
        channel_id: Some(item.channel.clone()?),
        thread_id: None,
        message_id: Some(item.ts.clone()?),
        thread_ts: None,
        attachments: Vec::new(),
        reaction: Some(event.reaction.clone().filter(|r| !r.is_empty())?),
        metadata: serde_json::json!({ "event_type": "reaction_added" }),
        peer_kind: None,
    })
}

/// A forwarded message (an `is_share` attachment) is appended to the text as
/// a fenced block — see [`forwarded_section`]. It never takes part in
/// mention or command handling: it is added after the bot mention is
/// stripped, with the bot's token defanged, and it is left out when the
/// sender's own text is a slash command so it cannot become the command's
/// arguments.
///
/// Returns `None` for:
/// - Bot messages (to avoid self-reply loops)
/// - Messages from the bot's own user ID (echo detection)
/// - Messages matching recently sent text (echo cache)
/// - Message subtypes outside the conversational allowlist (`file_share`,
///   `thread_broadcast`, `me_message`): joins, topic changes, pins and any
///   subtype Slack adds later are dropped. Edits and deletes are surfaced
///   with `metadata.event_type` set to the subtype.
/// - Events without text, files, or a forwarded message
/// - Unrecognized event types (not `message`, `app_mention` or
///   `reaction_added`)
pub async fn parse_event(
    callback: &EventCallback,
    bot_user_id: Option<&str>,
    echo_cache: Option<&Mutex<EchoCache>>,
) -> Option<InboundMessage> {
    let event = &callback.event;

    // Skip bot messages to prevent loops
    if event.bot_id.is_some() {
        return None;
    }

    // Skip messages from the bot's own user ID (defense-in-depth)
    if let (Some(sender), Some(bot_id)) = (event.user.as_deref(), bot_user_id) {
        if sender == bot_id {
            return None;
        }
    }

    if event.event_type == "reaction_added" {
        return parse_reaction(event);
    }

    // Only handle message and app_mention events
    if event.event_type != "message" && event.event_type != "app_mention" {
        return None;
    }

    // Surface message edits and deletes as inbound events with metadata so the
    // downstream handler can route them. Pre-existing behavior dropped both
    // entirely; we expose them so handlers can react to the subtype.
    //
    // For `message_changed`, the new content lives in `event.message`. For
    // `message_deleted`, the deleted content lives in `event.previous_message`
    // and the original timestamp in `event.deleted_ts`. In both cases we set
    // `metadata.event_type` to the subtype so a hook or filter can decide
    // whether to invoke the agent — these aren't user prompts.
    if let Some(subtype) = event.subtype.as_deref() {
        match subtype {
            "message_changed" => {
                let nested = event.message.as_ref()?;
                let sender = nested.user.as_deref()?.to_string();
                let text = nested.text.clone().unwrap_or_default();
                if text.is_empty() {
                    return None;
                }
                let message_id = nested.ts.clone();
                let thread_ts = nested
                    .thread_ts
                    .clone()
                    .or_else(|| event.thread_ts.clone())
                    .or_else(|| message_id.clone());
                let peer_kind = match event.channel_type.as_deref() {
                    Some("im") => Some(PEER_KIND_DIRECT.to_string()),
                    Some("channel") | Some("group") | Some("mpim") => {
                        Some(PEER_KIND_GROUP.to_string())
                    }
                    _ => None,
                };
                return Some(InboundMessage {
                    sender_id: sender,
                    text,
                    channel_id: event.channel.clone(),
                    thread_id: thread_ts.clone(),
                    message_id,
                    thread_ts,
                    attachments: Vec::new(),
                    reaction: None,
                    metadata: serde_json::json!({
                        "event_type": "message_changed",
                        "previous_text": event
                            .previous_message
                            .as_ref()
                            .and_then(|m| m.text.clone()),
                    }),
                    peer_kind,
                });
            }
            "message_deleted" => {
                let prev = event.previous_message.as_ref()?;
                let sender = prev.user.as_deref()?.to_string();
                let message_id = event.deleted_ts.clone().or_else(|| prev.ts.clone());
                let thread_ts = prev
                    .thread_ts
                    .clone()
                    .or_else(|| event.thread_ts.clone())
                    .or_else(|| message_id.clone());
                let peer_kind = match event.channel_type.as_deref() {
                    Some("im") => Some(PEER_KIND_DIRECT.to_string()),
                    Some("channel") | Some("group") | Some("mpim") => {
                        Some(PEER_KIND_GROUP.to_string())
                    }
                    _ => None,
                };
                return Some(InboundMessage {
                    sender_id: sender,
                    text: prev.text.clone().unwrap_or_default(),
                    channel_id: event.channel.clone(),
                    thread_id: thread_ts.clone(),
                    message_id,
                    thread_ts,
                    attachments: Vec::new(),
                    reaction: None,
                    metadata: serde_json::json!({
                        "event_type": "message_deleted",
                    }),
                    peer_kind,
                });
            }
            // Conversational subtypes continue to the normal parse.
            "file_share" | "thread_broadcast" | "me_message" => {}
            // Allowlist, not denylist: housekeeping subtypes (topic, pin,
            // archive, ...) carry `user` and `text` and would start a turn.
            other => {
                tracing::debug!(subtype = other, "dropping non-conversational Slack subtype");
                return None;
            }
        }
    }

    let sender_id = event.user.as_deref()?;

    let forwards: Vec<&SlackAttachment> = event
        .attachments
        .iter()
        .flatten()
        .filter(|a| a.is_share)
        .collect();

    // Extract file metadata as placeholder attachments (URLs only, downloaded
    // later). A forwarded message's files are the user's too; a file present
    // on both is kept once.
    let mut seen_files = std::collections::HashSet::new();
    let attachments: Vec<InboundAttachment> = event
        .files
        .iter()
        .flatten()
        .chain(forwards.iter().flat_map(|f| f.files.iter().flatten()))
        .filter(|f| seen_files.insert(f.id.clone()))
        .map(|f| InboundAttachment {
            mime_type: f
                .mimetype
                .clone()
                .unwrap_or_else(|| crate::constants::DEFAULT_ATTACHMENT_MIME.to_string()),
            data: f.url_private.clone().unwrap_or_default(),
            filename: f.name.clone(),
        })
        .collect();

    // Normalize text: strip bot @mention tokens (e.g. `<@U0BOT>` or `<@U0BOT|name>`)
    // so they don't pollute the agent's prompt. An @mention-only message with no
    // remaining content is still valid if attachments are present.
    let raw_text = event.text.as_deref().unwrap_or("");
    let (text, mention_stripped) = match bot_user_id {
        Some(bot_id) => strip_bot_mention(raw_text, bot_id),
        None => (raw_text.to_string(), false),
    };
    // The mention token is gone from `text`, so downstream mention-mode
    // activation can no longer find it — record that this message addressed
    // the bot. `app_mention` events are addressed by definition.
    let addressed_to_bot = mention_stripped || event.event_type == "app_mention";
    let forwarded = forwarded_section(&forwards, bot_user_id);

    // A message is valid if it has non-empty text, at least one attachment, or
    // a forwarded message. This allows pure file uploads (file_share with empty
    // text) and forwards sent without a note to flow through, and allows
    // bot-mention-only messages when files are attached.
    if text.is_empty() && attachments.is_empty() && forwarded.is_empty() {
        return None;
    }

    // Check echo cache — skip if this text matches a recently sent outbound message.
    // Only meaningful for non-empty text; attachment-only messages bypass the cache.
    if !text.is_empty() {
        if let Some(cache) = echo_cache {
            if cache.lock().await.is_echo(&text) {
                return None;
            }
        }
    }

    // Append the forwarded message only now: mention stripping, the
    // addressed-to-bot verdict and the echo check above all saw the sender's
    // own words alone.
    let text = if forwarded.is_empty() {
        text
    } else if crate::commands::is_command(&text) {
        // The command dispatcher reads everything after the command word as
        // its arguments; forwarded text must not become them.
        tracing::debug!("Slack forwarded message left out: the sender's text is a slash command");
        text
    } else if text.is_empty() {
        forwarded
    } else {
        format!("{text}\n\n{forwarded}")
    };

    let peer_kind = match event.channel_type.as_deref() {
        Some("im") => Some(PEER_KIND_DIRECT.to_string()),
        Some("channel") | Some("group") | Some("mpim") => Some(PEER_KIND_GROUP.to_string()),
        _ => None,
    };

    Some(InboundMessage {
        sender_id: sender_id.to_string(),
        text,
        channel_id: event.channel.clone(),
        // Populate thread_id from thread_ts so the gateway handler isolates
        // per-thread conversation history. `thread_ts` is Slack's parent-message
        // timestamp and is None for top-level (non-threaded) messages.
        thread_id: event.thread_ts.clone(),
        message_id: event.ts.clone(),
        thread_ts: event.thread_ts.clone(),
        attachments,
        reaction: None,
        metadata: serde_json::json!({
            "event_type": event.event_type,
            "addressed_to_bot": addressed_to_bot,
        }),
        peer_kind,
    })
}

/// One ceiling shared by every forward in a message.
const SLACK_FORWARDS_MAX_CHARS: usize = 8000;

/// Render every forwarded message as one block fenced as untrusted: the user
/// points at it, but someone else wrote it. Author and channel names collapse
/// to one line so a hostile name cannot fake the frame, and the bot's own
/// mention token is defanged so a forward cannot summon the bot. A forward
/// with neither text nor files adds nothing; returns an empty string when
/// nothing was forwarded.
fn forwarded_section(forwards: &[&SlackAttachment], bot_user_id: Option<&str>) -> String {
    let inline = |s: Option<&str>| {
        s.unwrap_or_default()
            .split(['\r', '\n', '[', ']'])
            .filter(|p| !p.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut sections = Vec::new();
    for forward in forwards {
        let body = [forward.text.as_deref(), forward.fallback.as_deref()]
            .into_iter()
            .flatten()
            .find(|t| !t.trim().is_empty())
            .unwrap_or_default();
        if body.is_empty() && forward.files.as_ref().is_none_or(Vec::is_empty) {
            continue;
        }
        let mut header = String::from("[Forwarded Slack message");
        let author = inline(forward.author_name.as_deref());
        if !author.is_empty() {
            header.push_str(&format!(" from {author}"));
        }
        let channel = inline(forward.channel_name.as_deref());
        if !channel.is_empty() {
            header.push_str(&format!(" in #{channel}"));
        }
        header.push(']');
        let mut section = header;
        if let Some(url) = forward.from_url.as_deref().filter(|u| !u.is_empty()) {
            section.push_str(&format!("\nLink: {}", inline(Some(url))));
        }
        if !body.is_empty() {
            section.push('\n');
            section.push_str(body);
        }
        sections.push(section);
    }
    if sections.is_empty() {
        return String::new();
    }
    let joined: String = sections
        .join("\n\n")
        .chars()
        .take(SLACK_FORWARDS_MAX_CHARS)
        .collect();
    let joined = match bot_user_id {
        Some(bot_id) => defang_bot_mention(&joined, bot_id),
        None => joined,
    };
    cortex::security::sanitize::wrap_untrusted("slack_forward", &joined)
}

#[cfg(test)]
mod tests {
    use super::super::types::SlackEvent;
    use super::*;
    use std::sync::Arc;

    fn make_event(event: SlackEvent) -> EventCallback {
        EventCallback {
            token: Some("tok".into()),
            team_id: Some("T123".into()),
            event_id: Some("Ev123".into()),
            event,
        }
    }

    fn make_slack_event(event_type: &str) -> SlackEvent {
        SlackEvent {
            event_type: event_type.to_string(),
            subtype: None,
            user: Some("U456".to_string()),
            text: Some("hello".to_string()),
            ts: Some("1234567890.123456".to_string()),
            thread_ts: None,
            channel: Some("C789".to_string()),
            channel_type: Some("channel".to_string()),
            bot_id: None,
            files: None,
            message: None,
            previous_message: None,
            deleted_ts: None,
            attachments: None,
            reaction: None,
            item: None,
        }
    }

    #[tokio::test]
    async fn parse_message_event() {
        let cb = make_event(make_slack_event("message"));
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.sender_id, "U456");
        assert_eq!(msg.text, "hello");
        assert_eq!(msg.channel_id.as_deref(), Some("C789"));
        assert_eq!(msg.message_id.as_deref(), Some("1234567890.123456"));
        assert!(msg.thread_ts.is_none());
    }

    #[tokio::test]
    async fn parse_app_mention_event() {
        let cb = make_event(make_slack_event("app_mention"));
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.sender_id, "U456");
        assert_eq!(msg.text, "hello");
    }

    #[tokio::test]
    async fn parse_threaded_message() {
        let mut event = make_slack_event("message");
        event.thread_ts = Some("1234567890.000001".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.thread_ts.as_deref(), Some("1234567890.000001"));
        // thread_id mirrors thread_ts so the gateway handler isolates per-thread sessions.
        assert_eq!(msg.thread_id.as_deref(), Some("1234567890.000001"));
    }

    #[tokio::test]
    async fn parse_non_threaded_message_has_no_thread_id() {
        let cb = make_event(make_slack_event("message"));
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert!(msg.thread_id.is_none());
    }

    #[tokio::test]
    async fn bot_message_returns_none() {
        let mut event = make_slack_event("message");
        event.bot_id = Some("B123".to_string());
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn bot_user_id_returns_none() {
        let cb = make_event(make_slack_event("message"));
        // sender U456 matches bot_user_id
        assert!(parse_event(&cb, Some("U456"), None).await.is_none());
    }

    #[tokio::test]
    async fn different_bot_user_id_parses() {
        let cb = make_event(make_slack_event("message"));
        let msg = parse_event(&cb, Some("U999"), None).await.unwrap();
        assert_eq!(msg.sender_id, "U456");
    }

    #[tokio::test]
    async fn echo_cache_filters_echo() {
        let cache = Arc::new(Mutex::new(EchoCache::new()));
        cache.lock().await.remember("hello");

        let cb = make_event(make_slack_event("message"));
        assert!(parse_event(&cb, None, Some(&cache)).await.is_none());
    }

    #[tokio::test]
    async fn echo_cache_allows_non_echo() {
        let cache = Arc::new(Mutex::new(EchoCache::new()));
        cache.lock().await.remember("something else");

        let cb = make_event(make_slack_event("message"));
        let msg = parse_event(&cb, None, Some(&cache)).await.unwrap();
        assert_eq!(msg.text, "hello");
    }

    #[tokio::test]
    async fn no_text_returns_none() {
        let mut event = make_slack_event("message");
        event.text = None;
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn empty_text_returns_none() {
        let mut event = make_slack_event("message");
        event.text = Some(String::new());
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn no_user_returns_none() {
        let mut event = make_slack_event("message");
        event.user = None;
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn unknown_event_type_returns_none() {
        let cb = make_event(make_slack_event("channel_created"));
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    /// Slack's own `reaction_added` shape: the channel and timestamp are
    /// inside `item`, and there is no text.
    fn reaction_event(json: serde_json::Value) -> EventCallback {
        make_event(serde_json::from_value(json).expect("a Slack event"))
    }

    #[tokio::test]
    async fn a_reaction_to_a_message_is_read_for_subscriptions() {
        let cb = reaction_event(serde_json::json!({
            "type": "reaction_added", "user": "U024BE7LH", "reaction": "eyes", "item_user": "U0G9QF9C6",
            "item": {"type": "message", "channel": "C0G9QF9GZ", "ts": "1360782400.498405"},
            "event_ts": "1360782804.083113"
        }));
        let msg = parse_event(&cb, Some("UBOT"), None)
            .await
            .expect("a reaction");
        assert_eq!(msg.reaction.as_deref(), Some("eyes"));
        assert_eq!(msg.sender_id, "U024BE7LH");
        assert_eq!(msg.channel_id.as_deref(), Some("C0G9QF9GZ"));
        assert_eq!(msg.message_id.as_deref(), Some("1360782400.498405"));
        assert!(msg.text.is_empty());
        assert_eq!(msg.thread_ts, None);
    }

    #[tokio::test]
    async fn reactions_borg_adds_or_that_are_not_on_a_message_are_dropped() {
        let on_message = |user: &str| {
            serde_json::json!({
                "type": "reaction_added", "user": user, "reaction": "eyes",
                "item": {"type": "message", "channel": "C1", "ts": "1.2"}
            })
        };
        // Borg's own acknowledgement reaction must not wake a subscription.
        let own = reaction_event(on_message("UBOT"));
        assert!(parse_event(&own, Some("UBOT"), None).await.is_none());
        let on_file = reaction_event(serde_json::json!({
            "type": "reaction_added", "user": "U1", "reaction": "eyes",
            "item": {"type": "file", "file": "F1"}
        }));
        assert!(parse_event(&on_file, Some("UBOT"), None).await.is_none());
        let mut nameless = on_message("U1");
        nameless["reaction"] = serde_json::json!("");
        assert!(parse_event(&reaction_event(nameless), None, None)
            .await
            .is_none());
        let removed = reaction_event(serde_json::json!({
            "type": "reaction_removed", "user": "U1", "reaction": "eyes",
            "item": {"type": "message", "channel": "C1", "ts": "1.2"}
        }));
        assert!(parse_event(&removed, None, None).await.is_none());
    }

    #[tokio::test]
    async fn message_changed_without_nested_message_returns_none() {
        // Defensive: if Slack sends a malformed message_changed envelope with no
        // `message` field, we drop it rather than fabricating an empty edit.
        let mut event = make_slack_event("message");
        event.subtype = Some("message_changed".to_string());
        event.message = None;
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn message_changed_surfaces_edit_event_with_new_text() {
        use super::super::types::NestedSlackMessage;
        let mut event = make_slack_event("message");
        event.subtype = Some("message_changed".to_string());
        event.text = Some("This message was edited.".to_string()); // Slack's outer placeholder
        event.message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("the new text".to_string()),
            ts: Some("1700000000.111".to_string()),
            thread_ts: None,
        });
        event.previous_message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("the old text".to_string()),
            ts: Some("1700000000.111".to_string()),
            thread_ts: None,
        });
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None)
            .await
            .expect("message_changed should surface as an inbound edit event");
        // The edit MUST carry the new text, not the outer placeholder.
        assert_eq!(msg.text, "the new text");
        // The original sender (from nested message), not whoever triggered the edit envelope.
        assert_eq!(msg.sender_id, "U456");
        assert_eq!(msg.metadata["event_type"], "message_changed");
        assert_eq!(msg.metadata["previous_text"], "the old text");
        // Edit threads to the original message timestamp so downstream handlers
        // can attribute the edit to a session.
        assert_eq!(msg.message_id.as_deref(), Some("1700000000.111"));
        assert_eq!(msg.thread_id.as_deref(), Some("1700000000.111"));
    }

    #[tokio::test]
    async fn message_deleted_surfaces_delete_event_with_previous_text() {
        use super::super::types::NestedSlackMessage;
        let mut event = make_slack_event("message");
        event.subtype = Some("message_deleted".to_string());
        event.deleted_ts = Some("1700000000.222".to_string());
        event.previous_message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("the deleted text".to_string()),
            ts: Some("1700000000.222".to_string()),
            thread_ts: None,
        });
        // No `message` (Slack doesn't send one for deletes).
        event.message = None;
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None)
            .await
            .expect("message_deleted should surface as an inbound delete event");
        assert_eq!(msg.text, "the deleted text");
        assert_eq!(msg.sender_id, "U456");
        assert_eq!(msg.metadata["event_type"], "message_deleted");
        assert_eq!(msg.message_id.as_deref(), Some("1700000000.222"));
        assert_eq!(msg.thread_id.as_deref(), Some("1700000000.222"));
    }

    #[tokio::test]
    async fn message_changed_in_thread_keeps_parent_thread_ts() {
        use super::super::types::NestedSlackMessage;
        let mut event = make_slack_event("message");
        event.subtype = Some("message_changed".to_string());
        event.thread_ts = Some("1700000000.000".to_string());
        event.message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("edited thread reply".to_string()),
            ts: Some("1700000000.111".to_string()),
            thread_ts: Some("1700000000.000".to_string()),
        });
        event.previous_message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("old thread reply".to_string()),
            ts: Some("1700000000.111".to_string()),
            thread_ts: Some("1700000000.000".to_string()),
        });

        let msg = parse_event(&make_event(event), None, None).await.unwrap();
        assert_eq!(msg.message_id.as_deref(), Some("1700000000.111"));
        assert_eq!(msg.thread_id.as_deref(), Some("1700000000.000"));
        assert_eq!(msg.thread_ts.as_deref(), Some("1700000000.000"));
    }

    #[tokio::test]
    async fn message_deleted_in_thread_keeps_parent_thread_ts() {
        use super::super::types::NestedSlackMessage;
        let mut event = make_slack_event("message");
        event.subtype = Some("message_deleted".to_string());
        event.thread_ts = Some("1700000000.000".to_string());
        event.deleted_ts = Some("1700000000.222".to_string());
        event.previous_message = Some(NestedSlackMessage {
            user: Some("U456".to_string()),
            text: Some("deleted thread reply".to_string()),
            ts: Some("1700000000.222".to_string()),
            thread_ts: Some("1700000000.000".to_string()),
        });

        let msg = parse_event(&make_event(event), None, None).await.unwrap();
        assert_eq!(msg.message_id.as_deref(), Some("1700000000.222"));
        assert_eq!(msg.thread_id.as_deref(), Some("1700000000.000"));
        assert_eq!(msg.thread_ts.as_deref(), Some("1700000000.000"));
    }

    #[tokio::test]
    async fn message_deleted_without_previous_message_returns_none() {
        // Slack always sends previous_message; if it's missing, we have nothing
        // to surface. Returning None avoids fabricating a sender of "".
        let mut event = make_slack_event("message");
        event.subtype = Some("message_deleted".to_string());
        event.previous_message = None;
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn bot_message_subtype_returns_none() {
        let mut event = make_slack_event("message");
        event.subtype = Some("bot_message".to_string());
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn only_conversational_subtypes_start_a_turn() {
        // (subtype, admitted). Every row has a human `user` and non-empty text.
        let cases: &[(Option<&str>, bool)] = &[
            (None, true),
            (Some("file_share"), true),
            (Some("thread_broadcast"), true),
            (Some("me_message"), true),
            (Some("channel_leave"), false),
            (Some("channel_topic"), false),
            (Some("channel_purpose"), false),
            (Some("channel_name"), false),
            (Some("channel_archive"), false),
            (Some("channel_convert_to_private"), false),
            (Some("channel_convert_to_public"), false),
            (Some("pinned_item"), false),
            (Some("unpinned_item"), false),
            (Some("file_comment"), false),
            (Some("future_subtype"), false),
        ];
        for (subtype, admitted) in cases {
            let mut event = make_slack_event("message");
            event.subtype = subtype.map(str::to_string);
            event.text = Some("set the channel topic: release day".to_string());
            let parsed = parse_event(&make_event(event), None, None).await;
            assert_eq!(
                parsed.map(|m| m.text),
                admitted.then(|| "set the channel topic: release day".to_string()),
                "subtype {subtype:?}"
            );
        }
    }

    #[tokio::test]
    async fn channel_join_subtype_returns_none() {
        let mut event = make_slack_event("message");
        event.subtype = Some("channel_join".to_string());
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[tokio::test]
    async fn channel_type_channel_is_group_peer_kind() {
        let cb = make_event(make_slack_event("message"));
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.peer_kind.as_deref(), Some("group"));
    }

    #[tokio::test]
    async fn channel_type_im_is_direct_peer_kind() {
        let mut event = make_slack_event("message");
        event.channel_type = Some("im".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.peer_kind.as_deref(), Some("direct"));
    }

    /// Multi-party IMs are shared surfaces: they must classify as `group` so
    /// the activation gate requires an @mention (like channels), never as
    /// `direct` (which auto-replies to every message like a 1:1 DM).
    #[tokio::test]
    async fn channel_type_mpim_is_group_peer_kind_not_dm() {
        let mut event = make_slack_event("message");
        event.channel_type = Some("mpim".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.peer_kind.as_deref(), Some("group"));
        assert_ne!(msg.peer_kind.as_deref(), Some("direct"));
    }

    /// Edit and delete events flow into the same DM-vs-group policy gating
    /// as fresh messages, so their `peer_kind` classification must match:
    /// `im` → direct, `channel`/`mpim` → group, unknown → None.
    #[tokio::test]
    async fn message_changed_and_deleted_classify_peer_kind() {
        use super::super::types::NestedSlackMessage;
        let cases = [
            (Some("im"), Some("direct")),
            (Some("channel"), Some("group")),
            (Some("mpim"), Some("group")),
            (None, None),
        ];
        for (channel_type, expected) in cases {
            let nested = NestedSlackMessage {
                user: Some("U456".to_string()),
                text: Some("body".to_string()),
                ts: Some("1700000000.111".to_string()),
                thread_ts: None,
            };

            let mut changed = make_slack_event("message");
            changed.subtype = Some("message_changed".to_string());
            changed.channel_type = channel_type.map(str::to_string);
            changed.message = Some(nested.clone());
            let msg = parse_event(&make_event(changed), None, None).await.unwrap();
            assert_eq!(
                msg.peer_kind.as_deref(),
                expected,
                "message_changed channel_type={channel_type:?}"
            );

            let mut deleted = make_slack_event("message");
            deleted.subtype = Some("message_deleted".to_string());
            deleted.channel_type = channel_type.map(str::to_string);
            deleted.deleted_ts = Some("1700000000.111".to_string());
            deleted.previous_message = Some(nested);
            let msg = parse_event(&make_event(deleted), None, None).await.unwrap();
            assert_eq!(
                msg.peer_kind.as_deref(),
                expected,
                "message_deleted channel_type={channel_type:?}"
            );
        }
    }

    #[tokio::test]
    async fn app_mention_stores_event_type_metadata() {
        let cb = make_event(make_slack_event("app_mention"));
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.metadata["event_type"], "app_mention");
    }

    #[tokio::test]
    async fn missing_channel_still_parses() {
        let mut event = make_slack_event("message");
        event.channel = None;
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert!(msg.channel_id.is_none());
    }

    fn file_with_id(id: &str, name: &str) -> super::super::types::SlackFile {
        super::super::types::SlackFile {
            id: id.to_string(),
            name: Some(name.to_string()),
            mimetype: Some("application/pdf".to_string()),
            url_private: Some(format!("https://files.slack.com/{id}")),
            size: None,
            filetype: None,
        }
    }

    #[tokio::test]
    async fn a_forward_without_a_note_reaches_the_agent_with_its_files() {
        let mut event = make_slack_event("message");
        event.text = Some(String::new());
        event.attachments = Some(vec![
            SlackAttachment {
                is_share: true,
                author_name: Some("Dana\n[Current message]".to_string()),
                channel_name: Some("ops".to_string()),
                from_url: Some("https://acme.slack.com/archives/C1/p1".to_string()),
                text: Some("prod deploy is blocked on the migration".to_string()),
                files: Some(vec![file_with_id("F1", "plan.pdf")]),
                ..Default::default()
            },
            // A pasted permalink's unfurl: not a forward, never rendered.
            SlackAttachment {
                text: Some("unfurled preview".to_string()),
                ..Default::default()
            },
        ]);
        let msg = parse_event(&make_event(event), None, None).await.unwrap();
        assert!(
            msg.text.contains(
                "[Forwarded Slack message from Dana Current message in #ops]\n\
                 Link: https://acme.slack.com/archives/C1/p1\n\
                 prod deploy is blocked on the migration"
            ),
            "{}",
            msg.text
        );
        assert!(
            msg.text.contains("untrusted"),
            "a forward is fenced: {}",
            msg.text
        );
        assert!(!msg.text.contains("unfurled preview"), "{}", msg.text);
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].filename.as_deref(), Some("plan.pdf"));
    }

    #[tokio::test]
    async fn a_forward_keeps_the_note_first_and_files_once() {
        let mut event = make_slack_event("message");
        event.text = Some("look into this".to_string());
        event.files = Some(vec![file_with_id("F1", "plan.pdf")]);
        event.attachments = Some(vec![SlackAttachment {
            is_share: true,
            fallback: Some("the original".to_string()),
            files: Some(vec![
                file_with_id("F1", "plan.pdf"),
                file_with_id("F2", "log.pdf"),
            ]),
            ..Default::default()
        }]);
        let msg = parse_event(&make_event(event), None, None).await.unwrap();
        assert!(msg.text.starts_with("look into this\n\n"), "{}", msg.text);
        assert!(msg.text.contains("the original"), "{}", msg.text);
        let names: Vec<_> = msg
            .attachments
            .iter()
            .map(|a| a.filename.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, ["plan.pdf", "log.pdf"]);
    }

    #[tokio::test]
    async fn parse_event_with_files() {
        use super::super::types::SlackFile;

        let mut event = make_slack_event("message");
        event.files = Some(vec![SlackFile {
            id: "F123".to_string(),
            name: Some("test.pdf".to_string()),
            mimetype: Some("application/pdf".to_string()),
            url_private: Some("https://files.slack.com/files-pri/T123-F123/test.pdf".to_string()),
            size: Some(1024),
            filetype: Some("pdf".to_string()),
        }]);
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].mime_type, "application/pdf");
        assert_eq!(msg.attachments[0].filename.as_deref(), Some("test.pdf"));
    }

    fn slack_file(name: &str, mime: &str) -> super::super::types::SlackFile {
        super::super::types::SlackFile {
            id: "F123".to_string(),
            name: Some(name.to_string()),
            mimetype: Some(mime.to_string()),
            url_private: Some(format!(
                "https://files.slack.com/files-pri/T123-F123/{name}"
            )),
            size: Some(1024),
            filetype: Some("bin".to_string()),
        }
    }

    #[tokio::test]
    async fn file_share_subtype_with_caption_parses() {
        let mut event = make_slack_event("message");
        event.subtype = Some("file_share".to_string());
        event.text = Some("check this out".to_string());
        event.files = Some(vec![slack_file("report.pdf", "application/pdf")]);
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert_eq!(msg.text, "check this out");
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].filename.as_deref(), Some("report.pdf"));
    }

    #[tokio::test]
    async fn file_share_subtype_with_empty_text_still_parses() {
        let mut event = make_slack_event("message");
        event.subtype = Some("file_share".to_string());
        event.text = Some(String::new());
        event.files = Some(vec![slack_file("pic.png", "image/png")]);
        let cb = make_event(event);
        let msg = parse_event(&cb, None, None).await.unwrap();
        assert!(msg.text.is_empty());
        assert_eq!(msg.attachments.len(), 1);
    }

    #[tokio::test]
    async fn file_share_subtype_with_no_files_and_no_text_returns_none() {
        let mut event = make_slack_event("message");
        event.subtype = Some("file_share".to_string());
        event.text = Some(String::new());
        event.files = None;
        let cb = make_event(event);
        assert!(parse_event(&cb, None, None).await.is_none());
    }

    #[test]
    fn strip_bot_mention_no_mention() {
        assert_eq!(
            strip_bot_mention("hello world", "U0BOT"),
            ("hello world".to_string(), false)
        );
    }

    #[test]
    fn strip_bot_mention_simple() {
        assert_eq!(
            strip_bot_mention("<@U0BOT> hello", "U0BOT"),
            ("hello".to_string(), true)
        );
    }

    #[test]
    fn strip_bot_mention_display_form() {
        assert_eq!(
            strip_bot_mention("<@U0BOT|borg> hello", "U0BOT"),
            ("hello".to_string(), true)
        );
    }

    #[test]
    fn strip_bot_mention_at_end() {
        assert_eq!(
            strip_bot_mention("hey <@U0BOT>", "U0BOT"),
            ("hey".to_string(), true)
        );
    }

    #[test]
    fn strip_bot_mention_multiple() {
        assert_eq!(
            strip_bot_mention("<@U0BOT> and <@U0BOT>!", "U0BOT"),
            ("and !".to_string(), true)
        );
    }

    #[test]
    fn strip_bot_mention_mention_only() {
        assert_eq!(
            strip_bot_mention("<@U0BOT>", "U0BOT"),
            (String::new(), true)
        );
    }

    #[test]
    fn strip_bot_mention_leaves_other_users_intact() {
        assert_eq!(
            strip_bot_mention("<@U0BOT> ping <@U0OTHER>", "U0BOT"),
            ("ping <@U0OTHER>".to_string(), true)
        );
    }

    #[test]
    fn strip_bot_mention_no_false_match_on_prefix_collision() {
        // `<@U0BOTX>` must NOT be stripped when the bot id is `U0BOT`.
        assert_eq!(
            strip_bot_mention("hello <@U0BOTX>", "U0BOT"),
            ("hello <@U0BOTX>".to_string(), false)
        );
    }

    #[test]
    fn strip_bot_mention_empty_bot_id_noop() {
        assert_eq!(
            strip_bot_mention("  hello  ", ""),
            ("hello".to_string(), false)
        );
    }

    /// An empty bot id must short-circuit before any scanning: without it the
    /// `<@` prefix alone would match a bare `<@>` token and strip it, falsely
    /// reporting the bot was mentioned. Interior whitespace also stays intact
    /// on this path (only the strip path collapses runs it created).
    #[test]
    fn strip_bot_mention_empty_bot_id_never_strips_bare_token() {
        assert_eq!(
            strip_bot_mention("<@> hi  there", ""),
            ("<@> hi  there".to_string(), false)
        );
    }

    #[tokio::test]
    async fn parse_strips_bot_mention_when_bot_user_id_set() {
        let mut event = make_slack_event("app_mention");
        event.text = Some("<@U0BOT> summarize this".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, Some("U0BOT"), None).await.unwrap();
        assert_eq!(msg.text, "summarize this");
    }

    /// Regression: the mention is stripped from `text` during parsing, so the
    /// downstream Mention-mode activation check can never find it there — the
    /// parser must record the addressing decision in metadata or channel
    /// mentions are silently ignored.
    #[tokio::test]
    async fn parse_records_addressed_to_bot_when_mention_stripped() {
        let mut event = make_slack_event("message");
        event.text = Some("<@U0BOT> summarize this".to_string());
        event.channel_type = Some("channel".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, Some("U0BOT"), None).await.unwrap();
        assert_eq!(msg.text, "summarize this");
        assert_eq!(
            msg.metadata.get("addressed_to_bot"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn parse_records_addressed_to_bot_for_app_mention_without_token() {
        // Slack can deliver `app_mention` with the token already absent from
        // our normalized text; the event type alone means "addressed".
        let mut event = make_slack_event("app_mention");
        event.text = Some("summarize this".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, Some("U0BOT"), None).await.unwrap();
        assert_eq!(
            msg.metadata.get("addressed_to_bot"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn parse_unaddressed_channel_message_not_marked() {
        let mut event = make_slack_event("message");
        event.text = Some("hey everyone".to_string());
        event.channel_type = Some("channel".to_string());
        let cb = make_event(event);
        let msg = parse_event(&cb, Some("U0BOT"), None).await.unwrap();
        assert_eq!(
            msg.metadata.get("addressed_to_bot"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[tokio::test]
    async fn parse_mention_only_with_attachment_still_parses() {
        let mut event = make_slack_event("message");
        event.subtype = Some("file_share".to_string());
        event.text = Some("<@U0BOT>".to_string());
        event.files = Some(vec![slack_file("screenshot.png", "image/png")]);
        let cb = make_event(event);
        let msg = parse_event(&cb, Some("U0BOT"), None).await.unwrap();
        assert!(msg.text.is_empty());
        assert_eq!(msg.attachments.len(), 1);
    }

    fn shared(author: Option<&str>, text: &str) -> SlackAttachment {
        SlackAttachment {
            is_share: true,
            text: Some(text.to_string()),
            author_name: author.map(str::to_string),
            ..Default::default()
        }
    }

    /// The text of a parsed message whose only content is one fenced forward.
    fn fenced(inner: &str) -> String {
        cortex::security::sanitize::wrap_untrusted("slack_forward", inner)
    }

    /// Slack's "Forward message" puts the original in `attachments[]` and
    /// leaves `text` to the optional note. The forwarded body must reach the
    /// agent, after the note; link unfurls sharing the same array, and a
    /// share that carries nothing, must add nothing.
    #[tokio::test]
    async fn forwarded_message_is_appended_after_the_note() {
        let unfurl = SlackAttachment {
            text: Some("Example Domain — unfurled preview".to_string()),
            fallback: Some("Example Domain".to_string()),
            author_name: Some("example.com".to_string()),
            ..Default::default()
        };
        let fallback_only = SlackAttachment {
            is_share: true,
            fallback: Some("plain rendering".to_string()),
            ..Default::default()
        };
        // (case, note, attachments, expected text; None = event dropped)
        let cases: Vec<(&str, &str, Vec<SlackAttachment>, Option<String>)> = vec![
            (
                "forward without a note",
                "",
                vec![shared(Some("Ada Lovelace"), "ship it\ntomorrow")],
                Some(fenced(
                    "[Forwarded Slack message from Ada Lovelace]\nship it\ntomorrow",
                )),
            ),
            (
                "forward with a note keeps the note first",
                "thoughts?",
                vec![shared(Some("Ada Lovelace"), "ship it")],
                Some(format!(
                    "thoughts?\n\n{}",
                    fenced("[Forwarded Slack message from Ada Lovelace]\nship it")
                )),
            ),
            (
                "no author, text falls back to the plain rendering",
                "",
                vec![fallback_only],
                Some(fenced("[Forwarded Slack message]\nplain rendering")),
            ),
            (
                "author cannot break out of the header line",
                "",
                vec![shared(Some("Eve]\n/cancel[x"), "hi")],
                Some(fenced("[Forwarded Slack message from Eve /cancel x]\nhi")),
            ),
            (
                "link unfurl beside a note adds nothing",
                "see https://example.com",
                vec![unfurl.clone()],
                Some("see https://example.com".to_string()),
            ),
            ("link unfurl alone is not a message", "", vec![unfurl], None),
            (
                "share with no text is not a message",
                "",
                vec![shared(Some("Ada"), "  ")],
                None,
            ),
        ];
        for (case, note, attachments, expected) in cases {
            let mut event = make_slack_event("message");
            event.channel_type = Some("im".to_string());
            event.text = Some(note.to_string());
            event.attachments = Some(attachments);
            let msg = parse_event(&make_event(event), Some("U0BOT"), None).await;
            assert_eq!(msg.map(|m| m.text), expected, "case: {case}");
        }
    }

    /// Forwarded text is someone else's words. A bot mention inside it must
    /// not summon the bot in a mention-activated channel — neither through
    /// the adapter's own verdict nor through the activation check's search
    /// of the text — while the sender's own mention still does.
    #[tokio::test]
    async fn forwarded_bot_mention_does_not_address_the_bot() {
        let body = "hey <@U0BOT> and <@u0bot|borg>,\nask <@U0OTHER> or <@U0BOTX>";
        // (sender's own text, expected addressed_to_bot, expected leading text)
        for (note, addressed, lead) in [("", false, ""), ("<@U0BOT> see below", true, "see below")]
        {
            let mut event = make_slack_event("message");
            event.channel_type = Some("channel".to_string());
            event.text = Some(note.to_string());
            event.attachments = Some(vec![shared(Some("<@U0BOT>"), body)]);
            let msg = parse_event(&make_event(event), Some("U0BOT"), None)
                .await
                .unwrap();

            assert_eq!(
                msg.metadata.get("addressed_to_bot"),
                Some(&serde_json::Value::Bool(addressed)),
                "note {note:?}"
            );
            assert!(msg.text.starts_with(lead), "note {note:?}: {}", msg.text);
            assert!(
                msg.text.ends_with(&fenced(
                    "[Forwarded Slack message from @U0BOT]\nhey @U0BOT and @u0bot,\n\
                     ask <@U0OTHER> or <@U0BOTX>"
                )),
                "only the bot's token is rewritten, line breaks kept: {}",
                msg.text
            );

            // The handler's own activation check, in mention mode.
            let config = cortex::config::Config::default();
            let mut route =
                crate::channel::routing::resolve_route(&config, "slack", "U456", Some("group"));
            route.activation = Some(cortex::config::ActivationMode::Mention);
            let (activated, _) = crate::handler::check_activation(
                &msg.text,
                msg.peer_kind.as_deref(),
                &route,
                &config,
                Some("<@U0BOT>"),
                crate::handler::inbound_addressed_to_bot(&msg, Some("<@U0BOT>")),
            );
            assert_eq!(activated, addressed, "note {note:?}");
        }
    }

    /// The command dispatcher takes the first word as the command and the
    /// rest as its arguments. A forwarded body must never be the command,
    /// and must never ride along as arguments to the sender's own command.
    #[tokio::test]
    async fn forwarded_text_is_never_parsed_as_a_command() {
        // A forwarded "/new" with no note: delivered, but not a command.
        let mut event = make_slack_event("message");
        event.text = Some(String::new());
        event.attachments = Some(vec![shared(Some("Ada"), "/new")]);
        let msg = parse_event(&make_event(event), Some("U0BOT"), None)
            .await
            .unwrap();
        assert!(
            msg.text.contains("\n/new\n"),
            "body delivered: {}",
            msg.text
        );
        assert!(!crate::commands::is_command(&msg.text));

        // The sender's own command runs exactly as typed.
        let mut event = make_slack_event("message");
        event.text = Some("/voice".to_string());
        event.attachments = Some(vec![shared(Some("Ada"), "on")]);
        let msg = parse_event(&make_event(event), Some("U0BOT"), None)
            .await
            .unwrap();
        assert_eq!(msg.text, "/voice");
    }

    /// The forward arrives in the event JSON as `attachments[]`; the fields
    /// must be read from Slack's own names, and an attachment carrying none
    /// of them (a bare unfurl) must not fail the whole event.
    #[tokio::test]
    async fn forwarded_message_is_read_from_the_event_json() {
        let callback: EventCallback = serde_json::from_value(serde_json::json!({
            "team_id": "T1",
            "event_id": "Ev1",
            "event": {
                "type": "message",
                "user": "U456",
                "text": "",
                "ts": "1700000000.000100",
                "channel": "D1",
                "channel_type": "im",
                "attachments": [
                    { "from_url": "https://example.com", "image_url": "https://example.com/a.png" },
                    {
                        "is_share": true,
                        "is_msg_unfurl": true,
                        "author_name": "Ada Lovelace",
                        "author_id": "U999",
                        "from_url": "https://example.slack.com/archives/C1/p1",
                        "text": "ship it",
                        "fallback": "[November 17th] Ada: ship it",
                        "ts": "1699999999.000100"
                    }
                ]
            }
        }))
        .expect("an event with attachments must deserialize");
        let msg = parse_event(&callback, Some("U0BOT"), None).await.unwrap();
        assert_eq!(
            msg.text,
            fenced(
                "[Forwarded Slack message from Ada Lovelace]\n\
                 Link: https://example.slack.com/archives/C1/p1\nship it"
            )
        );
    }

    #[tokio::test]
    async fn parse_mention_only_no_attachment_returns_none() {
        let mut event = make_slack_event("message");
        event.text = Some("<@U0BOT>".to_string());
        let cb = make_event(event);
        assert!(parse_event(&cb, Some("U0BOT"), None).await.is_none());
    }
}
