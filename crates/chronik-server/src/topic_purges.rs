//! Topics whose deletion this node has applied and not yet purged.
//!
//! A deleted topic's data (WAL, archives, Parquet, vectors, hot indexes,
//! offsets) is removed by name, in the background, after the catalog applied
//! the deletion (`deleted_topics::TopicPurge::purge_topic`). A topic created
//! again under the same name is served at once: the catalog answers the create
//! as soon as it is applied. Without an order between the two, the new topic's
//! first writes landed in a partition the purge then wiped (its WAL, its
//! offsets), or were given offsets after the old topic's archive the purge was
//! about to remove.
//!
//! So a name is held from the moment the catalog applies its deletion (on the
//! raft thread, before any later entry can create it again) until this node's
//! purge of it has finished, and the writers and readers of a partition wait
//! for that before they touch it: produce, DeleteRecords, fetch and the replica
//! fetcher.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

/// How long a request waits for a purge before it is answered with a
/// retriable error instead (the client retries; a purge of a large topic on a
/// remote store can take longer than a request should be held).
pub const MAX_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Pending {
    /// Deletions the catalog applied that the catalog bridge has not yet
    /// acted on (handed to the purge).
    announced: usize,
    /// Purges started and not yet finished.
    running: usize,
}

/// See the module docs.
#[derive(Default)]
pub struct TopicPurges {
    pending: Mutex<HashMap<String, Pending>>,
    /// Names held: lets the hot paths skip the lock when nothing is purged.
    held: AtomicUsize,
    /// Set once the catalog bridge listens: before that, a deletion applied
    /// reaches no one that would release its name.
    listening: AtomicBool,
    /// Purges finished so far: a cache of a partition's position (the
    /// replica fetcher's) read before one finished may describe a copy the
    /// purge removed.
    finished: std::sync::atomic::AtomicU64,
    changed: Notify,
}

impl TopicPurges {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The catalog bridge listens from now on (it subscribed first, so every
    /// deletion announced from here on reaches it).
    pub fn listening(&self) {
        self.listening.store(true, Ordering::SeqCst);
    }

    /// The catalog applied `topic`'s deletion. Called on the raft thread before
    /// the change is announced, so before any later entry is applied.
    pub fn deletion_applied(&self, topic: &str) {
        if self.listening.load(Ordering::SeqCst) {
            self.update(topic, |p| p.announced += 1);
        }
    }

    /// The bridge acted on one announced deletion of `topic` (the purge it
    /// starts holds the name itself from then on).
    pub fn deletion_handled(&self, topic: &str) {
        self.update(topic, |p| p.announced = p.announced.saturating_sub(1));
    }

    /// The bridge missed announcements (its channel lagged): it cannot tell
    /// which, so none of them holds a name any longer. Purges running still do.
    pub fn announcements_lost(&self) {
        let mut pending = self.pending.lock().unwrap();
        for p in pending.values_mut() {
            p.announced = 0;
        }
        self.settle(&mut pending);
    }

    /// Hold `topic` until the returned guard is dropped: a purge of it runs.
    pub fn purging(self: &Arc<Self>, topic: &str) -> PurgeGuard {
        self.update(topic, |p| p.running += 1);
        PurgeGuard { purges: self.clone(), topic: topic.to_string() }
    }

    /// How many purges have finished on this node.
    pub fn purges_finished(&self) -> u64 {
        self.finished.load(Ordering::SeqCst)
    }

    /// Whether `topic` is held: its deletion applied here, its purge not done.
    pub fn is_held(&self, topic: &str) -> bool {
        self.held.load(Ordering::SeqCst) > 0 && self.pending.lock().unwrap().contains_key(topic)
    }

    /// Wait until `topic` is no longer held, at most `limit`. Returns whether
    /// it is free.
    pub async fn wait_free(&self, topic: &str, limit: Duration) -> bool {
        if !self.is_held(topic) {
            return true;
        }
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.is_held(topic) {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return !self.is_held(topic);
            }
        }
    }

    fn update(&self, topic: &str, f: impl FnOnce(&mut Pending)) {
        let mut pending = self.pending.lock().unwrap();
        f(pending.entry(topic.to_string()).or_default());
        self.settle(&mut pending);
    }

    fn settle(&self, pending: &mut HashMap<String, Pending>) {
        let before = pending.len();
        pending.retain(|_, p| p.announced > 0 || p.running > 0);
        self.held.store(pending.len(), Ordering::SeqCst);
        if pending.len() < before {
            self.changed.notify_waiters();
        }
    }
}

/// Holds a topic's name while its purge runs; see [`TopicPurges::purging`].
pub struct PurgeGuard {
    purges: Arc<TopicPurges>,
    topic: String,
}

impl Drop for PurgeGuard {
    fn drop(&mut self) {
        self.purges.finished.fetch_add(1, Ordering::SeqCst);
        self.purges.update(&self.topic, |p| p.running = p.running.saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_name_is_held_from_the_deletion_to_the_end_of_its_purge() {
        let purges = TopicPurges::new();
        purges.deletion_applied("t");
        assert!(!purges.is_held("t"), "nothing listens yet: nothing would release it");
        purges.listening();
        purges.deletion_applied("t");
        assert!(purges.is_held("t"));
        assert!(!purges.is_held("other"));
        // The bridge starts the purge, then marks the announcement handled.
        let guard = purges.purging("t");
        purges.deletion_handled("t");
        assert!(purges.is_held("t"), "the purge still runs");
        assert!(!purges.wait_free("t", Duration::from_millis(20)).await);
        let waiter = {
            let purges = purges.clone();
            tokio::spawn(async move { purges.wait_free("t", Duration::from_secs(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(guard);
        assert!(waiter.await.unwrap(), "released when the purge ends");
        assert!(!purges.is_held("t"));
    }

    #[tokio::test]
    async fn lost_announcements_release_names_no_purge_holds() {
        let purges = TopicPurges::new();
        purges.listening();
        purges.deletion_applied("a");
        purges.deletion_applied("b");
        let guard = purges.purging("b");
        purges.announcements_lost();
        assert!(!purges.is_held("a"));
        assert!(purges.is_held("b"));
        drop(guard);
        assert!(!purges.is_held("b"));
        // A handled announcement never goes below zero.
        purges.deletion_handled("c");
        assert!(!purges.is_held("c"));
    }
}
