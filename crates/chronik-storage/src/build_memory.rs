//! Memory for archives built in RAM.
//!
//! An archive build (indexer, merge, reindex) can keep its Tantivy index in
//! memory and write only the finished tar to disk. Built in a scratch
//! directory instead, every index file is written, Tantivy's own segment
//! merges rewrite them, and the tar is written again from them: a
//! 100M-record load wrote 109 GiB to the data disk for 20.8 GB of records,
//! and the builds waited on that I/O (the slowest 183 s). With the build
//! files kept off the disk the same load wrote 36 GiB and the slowest build
//! took 88 s.
//!
//! In memory, a build peaks at about twice its archive (Tantivy's last
//! internal merge holds its inputs and its output). Builds share one budget,
//! `CHRONIK_ARCHIVE_BUILD_MEMORY_BYTES` (default an eighth of the memory the
//! process may use: the smaller of the machine's and its cgroup's limit). A
//! build reserves its estimate up front; one that does not fit is built on
//! disk as before, never waits.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

struct Budget {
    used: AtomicU64,
    limit: u64,
}

static BUDGET: LazyLock<Budget> = LazyLock::new(|| Budget {
    used: AtomicU64::new(0),
    limit: chronik_common::env::bytes("CHRONIK_ARCHIVE_BUILD_MEMORY_BYTES")
        .unwrap_or_else(|| memory_limit().map(|m| m / 8).unwrap_or(0)),
});

/// The budget in bytes (0: every build goes to disk).
pub fn limit() -> u64 {
    BUDGET.limit
}

/// Bytes reserved by builds running in memory now.
pub fn used() -> u64 {
    BUDGET.used.load(Ordering::Relaxed)
}

/// Reserve `bytes` for a build in memory, or `None` (build on disk) when they
/// do not fit.
pub fn reserve(bytes: u64) -> Option<BuildReservation> {
    reserve_in(&BUDGET, bytes)
}

fn reserve_in(budget: &'static Budget, bytes: u64) -> Option<BuildReservation> {
    let mut current = budget.used.load(Ordering::Acquire);
    loop {
        if current.saturating_add(bytes) > budget.limit {
            return None;
        }
        match budget.used.compare_exchange_weak(current, current + bytes, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(BuildReservation { budget, bytes }),
            Err(actual) => current = actual,
        }
    }
}

/// Memory held by a build in RAM; returned on drop.
#[derive(Debug)]
pub struct BuildReservation {
    budget: &'static Budget,
    bytes: u64,
}

impl BuildReservation {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for BuildReservation {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::Release);
    }
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Budget({}/{})", self.used.load(Ordering::Relaxed), self.limit)
    }
}

/// The memory this process may use: the machine's, or its cgroup's limit
/// when lower (a container).
pub fn memory_limit() -> Option<u64> {
    let machine = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
    });
    let cgroup = ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|v| v.trim().parse::<u64>().ok()); // "max" (no limit) does not parse
    match (machine, cgroup) {
        (Some(m), Some(c)) => Some(m.min(c)),
        (m, c) => m.or(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(limit: u64) -> &'static Budget {
        Box::leak(Box::new(Budget { used: AtomicU64::new(0), limit }))
    }

    #[test]
    fn builds_share_the_budget_and_return_it() {
        let b = budget(1000);
        let first = reserve_in(b, 600).expect("fits");
        assert!(reserve_in(b, 500).is_none(), "over the budget: built on disk");
        let second = reserve_in(b, 400).expect("fits beside the first");
        drop(first);
        assert_eq!(b.used.load(Ordering::Relaxed), 400);
        drop(second);
        assert_eq!(b.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_zero_budget_builds_everything_on_disk() {
        assert!(reserve_in(budget(0), 1).is_none());
    }

    #[test]
    fn the_memory_limit_is_found_on_linux() {
        assert!(memory_limit().is_some_and(|m| m > 0));
    }
}
