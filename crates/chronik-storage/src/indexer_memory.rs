//! Memory the WAL indexer may hold of the segments it archives (#275).
//!
//! The indexer decodes a sealed WAL segment whole: its records, the Arrow
//! batch Parquet is written from and the archive's input are in memory at
//! once, a few times the segment's decoded size. It prepares several
//! segments ahead and publishes partitions at once, so without a bound a
//! burst of large segments took 23 GB (nine of 1.2 GB decoded each) and a
//! broker under an 8 GB limit was killed.
//!
//! Each segment reserves what it is expected to take before it is read: its
//! file size times its topic's decoded ratio ([`chronik_wal::expansion`])
//! times [`WORKING`]. A segment that does not fit waits for others to finish
//! (one larger than the whole budget goes alone). The budget is
//! `CHRONIK_INDEXER_MEMORY_BYTES`, default a quarter of the memory the process
//! may use, at least 256 MB. WAL segments are sealed at a decoded size that
//! lets four fit in it ([`seal_decoded_bytes`]).

use std::sync::{Arc, LazyLock};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A segment's working memory as a multiple of its decoded records: the
/// records, the Arrow batch built from them, and the archive's input.
pub const WORKING: u64 = 3;

/// Reservations are counted in KiB, so a budget of terabytes fits the
/// semaphore's permit count.
const UNIT: u64 = 1024;

struct Budget {
    permits: Arc<Semaphore>,
    limit: u64,
}

static BUDGET: LazyLock<Budget> = LazyLock::new(|| {
    let limit = chronik_common::env::bytes("CHRONIK_INDEXER_MEMORY_BYTES")
        .unwrap_or_else(|| crate::build_memory::memory_limit().map_or(1 << 30, |m| m / 4))
        .max(256 << 20);
    Budget { permits: Arc::new(Semaphore::new(units(limit))), limit }
});

fn units(bytes: u64) -> usize {
    bytes.div_ceil(UNIT).min(Semaphore::MAX_PERMITS as u64) as usize
}

/// The budget in bytes.
pub fn limit() -> u64 {
    BUDGET.limit
}

/// Bytes reserved now.
pub fn reserved() -> u64 {
    (units(BUDGET.limit) - BUDGET.permits.available_permits()) as u64 * UNIT
}

/// The decoded size a WAL segment is sealed at: a quarter of the budget's
/// share of one segment, between 32 MB and 1 GB.
pub fn seal_decoded_bytes() -> u64 {
    (limit() / WORKING / 4).clamp(32 << 20, 1 << 30)
}

/// What archiving `file_bytes` of `topic`'s WAL is expected to hold.
pub fn estimate(topic: &str, file_bytes: u64) -> u64 {
    chronik_wal::expansion::decoded_estimate(topic, file_bytes).saturating_mul(WORKING)
}

/// Reserve `bytes`, or `None` while they do not fit beside what is reserved.
/// A reservation above the whole budget is cut to it: it then waits until
/// nothing else is reserved, and runs alone. Under memory pressure
/// ([`crate::memory_pressure::high`]) only a first segment is taken: what the
/// indexer archives is what lets memory go.
pub fn try_reserve(bytes: u64) -> Option<OwnedSemaphorePermit> {
    if crate::memory_pressure::high() && reserved() > 0 {
        return None;
    }
    try_reserve_in(&BUDGET, bytes)
}

fn try_reserve_in(budget: &Budget, bytes: u64) -> Option<OwnedSemaphorePermit> {
    let wanted = units(bytes.min(budget.limit)).max(1);
    budget.permits.clone().try_acquire_many_owned(wanted as u32).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(limit: u64) -> Budget {
        Budget { permits: Arc::new(Semaphore::new(units(limit))), limit }
    }

    #[test]
    fn segments_share_the_budget_and_a_large_one_goes_alone() {
        let b = budget(100 * UNIT);
        let first = try_reserve_in(&b, 60 * UNIT).expect("fits");
        assert!(try_reserve_in(&b, 50 * UNIT).is_none(), "waits for the first");
        let second = try_reserve_in(&b, 40 * UNIT).expect("fits beside it");
        drop((first, second));
        // Larger than the whole budget: only alone.
        let held = try_reserve_in(&b, UNIT).expect("small one");
        assert!(try_reserve_in(&b, 1_000 * UNIT).is_none());
        drop(held);
        let alone = try_reserve_in(&b, 1_000 * UNIT).expect("alone");
        assert!(try_reserve_in(&b, UNIT).is_none());
        drop(alone);
    }

    #[test]
    fn segments_are_sealed_so_that_four_fit() {
        assert!(seal_decoded_bytes() * WORKING * 4 <= limit().max(32 << 20) * 4);
        assert!((32 << 20..=1 << 30).contains(&seal_decoded_bytes()));
    }
}
