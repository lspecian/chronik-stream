//! How close the process is to the memory it may use (#274, #275).
//!
//! Each memory holder of a broker has a budget of its own (the indexer's
//! segments, in-memory archive builds, the hot search index and its queue,
//! the SQL hot buffer, the WAL tail cache), all shares of the memory limit.
//! What the kernel counts is more than their sum: the allocator keeps memory
//! it was handed back for reuse, and under a burst that was as much again as
//! the live heap (a broker under 3 GB held 1.2 GB live and 2.8 GB resident,
//! and was killed). So the holders that can wait also look at what the
//! process holds: past [`HIGH`] of the limit, the indexer starts no further
//! segment, archives are built on disk instead of in memory, and the hot
//! index leaves new batches to the archive. The allocator is asked to give
//! back what it keeps meanwhile (see `chronik-server`'s main).
//!
//! The figure is the process's resident anonymous memory (`RssAnon`) over
//! [`crate::build_memory::memory_limit`], sampled every
//! [`SAMPLE_INTERVAL`] by [`start_sampler`].

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Share of the limit past which holders that can wait do.
pub const HIGH: f64 = 0.7;

/// How often the process's memory is sampled.
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);

/// The last sample, in thousandths of the limit (0 until sampled).
static PRESSURE: AtomicU32 = AtomicU32::new(0);

/// The process's resident anonymous memory as a share of its limit, at the
/// last sample.
pub fn pressure() -> f64 {
    PRESSURE.load(Ordering::Relaxed) as f64 / 1000.0
}

/// Whether the last sample was past [`HIGH`].
pub fn high() -> bool {
    pressure() >= HIGH
}

/// Sample now: the share stored and returned (0 when it cannot be read).
pub fn sample() -> f64 {
    let share = match (resident_anon(), crate::build_memory::memory_limit()) {
        (Some(used), Some(limit)) if limit > 0 => used as f64 / limit as f64,
        _ => 0.0,
    };
    PRESSURE.store((share * 1000.0).round().min(u32::MAX as f64) as u32, Ordering::Relaxed);
    share
}

/// `RssAnon` of this process, in bytes.
fn resident_anon() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_rss_anon(&status)
}

fn parse_rss_anon(status: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("RssAnon:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// Sample every [`SAMPLE_INTERVAL`] on a thread of its own, handing each
/// sample to `on_sample` (the allocator's purge, in the server). Once per
/// process; later calls do nothing.
pub fn start_sampler(on_sample: impl Fn(f64) + Send + 'static) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("memory-pressure".into()).spawn(move || {
            let mut was_high = false;
            loop {
                let share = sample();
                on_sample(share);
                let is_high = share >= HIGH;
                if is_high != was_high {
                    if is_high {
                        tracing::warn!(
                            share = format!("{:.0}%", share * 100.0),
                            "Memory past {:.0}% of the limit: indexing waits, archives are built on disk, \
                             new records are left to the archive for search until it eases",
                            HIGH * 100.0
                        );
                    } else {
                        tracing::info!(share = format!("{:.0}%", share * 100.0), "Memory pressure eased");
                    }
                    was_high = is_high;
                }
                std::thread::sleep(SAMPLE_INTERVAL);
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("Memory pressure sampler not started: {}", e);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_anon_is_read_from_the_status_file() {
        let status = "Name:\tchronik\nVmRSS:\t 4096 kB\nRssAnon:\t    2048 kB\nRssFile:\t 2048 kB\n";
        assert_eq!(parse_rss_anon(status), Some(2048 * 1024));
        assert_eq!(parse_rss_anon("Name:\tx\n"), None);
    }

    #[test]
    fn a_sample_of_this_process_is_a_share_of_its_limit() {
        let share = sample();
        assert!(share > 0.0 && share < 1.0, "{share}");
        assert_eq!((pressure() * 1000.0).round(), (share * 1000.0).round());
    }
}
