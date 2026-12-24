//! Replay guard for signed webhook requests.
//!
//! A signature is valid for the whole replay window, so the signature check
//! alone lets a captured request — or an upstream's own retry — run the agent
//! again for as long as its timestamp stays inside the window. The guard
//! remembers each request it admitted until that request's signature expires.
//!
//! Receipts live in memory. A daemon restart forgets them, which leaves a
//! captured request replayable once more inside the rest of its window; a
//! durable store would close that at the cost of a write on every webhook.

use std::collections::HashMap;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use super::extract::REPLAY_WINDOW_SECONDS;

/// Most receipts held at once. A receipt lives for at most twice the replay
/// window, and the ingress gate rate-limits each webhook, so an honest load
/// stays far below this. At the limit the guard refuses new requests rather
/// than evict a receipt, because an evicted receipt is a replay that passes.
const MAX_RECEIPTS: usize = 100_000;

/// How often expired receipts are dropped, in seconds.
const PRUNE_INTERVAL_SECONDS: i64 = 60;

/// Identity of one signed request: its webhook, timestamp and body.
pub type ReceiptKey = [u8; 32];

/// What the guard knows about a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Receipt {
    /// First sight: the receipt is now recorded.
    Fresh,
    /// The same signed request was admitted before.
    Duplicate,
    /// The guard is full and cannot record the request.
    Full,
}

/// The key for a request to `webhook` signed at `timestamp` with `body`.
///
/// Built from the parsed timestamp, not the header text or the signature
/// bytes: `0123` and `123`, or two hex spellings of one signature, verify
/// alike and must be one request here too.
pub fn receipt_key(webhook: &str, timestamp: i64, body: &[u8]) -> ReceiptKey {
    let mut hasher = Sha256::new();
    hasher.update((webhook.len() as u64).to_be_bytes());
    hasher.update(webhook.as_bytes());
    hasher.update(timestamp.to_be_bytes());
    hasher.update(body);
    hasher.finalize().into()
}

#[derive(Default)]
struct Receipts {
    /// Receipt key → the second after which its signature no longer verifies.
    expires_at: HashMap<ReceiptKey, i64>,
    last_prune: i64,
}

/// Remembers admitted webhook requests until their signatures expire.
pub struct ReplayGuard {
    receipts: Mutex<Receipts>,
    capacity: usize,
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::with_capacity(MAX_RECEIPTS)
    }
}

impl ReplayGuard {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            receipts: Mutex::new(Receipts::default()),
            capacity,
        }
    }

    /// Record a request signed at `timestamp`, or report that it was seen.
    ///
    /// The receipt is kept until `timestamp + REPLAY_WINDOW_SECONDS`, the last
    /// second at which the signature check still accepts that timestamp.
    pub fn record(&self, key: ReceiptKey, timestamp: i64, now: i64) -> Receipt {
        let mut receipts = self.lock();
        let full = receipts.expires_at.len() >= self.capacity;
        if full || now - receipts.last_prune >= PRUNE_INTERVAL_SECONDS {
            receipts.expires_at.retain(|_, expires| *expires >= now);
            receipts.last_prune = now;
        }
        if receipts.expires_at.contains_key(&key) {
            return Receipt::Duplicate;
        }
        if receipts.expires_at.len() >= self.capacity {
            return Receipt::Full;
        }
        receipts
            .expires_at
            .insert(key, timestamp.saturating_add(REPLAY_WINDOW_SECONDS));
        Receipt::Fresh
    }

    /// Hold a fresh receipt until the request is handed on. Unless
    /// [`PendingReceipt::keep`] is called the receipt is dropped again, so
    /// the upstream's retry of a request that went nowhere — refused by the
    /// sink, or cut off when the caller hung up mid-request — is not taken
    /// for a replay.
    pub fn pending(&self, key: ReceiptKey) -> PendingReceipt<'_> {
        PendingReceipt {
            guard: self,
            key,
            keep: false,
        }
    }

    fn forget(&self, key: &ReceiptKey) {
        self.lock().expires_at.remove(key);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Receipts> {
        // The map stays consistent across a panic (each operation is one
        // insert or remove), so a poisoned lock is still usable.
        self.receipts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A recorded receipt whose request is not handed on yet. See
/// [`ReplayGuard::pending`].
pub struct PendingReceipt<'a> {
    guard: &'a ReplayGuard,
    key: ReceiptKey,
    keep: bool,
}

impl PendingReceipt<'_> {
    /// The request was handed on: its receipt stays until it expires.
    pub fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for PendingReceipt<'_> {
    fn drop(&mut self) {
        if !self.keep {
            self.guard.forget(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn a_second_sight_of_a_request_is_a_duplicate_until_its_signature_expires() {
        let guard = ReplayGuard::default();
        let key = receipt_key("alerts", NOW, b"{}");
        assert_eq!(guard.record(key, NOW, NOW), Receipt::Fresh);
        assert_eq!(guard.record(key, NOW, NOW + 1), Receipt::Duplicate);
        // Last second the signature check accepts this timestamp.
        assert_eq!(
            guard.record(key, NOW, NOW + REPLAY_WINDOW_SECONDS),
            Receipt::Duplicate
        );
        // A timestamp from the future is held for its whole validity too.
        let early = receipt_key("alerts", NOW + REPLAY_WINDOW_SECONDS, b"{}");
        assert_eq!(
            guard.record(early, NOW + REPLAY_WINDOW_SECONDS, NOW),
            Receipt::Fresh
        );
        assert_eq!(
            guard.record(
                early,
                NOW + REPLAY_WINDOW_SECONDS,
                NOW + 2 * REPLAY_WINDOW_SECONDS
            ),
            Receipt::Duplicate
        );
    }

    #[test]
    fn the_key_separates_webhook_timestamp_and_body() {
        let base = receipt_key("alerts", NOW, b"{\"a\":1}");
        assert_ne!(base, receipt_key("alerts", NOW + 1, b"{\"a\":1}"));
        assert_ne!(base, receipt_key("alerts", NOW, b"{\"a\":2}"));
        assert_ne!(base, receipt_key("alert", NOW, b"{\"a\":1}"));
        // The name is length-prefixed, so it cannot borrow bytes from the
        // fields after it.
        assert_ne!(receipt_key("ab", 0, b"c"), receipt_key("a", 0, b"bc"));
        assert_eq!(base, receipt_key("alerts", NOW, b"{\"a\":1}"));
    }

    #[test]
    fn a_pending_receipt_is_dropped_unless_kept() {
        let guard = ReplayGuard::default();
        let key = receipt_key("alerts", NOW, b"{}");
        assert_eq!(guard.record(key, NOW, NOW), Receipt::Fresh);
        drop(guard.pending(key));
        assert_eq!(
            guard.record(key, NOW, NOW),
            Receipt::Fresh,
            "a request that went nowhere must admit its retry"
        );
        guard.pending(key).keep();
        assert_eq!(guard.record(key, NOW, NOW), Receipt::Duplicate);
    }

    #[test]
    fn a_full_guard_refuses_instead_of_evicting_a_live_receipt() {
        let guard = ReplayGuard::with_capacity(2);
        let key = |n: u8| receipt_key("alerts", NOW, &[n]);
        assert_eq!(guard.record(key(1), NOW, NOW), Receipt::Fresh);
        assert_eq!(guard.record(key(2), NOW, NOW), Receipt::Fresh);
        assert_eq!(guard.record(key(3), NOW, NOW), Receipt::Full);
        assert_eq!(
            guard.record(key(1), NOW, NOW),
            Receipt::Duplicate,
            "a full guard still knows what it holds"
        );
        // Once the held receipts expire there is room again.
        let later = NOW + REPLAY_WINDOW_SECONDS + 1;
        assert_eq!(guard.record(key(3), later, later), Receipt::Fresh);
    }
}
