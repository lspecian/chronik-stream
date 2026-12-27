//! How much a topic's WAL bytes grow when decoded, and the decoded size at
//! which a partition's WAL segment is sealed (#275).
//!
//! The WAL holds batches as producers sent them, usually compressed. The
//! indexer decodes a sealed segment whole to archive it, so what it holds in
//! memory is the segment's decoded size: a 55 MB segment of zstd JSON was
//! 1.2 GB of records, and nine of them at once took 23 GB. The indexer
//! measures each topic's ratio as it decodes ([`record`]) and sets the
//! decoded size a segment should not exceed ([`set_seal_decoded_bytes`]),
//! derived from its memory budget; the WAL seals an active segment once its
//! bytes times the topic's ratio reach it, and wakes the indexer
//! ([`SEALED`]), so a burst is archived while it arrives rather than after.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use dashmap::DashMap;

/// Ratio assumed for a topic nothing of which was decoded yet: high, so its
/// first segments are small rather than too large. zstd JSON from a
/// producer decoded to 15–21 times its WAL bytes; with 8 the first segments
/// of a burst took twice the memory reserved for them.
pub const DEFAULT_RATIO: f64 = 16.0;

static RATIOS: LazyLock<DashMap<String, f64>> = LazyLock::new(DashMap::new);

static SEAL_DECODED: AtomicU64 = AtomicU64::new(0);

/// Notified when a segment is sealed by size, so the indexer starts on it
/// without waiting out its idle interval.
pub static SEALED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// `file_bytes` of `topic`'s WAL decoded to `decoded_bytes`. The highest of
/// the last ratio and this one, decayed, is kept: a segment that grows more
/// than the last one did is the one that must not be underestimated.
pub fn record(topic: &str, file_bytes: u64, decoded_bytes: u64) {
    if file_bytes == 0 {
        return;
    }
    let observed = (decoded_bytes as f64 / file_bytes as f64).max(1.0);
    RATIOS
        .entry(topic.to_string())
        .and_modify(|r| *r = observed.max(*r * 0.9))
        .or_insert(observed);
}

/// The ratio [`decoded_estimate`] uses for `topic`.
pub fn ratio(topic: &str) -> f64 {
    RATIOS.get(topic).map_or(DEFAULT_RATIO, |r| *r)
}

/// What `file_bytes` of `topic`'s WAL are expected to take decoded.
pub fn decoded_estimate(topic: &str, file_bytes: u64) -> u64 {
    (file_bytes as f64 * ratio(topic)) as u64
}

/// Seal a partition's active segment once it is expected to hold this many
/// decoded bytes (0: by file size and age only).
pub fn set_seal_decoded_bytes(bytes: u64) {
    SEAL_DECODED.store(bytes, Ordering::Relaxed);
}

pub fn seal_decoded_bytes() -> u64 {
    SEAL_DECODED.load(Ordering::Relaxed)
}

/// Whether `file_bytes` of `topic`'s active segment reach the decoded size a
/// segment is sealed at.
pub fn due(topic: &str, file_bytes: u64) -> bool {
    due_at(seal_decoded_bytes(), topic, file_bytes)
}

fn due_at(target: u64, topic: &str, file_bytes: u64) -> bool {
    target > 0 && file_bytes > 0 && decoded_estimate(topic, file_bytes) >= target
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ratio_follows_what_was_decoded() {
        assert_eq!(ratio("expansion-test-unseen"), DEFAULT_RATIO);
        record("expansion-test-a", 1_000, 15_000);
        assert_eq!(decoded_estimate("expansion-test-a", 2_000), 30_000);
        // A segment that grows less lowers it only slowly.
        record("expansion-test-a", 1_000, 5_000);
        assert!((ratio("expansion-test-a") - 13.5).abs() < 1e-9);
        // Never below 1: an uncompressed topic is not taken for one that shrinks.
        record("expansion-test-b", 1_000, 10);
        assert_eq!(ratio("expansion-test-b"), 1.0);
    }

    #[test]
    fn a_segment_is_due_at_its_decoded_size() {
        record("expansion-test-c", 1_000, 10_000);
        assert!(!due_at(0, "expansion-test-c", 1 << 30), "off unless the indexer sets it");
        assert!(!due_at(100_000, "expansion-test-c", 9_999));
        assert!(due_at(100_000, "expansion-test-c", 10_000));
    }
}
