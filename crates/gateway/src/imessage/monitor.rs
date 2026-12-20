use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::constants::{PEER_KIND_DIRECT, PEER_KIND_GROUP};
use cortex::config::Config;
use sandbox::paths::expand_tilde;

use super::echo_cache::EchoCache;
use super::reflection_guard;
use super::sanitize::sanitize_outbound;
use super::self_chat_cache::SelfChatCache;
use super::send::send_imessage;
use super::types::{
    normalize_handle, AttachmentMeta, IMessagePayload, InboundDecision, ReplyContext,
};
use crate::channel::registry::RegisteredChannel;
use crate::handler::{self, InboundAttachment, InboundMessage};
use crate::message_processing::voice;

const DEFAULT_POLL_INTERVAL_MS: u64 = 2000;
const STATE_FILE: &str = "state.json";
/// Max attachment file size we will base64-encode and forward to the agent.
/// Larger files surface as a placeholder text note instead of binary payload.
const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
/// Attribution used when the quoted parent is the assistant's own message.
const OWN_MESSAGE_ATTRIBUTION: &str = "your earlier message";

/// Start the iMessage monitor loop in a background task.
///
/// The returned handle is detached from the caller's lifetime — a panic in
/// the loop is not observable through it. Supervised callers want
/// [`run_monitor`] instead, whose future *is* the monitor.
pub fn spawn_monitor(config: Config, shutdown: CancellationToken) -> Result<JoinHandle<()>> {
    let data_dir = Config::data_dir()?;
    let channel_dir = data_dir.join("channels/imessage");

    let handle = tokio::spawn(async move {
        if let Err(e) = monitor_loop(config, channel_dir, shutdown).await {
            tracing::warn!("iMessage monitor exited with error: {e}");
        }
    });

    Ok(handle)
}

/// Run the iMessage monitor loop to completion in the caller's task.
///
/// Unlike [`spawn_monitor`], this future resolves only when the monitor
/// stops, so a supervisor awaiting it observes errors, panics, and
/// cancellation and can restart accordingly. `spawn_monitor` returns as soon
/// as the task is spawned, which reads to a supervisor as an immediate clean
/// exit — it would stop supervising within milliseconds of boot and leave the
/// real monitor running unwatched.
pub async fn run_monitor(config: Config, shutdown: CancellationToken) -> Result<()> {
    let data_dir = Config::data_dir()?;
    let channel_dir = data_dir.join("channels/imessage");
    monitor_loop(config, channel_dir, shutdown).await
}

async fn monitor_loop(
    config: Config,
    channel_dir: PathBuf,
    shutdown: CancellationToken,
) -> Result<()> {
    let db_path = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("no home directory"))?
        .join("Library/Messages/chat.db");

    if !db_path.exists() {
        anyhow::bail!("chat.db not found at {}", db_path.display());
    }

    let db_path_str = db_path.to_string_lossy().into_owned();

    let state_path = channel_dir.join(STATE_FILE);
    let mut last_rowid = load_last_rowid(&state_path).await;

    // If no state, initialize to current max ROWID (only process future messages)
    if last_rowid == 0 {
        let conn = open_chatdb(&db_path_str).await?;
        let mut rows = conn.query("SELECT MAX(ROWID) FROM message", ()).await?;
        last_rowid = match rows.next().await? {
            Some(row) => row.get::<Option<i64>>(0)?.unwrap_or(0),
            None => 0,
        };
        save_last_rowid(&state_path, last_rowid).await;
    }

    let poll_interval = Duration::from_millis(DEFAULT_POLL_INTERVAL_MS);
    let mut echo_cache = EchoCache::new();
    let mut self_chat_cache = SelfChatCache::new();

    let manifest_path = channel_dir.join("channel.toml");
    let manifest = crate::manifest::ChannelManifest::load_async(&manifest_path)
        .await
        .context("Failed to load imessage channel.toml")?;
    let registered_channel = RegisteredChannel {
        manifest,
        dir: channel_dir.clone(),
    };

    info!(
        "iMessage monitor started (last_rowid={last_rowid}, poll={}ms)",
        poll_interval.as_millis()
    );

    let mut interval = tokio::time::interval(poll_interval);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("iMessage monitor shutting down");
                break;
            }
            _ = interval.tick() => {
                match poll_new_messages(&db_path_str, last_rowid).await {
                    Ok(messages) => {
                        for payload in messages {
                            let rowid = payload.rowid;
                            let is_group = payload.is_group;
                            let attachments_meta = payload.attachments.clone();
                            let decision = evaluate_message(
                                &payload,
                                &mut echo_cache,
                                &mut self_chat_cache,
                                config.gateway.imessage_group_allowlist.as_deref(),
                            );

                            match decision {
                                InboundDecision::Dispatch { sender_id, text, channel_id } => {
                                    info!("iMessage from {sender_id}: {}", log_preview(&text));

                                    // Reading + base64-encoding attachments can take tens of ms
                                    // for a 10 MB image; offload to the blocking pool so the
                                    // gateway dispatch task doesn't stall the tokio reactor.
                                    let attachments = tokio::task::spawn_blocking(move || {
                                        load_attachments(&attachments_meta)
                                    })
                                    .await
                                    .unwrap_or_else(|e| {
                                        warn!("attachment load task panicked: {e}");
                                        Vec::new()
                                    });

                                    // Inbound voice transcription — parity with Telegram
                                    // (gateway/telegram/mod.rs:72-115). iMessage voice
                                    // memos arrive as .caf/.m4a attachments on disk;
                                    // run them through the STT pipeline before the
                                    // agent sees the turn.
                                    let mut text = text;
                                    if let Some(transcriber) =
                                        cortex::media::understanding::AudioTranscriber::from_config(
                                            &config,
                                        )
                                    {
                                        for att in &attachments {
                                            if !att.mime_type.starts_with("audio/") {
                                                continue;
                                            }
                                            // `att.data` is base64 by the time load_attachments
                                            // is done — decode back to bytes for the STT call.
                                            use base64::Engine;
                                            let Ok(bytes) =
                                                base64::engine::general_purpose::STANDARD
                                                    .decode(&att.data)
                                            else {
                                                continue;
                                            };
                                            let filename = att
                                                .filename
                                                .clone()
                                                .unwrap_or_else(|| "imessage-voice.audio".to_string());
                                            if let Some(transcript) = voice::transcribe_or_warn(
                                                &transcriber,
                                                &bytes,
                                                &att.mime_type,
                                                &filename,
                                                "iMessage",
                                            )
                                            .await
                                            {
                                                voice::append_voice_transcripts(
                                                    &mut text,
                                                    &[transcript],
                                                );
                                            }
                                        }
                                    }

                                    let inbound = InboundMessage {
                                        sender_id: sender_id.clone(),
                                        text,
                                        channel_id: Some(channel_id),
                                        thread_id: None,
                                        message_id: None,
                                        thread_ts: None,
                                        attachments,
                                        reaction: None,
                                        metadata: serde_json::Value::Null,
                                        peer_kind: Some(if is_group {
                                            PEER_KIND_GROUP.to_string()
                                        } else {
                                            PEER_KIND_DIRECT.to_string()
                                        }),
                                    };

                                    match handler::handle_polled_message(
                                        &registered_channel,
                                        inbound,
                                        &config,
                                        None,
                                    ).await {
                                        Ok(response) => {
                                            let sanitized = sanitize_outbound(&response);
                                            if !sanitized.is_empty() && sanitized != "(no response)" {
                                                // Detect service from chat identifier
                                                let service = payload.chat_identifier
                                                    .as_deref()
                                                    .and_then(|ci| {
                                                        if ci.starts_with("SMS") { Some("SMS") } else { None }
                                                    })
                                                    .unwrap_or("iMessage");

                                                if let Err(e) = send_imessage(&sender_id, &sanitized, service).await {
                                                    warn!("Failed to send iMessage reply: {e}");
                                                } else {
                                                    echo_cache.remember(&sanitized, None);
                                                }
                                            }
                                        }
                                        Err(e) => warn!("Failed to process iMessage: {e}"),
                                    }
                                }
                                InboundDecision::Drop { reason } => {
                                    debug!("Dropped iMessage rowid={rowid}: {reason}");
                                }
                            }

                            if rowid > last_rowid {
                                last_rowid = rowid;
                                save_last_rowid(&state_path, last_rowid).await;
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Failed to poll chat.db: {e}");
                    }
                }
            }
        }
    }

    Ok(())
}

/// How much of an inbound message the log line shows.
const LOG_PREVIEW_BYTES: usize = 50;

/// The start of `text` for a log line, cut between characters: a message is
/// rarely ASCII, and a cut inside an emoji would panic the monitor loop.
fn log_preview(text: &str) -> &str {
    &text[..cortex::util::truncate::floor_char_boundary(text, LOG_PREVIEW_BYTES)]
}

/// Evaluate a message through all decision gates.
fn evaluate_message(
    payload: &IMessagePayload,
    echo_cache: &mut EchoCache,
    self_chat_cache: &mut SelfChatCache,
    group_allowlist: Option<&[String]>,
) -> InboundDecision {
    let body = match payload_body_text(payload) {
        Some(text) => text,
        None => {
            return InboundDecision::Drop {
                reason: "empty text".to_string(),
            }
        }
    };

    let chat_id = payload
        .chat_identifier
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    // Gate 0: group allowlist (groups only — DMs always pass).
    if payload.is_group {
        if let Some(allowed) = group_allowlist {
            let guid_match = payload
                .chat_guid
                .as_deref()
                .is_some_and(|g| allowed.iter().any(|a| a == g));
            let id_match = allowed.iter().any(|a| a == &chat_id);
            if !guid_match && !id_match {
                return InboundDecision::Drop {
                    reason: format!("group not in allowlist: {chat_id}"),
                };
            }
        }
    }

    // Gate 1: is_from_me — record in self-chat cache, then drop
    if payload.is_from_me {
        self_chat_cache.remember(&body, &chat_id);
        return InboundDecision::Drop {
            reason: "is_from_me".to_string(),
        };
    }

    // Gate 2: echo detection — did we recently send this exact text?
    if echo_cache.is_echo(&body, None) {
        return InboundDecision::Drop {
            reason: "echo of sent message".to_string(),
        };
    }

    // Gate 3: self-chat reflection — was this recently sent by us in the same chat?
    if self_chat_cache.is_self_echo(&body, &chat_id) {
        return InboundDecision::Drop {
            reason: "self-chat reflection".to_string(),
        };
    }

    // Gate 4: reflection guard — contains internal markers?
    if let Some(marker) = reflection_guard::detect_reflected_content(&body) {
        return InboundDecision::Drop {
            reason: format!("reflected content: {marker}"),
        };
    }

    // Determine sender (normalized) and prepend reply context if present.
    let sender_id = payload
        .sender
        .as_deref()
        .map(normalize_handle)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dispatched_text = match &payload.reply_to {
        Some(reply) => format_reply_quote(reply, &body),
        None => body,
    };

    InboundDecision::Dispatch {
        sender_id,
        text: dispatched_text,
        channel_id: chat_id,
    }
}

fn payload_body_text(payload: &IMessagePayload) -> Option<String> {
    match &payload.text {
        Some(text) if !text.trim().is_empty() => Some(text.trim().to_string()),
        _ if !payload.attachments.is_empty() => {
            Some(attachment_placeholder(payload.attachments.len()))
        }
        _ => None,
    }
}

fn attachment_placeholder(attachment_count: usize) -> String {
    if attachment_count == 1 {
        "[Attachment]".to_string()
    } else {
        "[Attachments]".to_string()
    }
}

/// Render a reply context as a quoted prefix, mirroring how chat UIs display
/// inline replies. Keeps the parent visible to the agent so it can answer with
/// context even though iMessage's outbound API can't link to the parent.
fn format_reply_quote(reply: &ReplyContext, body: &str) -> String {
    // An own bubble must never be attributed to the handle on its row: for a
    // 1:1 send chat.db stores the *recipient's* handle there, so the quote
    // would read as if the user were replying to themselves.
    let attribution = if reply.from_self {
        OWN_MESSAGE_ATTRIBUTION.to_string()
    } else {
        reply
            .sender
            .as_deref()
            .map(normalize_handle)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "an unknown sender".to_string())
    };
    // Prefix every line of the parent so multi-line quotes render correctly.
    let quoted: String = reply
        .text
        .lines()
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("In reply to {attribution}:\n{quoted}\n\n{body}")
}

/// Read each on-disk attachment, base64-encode, and convert to InboundAttachment.
/// Files larger than `MAX_ATTACHMENT_BYTES` or unreadable paths are skipped with
/// a warning rather than failing the whole message.
fn load_attachments(metas: &[AttachmentMeta]) -> Vec<InboundAttachment> {
    let mut out = Vec::with_capacity(metas.len());
    for meta in metas {
        let path = expand_tilde(&meta.path);
        let bytes = match std::fs::metadata(&path) {
            Ok(m) if m.len() > MAX_ATTACHMENT_BYTES => {
                warn!(
                    "Skipping iMessage attachment {} ({} bytes > {} limit)",
                    path.display(),
                    m.len(),
                    MAX_ATTACHMENT_BYTES
                );
                continue;
            }
            Ok(_) => match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    warn!("Failed to read iMessage attachment {}: {e}", path.display());
                    continue;
                }
            },
            Err(e) => {
                warn!("iMessage attachment unavailable {}: {e}", path.display());
                continue;
            }
        };
        let mime = meta
            .mime_type
            .clone()
            .unwrap_or_else(|| crate::constants::DEFAULT_ATTACHMENT_MIME.to_string());
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        out.push(InboundAttachment {
            mime_type: mime,
            data,
            filename: meta.filename.clone(),
        });
    }
    out
}

async fn poll_new_messages(db_path: &str, last_rowid: i64) -> Result<Vec<IMessagePayload>> {
    let conn = open_chatdb(db_path).await?;
    poll_new_messages_with_conn(&conn, last_rowid).await
}

/// Same as `poll_new_messages` but uses a caller-supplied connection. Split
/// out so tests can drive the SQL against an in-memory fixture chat.db.
async fn poll_new_messages_with_conn(
    conn: &libsql::Connection,
    last_rowid: i64,
) -> Result<Vec<IMessagePayload>> {
    let mut rows = conn
        .query(
            "SELECT m.ROWID, m.text, m.date, h.id, m.is_from_me, m.cache_roomnames, \
         c.chat_identifier, c.guid, m.thread_originator_guid, \
         parent.text AS reply_text, ph.id AS reply_sender, \
         parent.is_from_me AS reply_from_me, m.attributedBody, \
         parent.attributedBody AS reply_body \
         FROM message m \
         LEFT JOIN handle h ON m.handle_id = h.ROWID \
         LEFT JOIN chat_message_join cmj ON cmj.message_id = m.ROWID \
         LEFT JOIN chat c ON c.ROWID = cmj.chat_id \
         LEFT JOIN message parent ON parent.guid = m.thread_originator_guid \
         LEFT JOIN handle ph ON parent.handle_id = ph.ROWID \
         WHERE m.ROWID > ?1 \
           AND COALESCE(m.associated_message_type, 0) = 0 \
           AND (m.text IS NOT NULL OR m.attributedBody IS NOT NULL \
           OR EXISTS (\
             SELECT 1 FROM message_attachment_join maj WHERE maj.message_id = m.ROWID\
         )) \
         ORDER BY m.ROWID ASC \
         LIMIT 50",
            libsql::params!(last_rowid),
        )
        .await?;

    let mut messages = Vec::new();
    while let Some(row) = rows.next().await? {
        let parse = || -> Result<IMessagePayload> {
            let cache_roomnames: Option<String> = row.get::<Option<String>>(5)?;
            let is_group = cache_roomnames.as_deref().is_some_and(|r| !r.is_empty());
            let reply_text: Option<String> = row.get::<Option<String>>(9)?;
            let reply_sender: Option<String> = row.get::<Option<String>>(10)?;
            let reply_from_me = row.get::<Option<i64>>(11)?.unwrap_or(0) != 0;
            let body_blob: Option<Vec<u8>> = row.get::<Option<Vec<u8>>>(12)?;
            let reply_body_blob: Option<Vec<u8>> = row.get::<Option<Vec<u8>>>(13)?;
            let reply_to =
                text_or_attributed_body(reply_text, reply_body_blob.as_deref()).map(|t| {
                    ReplyContext {
                        text: t,
                        sender: reply_sender,
                        from_self: reply_from_me,
                    }
                });
            Ok(IMessagePayload {
                rowid: row.get::<i64>(0)?,
                text: text_or_attributed_body(row.get::<Option<String>>(1)?, body_blob.as_deref()),
                sender: row.get::<Option<String>>(3)?,
                is_from_me: row.get::<i32>(4)? != 0,
                chat_identifier: row.get::<Option<String>>(6)?,
                chat_guid: row.get::<Option<String>>(7)?,
                is_group,
                reply_to,
                attachments: Vec::new(),
            })
        };
        match parse() {
            Ok(mut msg) => {
                msg.attachments = load_attachment_meta(conn, msg.rowid).await;
                messages.push(msg);
            }
            Err(e) => warn!("Failed to parse message row: {e}"),
        }
    }

    Ok(messages)
}

/// Prefer the plain `text` column; when it is NULL or blank (recent macOS
/// stores some bodies only in `attributedBody`), decode the archived string.
fn text_or_attributed_body(text: Option<String>, blob: Option<&[u8]>) -> Option<String> {
    match text {
        Some(t) if !t.trim().is_empty() => Some(t),
        _ => blob.and_then(decode_attributed_body),
    }
}

/// Extract the plain string from a `message.attributedBody` typedstream.
///
/// The archive is an `NSAttributedString`; its backing string is the first
/// `NSString` object, serialized as the class name, a short type signature
/// ending in `+`, a length (one byte, or `0x81` + u16 LE / `0x82` + u32 LE
/// for longer bodies), then the UTF-8 bytes. Only that payload is read —
/// attribute runs after it are ignored. Returns `None` for anything that
/// does not match this shape so a malformed blob never fabricates text.
fn decode_attributed_body(blob: &[u8]) -> Option<String> {
    const CLASS: &[u8] = b"NSString";
    const MARKER_WINDOW: usize = 16;
    let class_at = blob.windows(CLASS.len()).position(|w| w == CLASS)?;
    let after_class = class_at + CLASS.len();
    let window_end = blob.len().min(after_class + MARKER_WINDOW);
    let plus_at = blob[after_class..window_end]
        .iter()
        .position(|&b| b == b'+')?
        + after_class;
    let mut cursor = plus_at + 1;
    let len = match *blob.get(cursor)? {
        0x81 => {
            let bytes = blob.get(cursor + 1..cursor + 3)?;
            cursor += 3;
            u16::from_le_bytes([bytes[0], bytes[1]]) as usize
        }
        0x82 => {
            let bytes = blob.get(cursor + 1..cursor + 5)?;
            cursor += 5;
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
        }
        // A one-byte length is always below 0x80; the encoder never emits
        // 0x80 or 0x83..=0xFF here, so such a byte is a malformed stream.
        n if n < 0x80 => {
            cursor += 1;
            n as usize
        }
        _ => return None,
    };
    let payload = blob.get(cursor..cursor + len)?;
    let text = std::str::from_utf8(payload).ok()?.trim();
    // An attachment-only or sticker body is a lone object-replacement
    // character; that is not text the agent should answer.
    let text = text.trim_matches('\u{FFFC}').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Fetch attachment metadata for a single message. Returns empty on error so
/// one malformed attachment row never drops the message itself.
async fn load_attachment_meta(
    conn: &libsql::Connection,
    message_rowid: i64,
) -> Vec<AttachmentMeta> {
    let sql = "SELECT a.filename, a.transfer_name, a.mime_type \
               FROM attachment a \
               JOIN message_attachment_join maj ON maj.attachment_id = a.ROWID \
               WHERE maj.message_id = ?1";
    let mut rows = match conn.query(sql, libsql::params!(message_rowid)).await {
        Ok(r) => r,
        Err(e) => {
            warn!("Failed to query attachments for rowid {message_rowid}: {e}");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    loop {
        match rows.next().await {
            Ok(Some(row)) => {
                let filename = row.get::<Option<String>>(0);
                let transfer_name = row.get::<Option<String>>(1);
                let mime_type = row.get::<Option<String>>(2);
                match (filename, transfer_name, mime_type) {
                    (Ok(Some(path)), Ok(transfer_name), Ok(mime_type)) => {
                        out.push(AttachmentMeta {
                            path,
                            filename: transfer_name,
                            mime_type,
                        });
                    }
                    (Ok(None), _, _) => {
                        // Attachment row with no filename — nothing to read.
                    }
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        warn!("Failed to read attachment row: {e}");
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("Failed to iterate attachment rows for rowid {message_rowid}: {e}");
                break;
            }
        }
    }
    out
}

async fn open_chatdb(db_path: &str) -> Result<libsql::Connection> {
    // libsql has no SQLITE_OPEN_READ_ONLY flag. Read-only is enforced at the
    // application layer: this module only issues SELECTs against chat.db.
    let db = libsql::Builder::new_local(db_path)
        .build()
        .await
        .context("Failed to open chat.db (check Full Disk Access)")?;
    db.connect().context("Failed to connect to chat.db")
}

async fn load_last_rowid(state_path: &std::path::Path) -> i64 {
    let content = match tokio::fs::read_to_string(state_path).await {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            warn!("Failed to parse iMessage state file, starting from rowid 0: {e}");
            return 0;
        }
    };
    match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(v) => v
            .get("last_rowid")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        Err(e) => {
            warn!("Failed to parse iMessage state file, starting from rowid 0: {e}");
            0
        }
    }
}

async fn save_last_rowid(state_path: &std::path::Path, rowid: i64) {
    let state = format!("{{\"last_rowid\": {rowid}}}");
    if let Err(e) = tokio::fs::write(state_path, &state).await {
        warn!("Failed to save iMessage state: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Messages carry emoji and non-Latin text. The preview stops before a
    /// character the limit would split, and leaves a short message whole.
    #[test]
    fn log_preview_never_splits_a_character() {
        // 48 ASCII bytes, then a four-byte emoji that straddles byte 50.
        let long = format!("{}\u{1F600} and more", "a".repeat(48));
        assert_eq!(log_preview(&long), "a".repeat(48));
        assert_eq!(log_preview("\u{4F60}\u{597D}"), "\u{4F60}\u{597D}");
    }

    #[tokio::test]
    async fn load_last_rowid_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.json");
        assert_eq!(load_last_rowid(&path).await, 0);
    }

    #[tokio::test]
    async fn save_and_load_last_rowid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        save_last_rowid(&path, 42).await;
        assert_eq!(load_last_rowid(&path).await, 42);
    }

    #[tokio::test]
    async fn load_last_rowid_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "not json at all").unwrap();
        assert_eq!(load_last_rowid(&path).await, 0);
    }

    #[tokio::test]
    async fn load_last_rowid_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"other_key": 99}"#).unwrap();
        assert_eq!(load_last_rowid(&path).await, 0);
    }

    #[tokio::test]
    async fn save_last_rowid_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        save_last_rowid(&path, 10).await;
        save_last_rowid(&path, 20).await;
        assert_eq!(load_last_rowid(&path).await, 20);
    }

    fn make_payload(
        rowid: i64,
        text: Option<&str>,
        sender: Option<&str>,
        is_from_me: bool,
        chat_identifier: Option<&str>,
    ) -> IMessagePayload {
        IMessagePayload {
            rowid,
            text: text.map(|t| t.to_string()),
            sender: sender.map(|s| s.to_string()),
            is_from_me,
            chat_identifier: chat_identifier.map(|c| c.to_string()),
            chat_guid: None,
            is_group: false,
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    fn no_allowlist() -> Option<&'static [String]> {
        None
    }

    #[test]
    fn evaluate_drops_empty_text() {
        let payload = make_payload(1, None, Some("+1234"), false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("empty")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_drops_whitespace_only_text() {
        let payload = make_payload(1, Some("   "), Some("+1234"), false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("empty")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_drops_from_me() {
        let payload = make_payload(1, Some("hello"), Some("+1234"), true, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("is_from_me")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_drops_echo() {
        let payload = make_payload(1, Some("hello"), Some("+1234"), false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        echo.remember("hello", None);
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("echo")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_drops_self_chat_echo() {
        let payload = make_payload(1, Some("hello"), Some("+1234"), false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        self_chat.remember("hello", "chat1");
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("self-chat")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_drops_reflected_content() {
        let payload = make_payload(
            1,
            Some("<thinking>leaked thought</thinking>"),
            Some("+1234"),
            false,
            Some("chat1"),
        );
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Drop { reason } => assert!(reason.contains("reflected")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn evaluate_dispatches_clean_message() {
        let payload = make_payload(1, Some("hello"), Some("+1 234"), false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch {
                sender_id,
                text,
                channel_id,
            } => {
                // Sender is normalized: "+1 234" → "+1234"
                assert_eq!(sender_id, "+1234");
                assert_eq!(text, "hello");
                assert_eq!(channel_id, "chat1");
            }
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn evaluate_uses_unknown_for_missing_sender() {
        let payload = make_payload(1, Some("hello"), None, false, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { sender_id, .. } => {
                assert_eq!(sender_id, "unknown");
            }
            InboundDecision::Drop { .. } => panic!("expected Dispatch"),
        }
    }

    #[test]
    fn evaluate_uses_unknown_for_missing_chat_id() {
        let payload = make_payload(1, Some("hello"), Some("+1234"), false, None);
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { channel_id, .. } => {
                assert_eq!(channel_id, "unknown");
            }
            InboundDecision::Drop { .. } => panic!("expected Dispatch"),
        }
    }

    #[test]
    fn evaluate_from_me_populates_self_chat_cache() {
        let payload = make_payload(1, Some("my message"), Some("+1234"), true, Some("chat1"));
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist());
        assert!(self_chat.is_self_echo("my message", "chat1"));
    }

    #[test]
    fn allowlist_blocks_unlisted_group() {
        let mut payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("chat1"));
        payload.is_group = true;
        payload.chat_guid = Some("guid-other".into());
        let allow: Vec<String> = vec!["guid-allowed".into()];
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, Some(&allow)) {
            InboundDecision::Drop { reason } => assert!(reason.contains("not in allowlist")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn allowlist_admits_listed_group_by_guid() {
        let mut payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("chat1"));
        payload.is_group = true;
        payload.chat_guid = Some("guid-allowed".into());
        let allow: Vec<String> = vec!["guid-allowed".into()];
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, Some(&allow)) {
            InboundDecision::Dispatch { .. } => {}
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn allowlist_admits_listed_group_by_chat_identifier() {
        let mut payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("chat-id-1"));
        payload.is_group = true;
        payload.chat_guid = Some("guid-other".into());
        let allow: Vec<String> = vec!["chat-id-1".into()];
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, Some(&allow)) {
            InboundDecision::Dispatch { .. } => {}
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn allowlist_does_not_filter_dms() {
        // DM: is_group=false, allowlist set but no entries match
        let payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("dm-chat"));
        let allow: Vec<String> = vec!["only-this-group".into()];
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, Some(&allow)) {
            InboundDecision::Dispatch { .. } => {}
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn allowlist_none_means_all_groups_pass() {
        let mut payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("any-chat"));
        payload.is_group = true;
        payload.chat_guid = Some("any-guid".into());
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, None) {
            InboundDecision::Dispatch { .. } => {}
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn allowlist_empty_blocks_all_groups() {
        let mut payload = make_payload(1, Some("hi"), Some("+1234"), false, Some("any-chat"));
        payload.is_group = true;
        payload.chat_guid = Some("any-guid".into());
        let allow: Vec<String> = Vec::new();
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, Some(&allow)) {
            InboundDecision::Drop { reason } => assert!(reason.contains("not in allowlist")),
            InboundDecision::Dispatch { .. } => panic!("expected Drop"),
        }
    }

    #[test]
    fn reply_context_prefixed_to_dispatched_text() {
        let mut payload = make_payload(1, Some("ok"), Some("+1234"), false, Some("chat1"));
        payload.reply_to = Some(ReplyContext {
            text: "Are you free?".into(),
            sender: Some("alice@example.com".into()),
            from_self: false,
        });
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { text, .. } => {
                assert!(text.contains("In reply to alice@example.com"));
                assert!(text.contains("> Are you free?"));
                assert!(text.ends_with("\n\nok"));
            }
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn reply_context_multiline_each_line_quoted() {
        let mut payload = make_payload(1, Some("yes"), Some("+1234"), false, Some("chat1"));
        payload.reply_to = Some(ReplyContext {
            text: "line one\nline two".into(),
            sender: Some("+1234".into()),
            from_self: true,
        });
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { text, .. } => {
                assert!(
                    text.contains("In reply to your earlier message:"),
                    "an own bubble must not be attributed to the handle on its row: {text}"
                );
                assert!(!text.contains("In reply to +1234"));
                assert!(text.contains("> line one\n> line two"));
            }
            InboundDecision::Drop { .. } => panic!("expected Dispatch"),
        }
    }

    #[test]
    fn evaluate_dispatches_attachment_only_message_with_placeholder() {
        let mut payload = make_payload(1, None, Some("+1234"), false, Some("chat1"));
        payload.attachments = vec![AttachmentMeta {
            path: "/tmp/file.png".into(),
            filename: Some("file.png".into()),
            mime_type: Some("image/png".into()),
        }];
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { text, .. } => assert_eq!(text, "[Attachment]"),
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    #[test]
    fn evaluate_attachment_only_reply_keeps_quote_and_placeholder() {
        let mut payload = make_payload(1, None, Some("+1234"), false, Some("chat1"));
        payload.attachments = vec![
            AttachmentMeta {
                path: "/tmp/file-1.png".into(),
                filename: Some("file-1.png".into()),
                mime_type: Some("image/png".into()),
            },
            AttachmentMeta {
                path: "/tmp/file-2.png".into(),
                filename: Some("file-2.png".into()),
                mime_type: Some("image/png".into()),
            },
        ];
        payload.reply_to = Some(ReplyContext {
            text: "see screenshot".into(),
            sender: Some("alice@example.com".into()),
            from_self: false,
        });
        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&payload, &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { text, .. } => {
                assert!(text.contains("In reply to alice@example.com"));
                assert!(text.contains("> see screenshot"));
                assert!(text.ends_with("\n\n[Attachments]"));
            }
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    /// Build a minimal chat.db schema sufficient to exercise poll_new_messages.
    /// Mirrors the columns Borg actually reads — not a full chat.db replica.
    async fn build_fixture_db() -> libsql::Connection {
        build_fixture_db_at(":memory:").await
    }

    /// Same schema, but at an arbitrary path so tests can exercise the
    /// path-opening entry points against a file-backed fixture chat.db.
    async fn build_fixture_db_at(path: &str) -> libsql::Connection {
        let db = libsql::Builder::new_local(path)
            .build()
            .await
            .expect("open fixture libsql db");
        let conn = db.connect().expect("connect to fixture db");
        conn.execute_batch(
            r#"
            CREATE TABLE handle (
                ROWID INTEGER PRIMARY KEY,
                id TEXT
            );
            CREATE TABLE chat (
                ROWID INTEGER PRIMARY KEY,
                chat_identifier TEXT,
                guid TEXT
            );
            CREATE TABLE message (
                ROWID INTEGER PRIMARY KEY,
                guid TEXT,
                text TEXT,
                date INTEGER,
                handle_id INTEGER,
                is_from_me INTEGER DEFAULT 0,
                cache_roomnames TEXT,
                thread_originator_guid TEXT,
                attributedBody BLOB,
                associated_message_type INTEGER DEFAULT 0
            );
            CREATE TABLE chat_message_join (
                chat_id INTEGER,
                message_id INTEGER
            );
            CREATE TABLE attachment (
                ROWID INTEGER PRIMARY KEY,
                filename TEXT,
                transfer_name TEXT,
                mime_type TEXT
            );
            CREATE TABLE message_attachment_join (
                message_id INTEGER,
                attachment_id INTEGER
            );
            "#,
        )
        .await
        .expect("create fixture schema");
        conn
    }

    async fn exec(conn: &libsql::Connection, sql: &str) {
        conn.execute(sql, ()).await.expect("fixture exec");
    }

    #[tokio::test]
    async fn sql_extracts_basic_message() {
        let conn = build_fixture_db().await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (1, '+15551234567')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, '+15551234567', 'iMessage;-;+15551234567')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me) \
             VALUES (10, 'msg-10', 'hello world', 1, 0)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 10)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].rowid, 10);
        assert_eq!(msgs[0].text.as_deref(), Some("hello world"));
        assert_eq!(msgs[0].sender.as_deref(), Some("+15551234567"));
        assert_eq!(msgs[0].chat_identifier.as_deref(), Some("+15551234567"));
        assert!(!msgs[0].is_group);
        assert!(msgs[0].reply_to.is_none());
        assert!(msgs[0].attachments.is_empty());
    }

    #[tokio::test]
    async fn sql_extracts_reply_context() {
        let conn = build_fixture_db().await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (1, 'alice@x.com')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (2, 'bob@x.com')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'g1', 'g1')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (5, 'parent-guid', 'are you free?', 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, thread_originator_guid) \
             VALUES (10, 'child-guid', 'yes', 2, 'parent-guid')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 5)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 10)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 9).await.unwrap();
        assert_eq!(msgs.len(), 1, "only the reply (rowid > 9) should appear");
        let reply = msgs[0].reply_to.as_ref().expect("reply_to populated");
        assert_eq!(reply.text, "are you free?");
        assert_eq!(reply.sender.as_deref(), Some("alice@x.com"));
    }

    #[tokio::test]
    async fn sql_no_reply_returns_none() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (1, 'g1', 'hi', 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 1)",
        )
        .await;
        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert!(msgs[0].reply_to.is_none());
    }

    /// A swipe-reply to the assistant's own bubble in a DM: chat.db stamps
    /// the outgoing parent with the *recipient's* handle, so attributing the
    /// quote by handle would read "In reply to +1…" — the user replying to
    /// themselves. The parent's `is_from_me` is what names the author.
    #[tokio::test]
    async fn reply_to_own_bubble_is_attributed_to_the_assistant_not_the_handle() {
        let conn = build_fixture_db().await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (1, '+15551234567')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, '+15551234567', 'iMessage;-;+15551234567')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me) \
             VALUES (5, 'own-guid', 'Want me to book it?', 1, 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, thread_originator_guid) \
             VALUES (10, 'child-guid', 'yes please', 1, 0, 'own-guid')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 5)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 10)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 9).await.unwrap();
        assert_eq!(msgs.len(), 1);
        let reply = msgs[0].reply_to.as_ref().expect("reply_to populated");
        assert!(
            reply.from_self,
            "parent.is_from_me=1 must mark the parent as our own"
        );

        let mut echo = EchoCache::new();
        let mut self_chat = SelfChatCache::new();
        match evaluate_message(&msgs[0], &mut echo, &mut self_chat, no_allowlist()) {
            InboundDecision::Dispatch { text, .. } => {
                assert!(
                    text.starts_with("In reply to your earlier message:\n> Want me to book it?"),
                    "got: {text}"
                );
                assert!(!text.contains("In reply to +1"), "got: {text}");
                assert!(text.ends_with("\n\nyes please"));
            }
            InboundDecision::Drop { reason } => panic!("expected Dispatch, got Drop: {reason}"),
        }
    }

    /// Build a minimal `attributedBody` typedstream around `text`, using the
    /// one-byte or `0x81` + u16 LE length form as the real archiver does.
    fn attributed_body(text: &str) -> Vec<u8> {
        let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+".to_vec();
        let len = text.len();
        if len < 0x80 {
            blob.push(len as u8);
        } else {
            blob.push(0x81);
            blob.extend_from_slice(&(len as u16).to_le_bytes());
        }
        blob.extend_from_slice(text.as_bytes());
        blob.extend_from_slice(b"\x86\x84\x02iI\x01\x0a\x92\x84\x84\x84\x0cNSDictionary");
        blob
    }

    #[test]
    fn decode_attributed_body_reads_short_and_long_strings_and_rejects_garbage() {
        let long = "y".repeat(300);
        let cases: Vec<(Vec<u8>, Option<&str>)> = vec![
            (attributed_body("hello there"), Some("hello there")),
            (attributed_body(&long), Some(long.as_str())),
            (b"not a typedstream at all".to_vec(), None),
            // Class name present but the length runs past the blob: no text
            // must be fabricated from a truncated archive.
            (b"NSString\x01\x94\x84\x01+\x40abc".to_vec(), None),
            (Vec::new(), None),
        ];
        for (blob, want) in cases {
            assert_eq!(decode_attributed_body(&blob).as_deref(), want);
        }
    }

    /// Recent macOS leaves `text` NULL on some rows and keeps the body only in
    /// `attributedBody`; those rows must still be polled and carry their text,
    /// for the message itself and for a quoted parent.
    #[tokio::test]
    async fn sql_falls_back_to_attributed_body_when_text_is_null() {
        let conn = build_fixture_db().await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (1, 'alice@x.com')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        conn.execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, attributedBody) VALUES (5, 'p', NULL, 1, ?1)",
            libsql::params!(attributed_body("archived parent")),
        )
        .await
        .expect("insert parent");
        conn.execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, thread_originator_guid, attributedBody) \
             VALUES (10, 'c', '', 1, 'p', ?1)",
            libsql::params!(attributed_body("archived child")),
        )
        .await
        .expect("insert child");
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 5)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 10)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert_eq!(
            msgs.len(),
            2,
            "text-NULL rows with an attributedBody must be polled"
        );
        assert_eq!(msgs[0].text.as_deref(), Some("archived parent"));
        assert_eq!(msgs[1].text.as_deref(), Some("archived child"));
        let reply = msgs[1]
            .reply_to
            .as_ref()
            .expect("parent resolved via attributedBody");
        assert_eq!(reply.text, "archived parent");
    }

    /// A tapback ("Loved …") keeps `text` NULL and carries its label only in
    /// `attributedBody`, with a non-zero `associated_message_type`. Admitting
    /// `attributedBody` rows must not turn reactions into user turns, and a
    /// sticker body that is only the object-replacement character is blank.
    #[tokio::test]
    async fn reactions_and_sticker_bodies_are_not_polled_as_messages() {
        let conn = build_fixture_db().await;
        exec(
            &conn,
            "INSERT INTO handle (ROWID, id) VALUES (1, 'alice@x.com')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        conn.execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, attributedBody, associated_message_type) \
             VALUES (5, 'love', NULL, 1, ?1, 2000)",
            libsql::params!(attributed_body("Loved \u{201c}Want me to book it?\u{201d}")),
        )
        .await
        .expect("insert tapback");
        conn.execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, attributedBody) VALUES (6, 'sticker', NULL, 1, ?1)",
            libsql::params!(attributed_body("\u{FFFC}")),
        )
        .await
        .expect("insert sticker");
        conn.execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, attributedBody) VALUES (7, 'real', NULL, 1, ?1)",
            libsql::params!(attributed_body("yes please")),
        )
        .await
        .expect("insert real message");
        for id in [5, 6, 7] {
            exec(
                &conn,
                &format!("INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, {id})"),
            )
            .await;
        }

        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        let texts: Vec<Option<&str>> = msgs.iter().map(|m| m.text.as_deref()).collect();
        assert!(
            !texts.iter().flatten().any(|t| t.starts_with("Loved")),
            "a tapback must not be polled as a message: {texts:?}"
        );
        assert_eq!(
            msgs.iter()
                .filter(|m| m.text.as_deref() == Some("yes please"))
                .count(),
            1,
            "the real message is still polled: {texts:?}"
        );
        assert!(
            !texts.iter().flatten().any(|t| t.contains('\u{FFFC}')),
            "a sticker body must decode as blank: {texts:?}"
        );
    }

    #[tokio::test]
    async fn sql_extracts_attachment_metadata() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (1, 'g', 'see attached', 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO attachment (ROWID, filename, transfer_name, mime_type) \
             VALUES (100, '/tmp/borg-test-image.png', 'image.png', 'image/png')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (1, 100)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert_eq!(msgs[0].attachments.len(), 1);
        let att = &msgs[0].attachments[0];
        assert_eq!(att.path, "/tmp/borg-test-image.png");
        assert_eq!(att.filename.as_deref(), Some("image.png"));
        assert_eq!(att.mime_type.as_deref(), Some("image/png"));
    }

    #[tokio::test]
    async fn sql_attachment_only_message_with_null_text_is_included() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (1, 'g', NULL, 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO attachment (ROWID, filename, transfer_name, mime_type) \
             VALUES (100, '/tmp/borg-test-image.png', 'image.png', 'image/png')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (1, 100)",
        )
        .await;

        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].text.is_none());
        assert_eq!(msgs[0].attachments.len(), 1);
    }

    #[tokio::test]
    async fn sql_attachment_with_null_filename_is_skipped() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (1, 'g', 't', 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 1)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO attachment (ROWID, filename, transfer_name, mime_type) \
             VALUES (100, NULL, 'image.png', 'image/png')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (1, 100)",
        )
        .await;
        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        // Message still present; just no attachments.
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].attachments.is_empty());
    }

    #[tokio::test]
    async fn sql_group_chat_flag_set_from_cache_roomnames() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'chat-grp', 'group-guid-1')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, cache_roomnames) \
             VALUES (1, 'g', 'hi all', 1, 'chat-grp')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 1)",
        )
        .await;
        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert!(msgs[0].is_group);
        assert_eq!(msgs[0].chat_guid.as_deref(), Some("group-guid-1"));
    }

    #[test]
    fn load_attachments_skips_missing_files() {
        let metas = vec![AttachmentMeta {
            path: "/nonexistent/path/that/does/not/exist.png".into(),
            filename: Some("x.png".into()),
            mime_type: Some("image/png".into()),
        }];
        let out = load_attachments(&metas);
        assert!(out.is_empty(), "missing files should be skipped, not panic");
    }

    #[test]
    fn load_attachments_reads_and_base64s_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.bin");
        std::fs::write(&path, b"hello bytes").unwrap();
        let metas = vec![AttachmentMeta {
            path: path.to_string_lossy().into_owned(),
            filename: Some("hello.bin".into()),
            mime_type: Some("application/octet-stream".into()),
        }];
        let out = load_attachments(&metas);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].mime_type, "application/octet-stream");
        assert_eq!(out[0].filename.as_deref(), Some("hello.bin"));
        // base64("hello bytes") == "aGVsbG8gYnl0ZXM="
        assert_eq!(out[0].data, "aGVsbG8gYnl0ZXM=");
    }

    #[test]
    fn load_attachments_accepts_file_at_exact_size_limit() {
        // The cap is exactly 10 MiB = 10_485_760 bytes and only *larger*
        // files are skipped. The literal is intentional: it independently
        // pins both the constant's arithmetic and the strict `>` comparison.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exact.bin");
        std::fs::write(&path, vec![0u8; 10_485_760]).unwrap();
        let metas = vec![AttachmentMeta {
            path: path.to_string_lossy().into_owned(),
            filename: Some("exact.bin".into()),
            mime_type: Some("application/octet-stream".into()),
        }];
        let out = load_attachments(&metas);
        assert_eq!(
            out.len(),
            1,
            "a file at exactly the 10 MiB limit must be forwarded, not skipped"
        );
    }

    #[test]
    fn load_attachments_skips_oversized_files() {
        // Ensure the size guard rejects without OOM-loading the file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        // We can't easily fabricate a >10MB file in a unit test without doing it,
        // so write 11MB of zeros — fast on tmpfs / APFS scratch.
        std::fs::write(&path, vec![0u8; (MAX_ATTACHMENT_BYTES + 1) as usize]).unwrap();
        let metas = vec![AttachmentMeta {
            path: path.to_string_lossy().into_owned(),
            filename: None,
            mime_type: None,
        }];
        let out = load_attachments(&metas);
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn sql_extracts_is_from_me_flag() {
        let conn = build_fixture_db().await;
        exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
        exec(
            &conn,
            "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me) \
             VALUES (1, 'g1', 'from them', 1, 0)",
        )
        .await;
        exec(
            &conn,
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me) \
             VALUES (2, 'g2', 'from me', 1, 1)",
        )
        .await;
        let msgs = poll_new_messages_with_conn(&conn, 0).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(
            !msgs[0].is_from_me,
            "is_from_me=0 must map to false or every inbound message is dropped"
        );
        assert!(
            msgs[1].is_from_me,
            "is_from_me=1 must map to true or our own sends loop back as input"
        );
    }

    #[tokio::test]
    async fn poll_new_messages_opens_db_at_path() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chat.db");
        let db_path_str = db_path.to_string_lossy().into_owned();
        {
            let conn = build_fixture_db_at(&db_path_str).await;
            exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
            exec(
                &conn,
                "INSERT INTO chat (ROWID, chat_identifier, guid) VALUES (1, 'c', 'c')",
            )
            .await;
            exec(
                &conn,
                "INSERT INTO message (ROWID, guid, text, handle_id) VALUES (3, 'g', 'hi', 1)",
            )
            .await;
            exec(
                &conn,
                "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, 3)",
            )
            .await;
        }
        let msgs = poll_new_messages(&db_path_str, 0).await.unwrap();
        assert_eq!(msgs.len(), 1, "path entry point must surface stored rows");
        assert_eq!(msgs[0].rowid, 3);
        assert_eq!(msgs[0].text.as_deref(), Some("hi"));
    }

    /// Shared in-memory writer so a scoped subscriber's output is
    /// assertable — the warn-vs-silent distinction in `load_last_rowid`
    /// is only observable through the log.
    #[derive(Clone, Default)]
    struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Run `load_last_rowid` under a scoped subscriber, returning
    /// (result, captured log text).
    fn load_last_rowid_capturing_logs(state_path: &std::path::Path) -> (i64, String) {
        let writer = CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(writer.clone())
            .finish();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let rowid = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(load_last_rowid(state_path))
        });
        let logs = String::from_utf8(writer.0.lock().expect("lock").clone()).expect("utf8");
        (rowid, logs)
    }

    #[test]
    fn load_last_rowid_missing_file_is_silent_first_run() {
        // A missing state file is the normal first-run condition — it must
        // return 0 WITHOUT the scary "Failed to parse" warning that is
        // reserved for genuinely broken state.
        let dir = tempfile::tempdir().unwrap();
        let (rowid, logs) = load_last_rowid_capturing_logs(&dir.path().join("absent.json"));
        assert_eq!(rowid, 0);
        assert!(
            !logs.contains("Failed to parse"),
            "first run must not warn, got: {logs}"
        );
    }

    #[test]
    fn load_last_rowid_unreadable_state_warns() {
        // A state path that exists but cannot be read (here: a directory)
        // is NOT a first run — the operator must see a warning, or silent
        // rowid resets replay the whole message history into the agent.
        let dir = tempfile::tempdir().unwrap();
        let (rowid, logs) = load_last_rowid_capturing_logs(dir.path());
        assert_eq!(rowid, 0);
        assert!(
            logs.contains("Failed to parse"),
            "unreadable state must warn, got: {logs}"
        );
    }

    /// Restores `HOME` on drop so a panicking test can't leak the override.
    struct HomeOverride {
        prev: Option<std::ffi::OsString>,
    }

    impl HomeOverride {
        fn set(path: &std::path::Path) -> Self {
            let prev = std::env::var_os("HOME");
            std::env::set_var("HOME", path);
            Self { prev }
        }
    }

    impl Drop for HomeOverride {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    /// Lay out a fake home (with a file-backed fixture chat.db whose max
    /// ROWID is 99) plus a channel dir with a minimal manifest. The single
    /// message is `is_from_me=1` so even if a poll tick races the shutdown
    /// branch, the evaluate gates drop it before any dispatch.
    async fn setup_monitor_home(tmp: &std::path::Path) -> PathBuf {
        let home = tmp.join("home");
        let messages = home.join("Library/Messages");
        std::fs::create_dir_all(&messages).unwrap();
        let db_path = messages.join("chat.db");
        {
            let conn = build_fixture_db_at(&db_path.to_string_lossy()).await;
            exec(&conn, "INSERT INTO handle (ROWID, id) VALUES (1, '+1')").await;
            exec(
                &conn,
                "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me) \
                 VALUES (99, 'g', 'mine', 1, 1)",
            )
            .await;
        }
        let channel_dir = tmp.join("channels/imessage");
        std::fs::create_dir_all(&channel_dir).unwrap();
        std::fs::write(
            channel_dir.join("channel.toml"),
            "name = \"imessage\"\ndescription = \"test fixture\"\n",
        )
        .unwrap();
        channel_dir
    }

    fn read_state_rowid(channel_dir: &std::path::Path) -> i64 {
        let content =
            std::fs::read_to_string(channel_dir.join(STATE_FILE)).expect("state file present");
        serde_json::from_str::<serde_json::Value>(&content)
            .expect("state json")
            .get("last_rowid")
            .and_then(serde_json::Value::as_i64)
            .expect("last_rowid key")
    }

    #[tokio::test]
    async fn monitor_loop_initializes_state_from_existing_chat_db() {
        let _guard = crate::test_env::borg_home_guard();
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = setup_monitor_home(tmp.path()).await;
        let _home = HomeOverride::set(&tmp.path().join("home"));

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        monitor_loop(Config::default(), channel_dir.clone(), shutdown)
            .await
            .expect("monitor must start cleanly when chat.db exists");

        // First run: state is seeded to the current max ROWID so only
        // future messages are ever processed.
        assert_eq!(read_state_rowid(&channel_dir), 99);
    }

    #[tokio::test]
    async fn monitor_loop_keeps_state_ahead_of_max_rowid() {
        // A persisted rowid must be trusted verbatim — re-seeding from
        // MAX(ROWID) on every boot would rewind past-the-end state and
        // replay messages the operator already handled.
        let _guard = crate::test_env::borg_home_guard();
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = setup_monitor_home(tmp.path()).await;
        std::fs::write(channel_dir.join(STATE_FILE), r#"{"last_rowid": 150}"#).unwrap();
        let _home = HomeOverride::set(&tmp.path().join("home"));

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        monitor_loop(Config::default(), channel_dir.clone(), shutdown)
            .await
            .expect("monitor must start cleanly");

        assert_eq!(
            read_state_rowid(&channel_dir),
            150,
            "existing state must not be re-seeded from MAX(ROWID)"
        );
    }
}
