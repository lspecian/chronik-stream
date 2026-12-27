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
/// do not fit, or while the process is short of memory
/// ([`crate::memory_pressure::high`]).
pub fn reserve(bytes: u64) -> Option<BuildReservation> {
    if crate::memory_pressure::high() {
        return None;
    }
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

/// The memory this process may use: the machine's, or the lowest limit of
/// its cgroup and the cgroups above it when lower (a container, a systemd
/// unit with `MemoryMax`).
///
/// Up to v2.23.11 only the root of the cgroup tree was read. A container
/// sees its own cgroup there, but a service on a host does not: under
/// `MemoryMax=8G` every budget derived from this was a share of the whole
/// machine (251 GB on the test host), and the broker was killed (#275).
pub fn memory_limit() -> Option<u64> {
    let machine = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
    });
    let cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|own| cgroup_limit(&own, |p| std::fs::read_to_string(p).ok()));
    match (machine, cgroup) {
        (Some(m), Some(c)) => Some(m.min(c)),
        (m, c) => m.or(c),
    }
}

/// The lowest memory limit on the way from the process's cgroup (`own`, the
/// text of `/proc/self/cgroup`) up to the root, `read` giving a file's text.
/// cgroup v2 (`0::/path`) reads `memory.max`, v1 (`N:memory:/path`)
/// `memory.limit_in_bytes`; "max" and v1's huge "no limit" value do not count.
fn cgroup_limit(own: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    let (root, file, path) = own.lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let (id, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
        if id == "0" && controllers.is_empty() {
            Some(("/sys/fs/cgroup", "memory.max", path))
        } else if controllers.split(',').any(|c| c == "memory") {
            Some(("/sys/fs/cgroup/memory", "memory.limit_in_bytes", path))
        } else {
            None
        }
    })?;
    let mut lowest: Option<u64> = None;
    let mut dir = path.trim_end_matches('/').to_string();
    loop {
        let limit = read(&format!("{root}{dir}/{file}"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v < (1u64 << 62));
        if let Some(limit) = limit {
            lowest = Some(lowest.map_or(limit, |l| l.min(limit)));
        }
        match dir.rfind('/') {
            Some(i) => dir.truncate(i),
            None => break,
        }
        if dir.is_empty() {
            // The root itself, read last.
            let limit = read(&format!("{root}/{file}")).and_then(|v| v.trim().parse::<u64>().ok()).filter(|&v| v < (1u64 << 62));
            if let Some(limit) = limit {
                lowest = Some(lowest.map_or(limit, |l| l.min(limit)));
            }
            break;
        }
    }
    lowest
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
    fn a_service_limit_is_found_below_the_root() {
        let files = std::collections::HashMap::from([
            ("/sys/fs/cgroup/system.slice/chronik.service/memory.max", "8589934592\n"),
            ("/sys/fs/cgroup/system.slice/memory.max", "max\n"),
        ]);
        let read = |p: &str| files.get(p).map(|v| v.to_string());
        assert_eq!(cgroup_limit("0::/system.slice/chronik.service\n", read), Some(8 << 30));
        // A lower limit further up wins.
        let files = std::collections::HashMap::from([
            ("/sys/fs/cgroup/a/b/memory.max", "8589934592\n"),
            ("/sys/fs/cgroup/a/memory.max", "4294967296\n"),
        ]);
        let read = |p: &str| files.get(p).map(|v| v.to_string());
        assert_eq!(cgroup_limit("0::/a/b\n", read), Some(4 << 30));
        // A container sees its own cgroup as the root.
        let files = std::collections::HashMap::from([("/sys/fs/cgroup/memory.max", "2147483648\n")]);
        let read = |p: &str| files.get(p).map(|v| v.to_string());
        assert_eq!(cgroup_limit("0::/\n", read), Some(2 << 30));
        // cgroup v1, unlimited ("no limit" is a huge number).
        let files = std::collections::HashMap::from([
            ("/sys/fs/cgroup/memory/docker/x/memory.limit_in_bytes", "9223372036854771712\n"),
        ]);
        let read = |p: &str| files.get(p).map(|v| v.to_string());
        assert_eq!(cgroup_limit("12:memory:/docker/x\n4:cpu,cpuacct:/docker/x\n", read), None);
        assert_eq!(cgroup_limit("0::/user.slice\n", |_| None), None);
    }

    #[test]
    fn the_memory_limit_is_found_on_linux() {
        assert!(memory_limit().is_some_and(|m| m > 0));
    }
}
