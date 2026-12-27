//! What a deleted topic leaves on a node, and removing it.
//!
//! Deleting a topic removes, on every node, its WAL, its local state, its
//! vector index and its archive (raw, Tantivy and Parquet segments)
//! ([`purge_topic`], run from the catalog's deletion event). A node that
//! installs a catalog snapshot taken after a delete never sees that event, so
//! a sweep also looks for archives of topics the catalog does not know and
//! deletes them here the same way ([`start_sweep`]). The same goes for a
//! deletion the node stopped before acting on: a restart applies the catalog
//! log again without announcing its deletions a second time (the log may go on
//! to create the topic again).
//!
//! The sweep is careful about what "deleted" means: it runs only while this
//! node's catalog is caught up (a node behind would not know a topic created
//! meanwhile), removes a topic only when two passes in a row found it absent
//! (a create landing between listing and lookup is seen by the next pass), and
//! never touches internal `__` topics.
//!
//! In a cluster the same sweep removes this node's copy of a partition the
//! catalog no longer places on it (a reassignment or remove-node moved it
//! away; [`TopicPurge::purge_partition`]): found on two passes in a row, the
//! catalog caught up, asked once more under the partition's archive lock. Its
//! recorded offsets go back to 0, so a copy placed here later fetches from the
//! leader's log start instead of resuming past a hole. `CHRONIK_DELETED_TOPIC_SWEEP=false`
//! turns it off; `CHRONIK_DELETED_TOPIC_SWEEP_DELAY_SECS` (300) and
//! `_INTERVAL_SECS` (1800) pace it.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chronik_common::metadata::traits::MetadataStore;
use chronik_storage::segment_index::SegmentIndex;
use chronik_storage::ObjectStoreTrait;
use chronik_wal::WalManager;
use tracing::{info, warn};

use crate::produce_handler::ProduceHandler;

/// Run `attempt` until it succeeds, waiting 1 s after the first failure and
/// twice as long after each next one, at most 30 s, with a warning each time.
async fn until_done<T, E, F, Fut>(topic: &str, what: &str, attempt: F) -> T
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    retrying(topic, what, std::time::Duration::from_secs(1), std::time::Duration::from_secs(30), attempt).await
}

/// [`until_done`] with its first and longest wait given.
async fn retrying<T, E, F, Fut>(
    topic: &str,
    what: &str,
    first: std::time::Duration,
    longest: std::time::Duration,
    mut attempt: F,
) -> T
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut wait = first;
    loop {
        match attempt().await {
            Ok(done) => return done,
            Err(e) => {
                warn!("Deleted topic {}: could not {} ({}), trying again in {:?}", topic, what, e, wait);
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(longest);
            }
        }
    }
}

/// Everything a deleted topic's removal touches on this node.
#[derive(Clone)]
pub struct TopicPurge {
    pub store: Arc<dyn ObjectStoreTrait>,
    pub index: Option<Arc<SegmentIndex>>,
    pub wal_manager: Arc<WalManager>,
    pub produce_handler: Arc<ProduceHandler>,
    pub vectors: Option<Arc<chronik_columnar::VectorIndexManager>>,
    /// Removes the topic's Parquet files (its catalogue entries are gone by
    /// the time this runs), and forgets which of its WAL segments it indexed.
    pub columnar: Option<Arc<chronik_storage::WalIndexer>>,
    /// The node-local metadata: the records of the raw segments removed go
    /// with their files. Applying a topic's deletion to it runs
    /// [`TopicPurge::purge_topic`] (wired where this is built).
    pub metadata: Arc<dyn MetadataStore>,
}

impl TopicPurge {
    /// Remove `topic`'s WAL, local state, vector index and archive from this
    /// node. Returns how many archived segments went.
    pub async fn purge_topic(&self, topic: &str) -> usize {
        self.produce_handler.forget_topic(topic);
        self.wal_manager.cleanup_topic(topic).await;
        if let Some(indexer) = &self.columnar {
            indexer.forget_wal_segments(topic, None).await;
        }
        // Its vector indexes too: left behind they were listed by
        // `/_vector/topics` forever, and a topic recreated under the same name
        // would have served the old one's vectors.
        // The in-memory ones first: the indexer takes a record's vector from
        // there when it has one.
        if let Some(indexer) = &self.columnar {
            indexer.forget_hot_topic(topic).await;
        }
        if let Some(vectors) = &self.vectors {
            match vectors.clear_topic_with_snapshots(topic).await {
                Ok(n) if n > 0 => info!("Deleted topic {}: removed its vector index ({} vectors)", topic, n),
                Ok(_) => {}
                Err(e) => warn!("Deleted topic {}: could not remove its vector index: {}", topic, e),
            }
        }
        if let Some(columnar) = &self.columnar {
            if columnar.remove_topic_parquet(topic).await > 0 {
                info!("Deleted topic {}: removed its Parquet files", topic);
            }
        }
        if let Err(e) = chronik_storage::txn_state::remove_topic(self.store.as_ref(), topic).await {
            warn!("Deleted topic {}: could not remove its transaction state: {}", topic, e);
        }
        // Until the archive is gone: the topic's name is held while this runs
        // (`topic_purges`), and a topic created again under it must not start
        // on top of the old archive. Up to v2.23.11 a store that failed to
        // list returned early, leaving the archive and the cached archive end
        // the new topic's first offsets were taken from.
        let partitions = until_done(topic, "list its archive", || {
            chronik_storage::archive::archived_partitions(self.store.as_ref(), self.index.as_ref(), topic)
        })
        .await;
        let mut removed = 0usize;
        for partition in &partitions {
            let cut = until_done(topic, &format!("remove the archive of partition {partition}"), || async {
                // The indexer holds this while it archives; without it a
                // pass in flight re-archives what this removes.
                let lock = self.wal_manager.archive_lock(topic, *partition);
                let _archiving = lock.lock().await;
                chronik_storage::archive::truncate_archive(
                    self.store.as_ref(),
                    self.index.as_ref(),
                    self.metadata.as_ref(),
                    topic,
                    *partition,
                    0,
                )
                .await
            })
            .await;
            removed += cut.removed;
        }
        // What readers cached of the old topic while this ran (an archive's
        // end is cached for seconds): a topic created again under the name
        // must not start from it. Nothing of the new topic is here yet, as
        // its writers wait for this purge (`topic_purges`).
        self.produce_handler.forget_topic(topic);
        info!(
            "Deleted topic {}: removed its WAL, local state and {} archived segment(s) across {} partition(s)",
            topic,
            removed,
            partitions.len()
        );
        removed
    }

    /// Handle a topic the catalog no longer has as the deletion this node
    /// never acted on: the node-local records of the topic go as a deletion's
    /// do (offsets, raw segment and Parquet records), and applying that runs
    /// [`Self::purge_topic`] for its data.
    pub async fn delete_unseen(&self, topic: &str) {
        if let Err(e) = self.metadata.delete_topic(topic).await {
            warn!("Deleted topic {}: could not drop its node-local records, removing its data alone: {}", topic, e);
            self.purge_topic(topic).await;
        }
    }

    /// Remove this node's copy of one partition it is no longer a replica of
    /// (a reassignment or remove-node moved it away): WAL, archive (raw,
    /// Tantivy, Parquet), vectors, hot indexes and local state, its recorded
    /// offsets back to 0 so a copy placed here again starts from the leader's
    /// log. `still_dropped` is asked again under the partition's archive lock,
    /// so a partition assigned back meanwhile is left alone. Returns whether
    /// it was removed.
    pub async fn purge_partition<F, Fut>(&self, topic: &str, partition: i32, still_dropped: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let lock = self.wal_manager.archive_lock(topic, partition);
        let _archiving = lock.lock().await;
        if !still_dropped().await {
            return false;
        }
        if let Err(e) = self.wal_manager.cleanup_partition(topic, partition).await {
            warn!("{}-{}: could not remove the WAL of a copy this node no longer holds: {}", topic, partition, e);
            return false;
        }
        let removed = match chronik_storage::archive::trim_archive_below(
            self.store.as_ref(),
            self.index.as_ref(),
            self.metadata.as_ref(),
            topic,
            partition,
            i64::MAX,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => {
                warn!("{}-{}: could not remove the archive of a copy this node no longer holds: {}", topic, partition, e);
                0
            }
        };
        // As a cut at 0: out of the snapshots at once, and a pass still
        // embedding the copy's records adds nothing back.
        let vectors = match &self.vectors {
            Some(v) => match v.truncate(topic, partition, 0).await {
                Ok(n) => n,
                Err(e) => {
                    warn!("{}-{}: vectors of a copy this node no longer holds: {}", topic, partition, e);
                    0
                }
            },
            None => 0,
        };
        if let Some(indexer) = &self.columnar {
            indexer.forget_wal_segments(topic, Some(partition)).await;
            indexer.forget_hot_partition(topic, partition).await;
        }
        self.produce_handler.forget_partition(topic, partition).await;
        info!(
            "{}-{}: this node is no longer a replica; removed its copy (WAL, {} archived segment(s), {} vector(s), local state)",
            topic, partition, removed, vectors
        );
        true
    }

    /// Partitions this node holds anything of: a WAL directory or archives.
    async fn held_partitions(&self) -> BTreeSet<(String, i32)> {
        let mut held: BTreeSet<(String, i32)> = self.wal_manager.local_partitions().into_iter().collect();
        for topic in self.archived_topics().await {
            if let Ok(parts) =
                chronik_storage::archive::archived_partitions(self.store.as_ref(), self.index.as_ref(), &topic).await
            {
                held.extend(parts.into_iter().map(|p| (topic.clone(), p)));
            }
        }
        held
    }

    /// Topics this node holds archives of: in the search catalogue or under
    /// the raw segment prefix.
    async fn archived_topics(&self) -> BTreeSet<String> {
        let mut topics = BTreeSet::new();
        if let Some(index) = &self.index {
            if let Ok(segments) = index.get_all_segments().await {
                topics.extend(segments.into_iter().map(|s| s.topic));
            }
        }
        match self.store.list("segments/").await {
            Ok(objects) => topics.extend(objects.into_iter().filter_map(|o| {
                let rest = o.key.strip_prefix("segments/")?;
                let (topic, after) = rest.split_once('/')?;
                // `segments/<topic>/<partition>/<file>`: raw segments only.
                after.split('/').next()?.parse::<i32>().ok()?;
                Some(topic.to_string())
            })),
            Err(e) => warn!("Deleted-topic sweep: cannot list raw segments: {}", e),
        }
        topics
    }
}

/// What both `previous` and `now` found: what a pass may remove.
fn confirmed<T: Clone + Ord + std::hash::Hash>(previous: &HashSet<T>, now: &HashSet<T>) -> Vec<T> {
    let mut out: Vec<T> = now.intersection(previous).cloned().collect();
    out.sort();
    out
}

/// Archived topics the catalog does not know, internal ones excluded.
async fn absent_topics(purge: &TopicPurge, metadata: &dyn MetadataStore) -> HashSet<String> {
    let mut absent = HashSet::new();
    for topic in purge.archived_topics().await {
        if topic.starts_with("__") {
            continue;
        }
        // Only a definite "no such topic" counts; an error is not absence.
        if matches!(metadata.get_topic(&topic).await, Ok(None)) {
            absent.insert(topic);
        }
    }
    absent
}

/// Whether the catalog assigns the partition, and not to `node_id`. Only a
/// definite answer counts: an error, an unknown partition or an empty replica
/// list is not "dropped".
async fn not_a_replica(metadata: &dyn MetadataStore, node_id: i32, topic: &str, partition: i32) -> bool {
    matches!(
        metadata.get_partition_replicas(topic, partition as u32).await,
        Ok(Some(replicas)) if !replicas.is_empty() && !replicas.contains(&node_id)
    )
}

/// Partitions this node holds a copy of that the catalog places elsewhere,
/// internal topics excluded.
async fn dropped_partitions(purge: &TopicPurge, metadata: &dyn MetadataStore, node_id: i32) -> HashSet<(String, i32)> {
    let mut dropped = HashSet::new();
    for (topic, partition) in purge.held_partitions().await {
        if topic.starts_with("__") {
            continue;
        }
        if not_a_replica(metadata, node_id, &topic, partition).await {
            dropped.insert((topic, partition));
        }
    }
    dropped
}

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// Start the sweep for archives of deleted topics and copies of partitions
/// this node is no longer a replica of (see module docs). `caught_up` says
/// whether this node's catalog is current enough to trust "this topic does
/// not exist" or "these replicas"; `node_id` is this node's id in a cluster
/// (`None` on a single node, whose copies are never moved away).
pub fn start_sweep(
    purge: TopicPurge,
    metadata: Arc<dyn MetadataStore>,
    caught_up: Arc<dyn Fn() -> bool + Send + Sync>,
    node_id: Option<i32>,
) {
    let enabled = std::env::var("CHRONIK_DELETED_TOPIC_SWEEP")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"))
        .unwrap_or(true);
    if !enabled {
        info!("Deleted-topic sweep off (CHRONIK_DELETED_TOPIC_SWEEP=false)");
        return;
    }
    let delay = Duration::from_secs(env_secs("CHRONIK_DELETED_TOPIC_SWEEP_DELAY_SECS", 300));
    let interval = Duration::from_secs(env_secs("CHRONIK_DELETED_TOPIC_SWEEP_INTERVAL_SECS", 1800).max(1));
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let mut previous: HashSet<String> = HashSet::new();
        let mut previous_dropped: HashSet<(String, i32)> = HashSet::new();
        loop {
            if caught_up() {
                let now = absent_topics(&purge, metadata.as_ref()).await;
                let doomed = confirmed(&previous, &now);
                if !doomed.is_empty() {
                    info!(
                        topics = doomed.len(),
                        "Deleted-topic sweep: removing what topics absent from the catalog on two passes left on this node"
                    );
                }
                for topic in &doomed {
                    purge.delete_unseen(topic).await;
                }
                // What was removed needs no second look; what is newly absent
                // waits for the next pass.
                previous = now.into_iter().filter(|t| !doomed.contains(t)).collect();

                if let Some(node_id) = node_id {
                    let now = dropped_partitions(&purge, metadata.as_ref(), node_id).await;
                    let doomed = confirmed(&previous_dropped, &now);
                    for (topic, partition) in &doomed {
                        let (metadata, caught_up) = (metadata.clone(), caught_up.clone());
                        purge
                            .purge_partition(topic, *partition, || async move {
                                caught_up() && not_a_replica(metadata.as_ref(), node_id, topic, *partition).await
                            })
                            .await;
                    }
                    previous_dropped = now.into_iter().filter(|k| !doomed.contains(k)).collect();
                }
            } else {
                // Behind the catalog: nothing seen now can be trusted, and
                // nothing seen before may be confirmed by a later pass alone.
                previous.clear();
                previous_dropped.clear();
            }
            tokio::time::sleep(interval).await;
        }
    });
    info!("✅ Deleted-topic sweep started (archives of topics the catalog no longer has, copies of partitions moved away)");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step of a purge that fails is tried again, waiting longer each time
    /// up to 30 s, until it succeeds; it is never given up on.
    #[tokio::test]
    async fn a_failed_purge_step_is_tried_again_until_it_succeeds() {
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let got = retrying("t", "list its archive", ms(10), ms(300), || {
            let n = tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { if n < 7 { Err(format!("store down ({n})")) } else { Ok(vec![0, 3]) } }
        })
        .await;
        assert_eq!(got, vec![0, 3]);
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 8);
        // 10 + 20 + 40 + 80 + 160 + 300 + 300 ms.
        let waited = started.elapsed();
        assert!(waited >= ms(910) && waited < ms(2000), "waited {waited:?}");
    }

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_topics_absent_on_two_passes_are_confirmed() {
        assert!(confirmed(&set(&[]), &set(&["a", "b"])).is_empty(), "first sighting waits");
        assert_eq!(confirmed(&set(&["a", "b"]), &set(&["b", "c"])), vec!["b".to_string()]);
        assert!(confirmed(&set(&["a"]), &set(&[])).is_empty(), "back in the catalog: kept");
    }
}
