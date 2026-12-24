//! Shared low-level primitives with no domain coupling: hex encoding, Unix
//! filesystem helpers, retry/backoff, panic-message extraction, and text
//! truncation. Grouped here to keep the crate root focused on domain modules.

/// ANSI/terminal escape stripping for recalled text re-entering model context.
pub mod ansi;
/// Host boot instant, for telling a reused PID from a surviving process.
pub mod boot_time;
/// Lowercase hex encode/decode helpers.
pub mod hex;
/// Invisible and bidi-override Unicode detection shared by the shell policy
/// and the memory injection scanner.
pub mod invisible;
/// Line reader for child-process pipes that survives non-UTF-8 bytes.
pub mod lossy_lines;
/// Shared helpers for panic-isolated supervised loops.
pub mod panic_utils;
/// Process-group spawn/kill helpers so abandoned children don't orphan trees.
pub(crate) mod process_tree;
/// Retry utilities with exponential backoff.
pub mod retry;
/// Disk overflow for tool output too large to put in the conversation.
pub(crate) mod spill;
/// Wall-clock helpers.
pub mod time;
/// Text truncation with head+tail preservation.
pub mod truncate;
/// Tiny Unix filesystem helpers (chmod) shared across crates.
pub mod unix_ext;
/// Incremental UTF-8 decoding for streamed byte chunks.
pub(crate) mod utf8_stream;
