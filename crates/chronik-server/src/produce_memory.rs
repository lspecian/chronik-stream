//! The produce-memory budget: bytes of Produce batches being handled at once.
//!
//! Every batch reserves its size from the moment it starts until its answer
//! is decided ([`ProduceMemory::reserve`]). A batch that does not fit waits
//! for earlier ones to finish instead of being refused. Up to v2.22.2 it was
//! refused with `KAFKA_STORAGE_ERROR`, logged at ERROR: a bulk load of 1B
//! records into one node logged 132,700 of them, each one a client backoff
//! and a resend of a batch the broker would have taken a moment later.
//!
//! The wait is bounded (`CHRONIK_PRODUCE_MEMORY_MAX_WAIT_MS`, default 10 s,
//! under the 30 s clients wait for an answer); past it the batch is refused
//! as before, so a broker whose writes have stalled still answers. A batch
//! larger than the whole budget is admitted once nothing else is reserved,
//! where it used to be refused on every retry.
//!
//! Nothing waits here while holding a reservation (a request takes one per
//! partition and the partition's ordering turn before it), so the budget
//! cannot deadlock.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// Default for `CHRONIK_PRODUCE_MEMORY_MAX_WAIT_MS`.
const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(10);

pub struct ProduceMemory {
    used: AtomicU64,
    limit: u64,
    max_wait: Duration,
    /// Rung whenever a reservation is released.
    released: Notify,
}

impl ProduceMemory {
    pub fn new(limit: u64) -> Arc<Self> {
        let max_wait = std::env::var("CHRONIK_PRODUCE_MEMORY_MAX_WAIT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_MAX_WAIT);
        Self::with_max_wait(limit, max_wait)
    }

    pub fn with_max_wait(limit: u64, max_wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicU64::new(0),
            limit,
            max_wait,
            released: Notify::new(),
        })
    }

    #[cfg(test)]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    /// Reserve `bytes` now if they fit: within the limit, or alone.
    fn try_reserve(self: &Arc<Self>, bytes: u64) -> Option<MemoryReservation> {
        let mut current = self.used.load(Ordering::Acquire);
        loop {
            let fits = current + bytes <= self.limit || current == 0;
            if !fits {
                return None;
            }
            match self.used.compare_exchange_weak(current, current + bytes, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    chronik_monitoring::heap::adjust(chronik_monitoring::heap::Part::ProduceBuffers, bytes as isize);
                    return Some(MemoryReservation {
                        memory: Arc::clone(self),
                        bytes,
                    })
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Reserve `bytes`, waiting up to the longest wait for room. `Err` carries
    /// how long it waited when there was still no room.
    pub async fn reserve(self: &Arc<Self>, bytes: u64) -> Result<MemoryReservation, Duration> {
        if let Some(reservation) = self.try_reserve(bytes) {
            return Ok(reservation);
        }
        let started = Instant::now();
        let deadline = tokio::time::Instant::from_std(started + self.max_wait);
        loop {
            // Register for the next release before checking, so a release
            // between the check and the await is not missed.
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if let Some(reservation) = self.try_reserve(bytes) {
                let waited = started.elapsed();
                chronik_monitoring::MetricsRecorder::record_produce_memory_wait(waited.as_millis() as u64, false);
                return Ok(reservation);
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                let waited = started.elapsed();
                chronik_monitoring::MetricsRecorder::record_produce_memory_wait(waited.as_millis() as u64, true);
                return Err(waited);
            }
        }
    }
}

/// Bytes reserved from a [`ProduceMemory`]; released on drop, on every exit
/// path of the produce that took them.
///
/// Before this guard existed, error paths leaked their reservation
/// permanently; under sustained load the leaked bytes accumulated until the
/// counter pinned at the limit and every produce was refused. It is also why
/// `acks=1` throughput appeared to "regress" 3-4x in v2.10.8, and the
/// appearance is backwards: the leaks had made the handler REJECT most
/// produces, which a rate counter cannot tell from serving them (dell-32,
/// same 15 s run: guarded stored 301.7 MB at 16,519 msg/s; unguarded reported
/// 61,625 msg/s and stored 50.0 MB). See RP-11 in docs/ROADMAP_REPLICATION.md
/// — do not "optimise" this away.
pub struct MemoryReservation {
    memory: Arc<ProduceMemory>,
    bytes: u64,
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes, Ordering::Release);
        chronik_monitoring::heap::adjust(chronik_monitoring::heap::Part::ProduceBuffers, -(self.bytes as isize));
        self.memory.released.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn released_on_every_exit_path() {
        let memory = ProduceMemory::with_max_wait(1000, Duration::from_millis(10));
        fn faux_produce(memory: &Arc<ProduceMemory>, fail: bool) -> Result<(), ()> {
            let _guard = memory.try_reserve(500).unwrap();
            if fail {
                return Err(());
            }
            Ok(())
        }
        let _ = faux_produce(&memory, true);
        assert_eq!(memory.used(), 0, "released on the error path");
        let _ = faux_produce(&memory, false);
        assert_eq!(memory.used(), 0, "released on the success path");
    }

    /// A batch that does not fit waits for room instead of being refused (up
    /// to v2.22.2 it was refused at once with KAFKA_STORAGE_ERROR).
    #[tokio::test]
    async fn a_batch_that_does_not_fit_waits_for_room() {
        let memory = ProduceMemory::with_max_wait(1000, Duration::from_secs(10));
        let held = memory.reserve(800).await.unwrap();
        let waiter = {
            let memory = Arc::clone(&memory);
            tokio::spawn(async move { memory.reserve(500).await.map(|r| r.bytes) })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "admitted over the limit");
        drop(held);
        let admitted = tokio::time::timeout(Duration::from_secs(1), waiter).await.expect("never woke").unwrap();
        assert_eq!(admitted, Ok(500));
    }

    #[tokio::test]
    async fn refused_after_the_longest_wait() {
        let memory = ProduceMemory::with_max_wait(1000, Duration::from_millis(50));
        let _held = memory.reserve(800).await.unwrap();
        let waited = memory.reserve(500).await.err().expect("admitted over the limit");
        assert!(waited >= Duration::from_millis(50));
        assert_eq!(memory.used(), 800, "a refused batch holds nothing");
    }

    /// A batch larger than the whole budget goes through alone (it was refused
    /// on every retry).
    #[tokio::test]
    async fn a_batch_larger_than_the_budget_goes_alone() {
        let memory = ProduceMemory::with_max_wait(1000, Duration::from_secs(10));
        let big = memory.reserve(5000).await.expect("refused while alone");
        assert!(memory.try_reserve(1).is_none(), "nothing joins it over the limit");
        drop(big);
        assert!(memory.try_reserve(1000).is_some());
    }

    #[tokio::test]
    async fn many_waiters_all_get_through() {
        let memory = ProduceMemory::with_max_wait(1000, Duration::from_secs(10));
        let tasks: Vec<_> = (0..64)
            .map(|_| {
                let memory = Arc::clone(&memory);
                tokio::spawn(async move {
                    let r = memory.reserve(400).await.unwrap();
                    assert!(memory.used() <= 1000);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    drop(r);
                })
            })
            .collect();
        for t in tasks {
            tokio::time::timeout(Duration::from_secs(5), t).await.expect("a waiter was never woken").unwrap();
        }
        assert_eq!(memory.used(), 0);
    }
}
