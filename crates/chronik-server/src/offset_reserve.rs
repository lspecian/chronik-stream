//! An offset is handed out once, also across the loss of a node's disk.
//!
//! With a remote object store a blank node is restored from the bucket
//! (`metadata_dr`). Its log then ends where its archive does: records that
//! were acknowledged and not yet archived went with the disk. Left at that,
//! the next record produced takes the offset of a lost one, and a consumer
//! that read offset N before the loss finds another record there after it.
//!
//! So a node assigns offsets only below a **reserve** it has stored in the
//! bucket first (`dr/offsets/node-<id>.img`: per partition, one past the
//! highest offset it may assign). Single node only: a whole cluster restored
//! at once has replicas whose archives end at different offsets, which a
//! resume point alone does not reconcile (see docs/DISASTER_RECOVERY.md). The reserve is raised ahead of the log, a
//! step at a time, in the background; a write that would pass it waits for the
//! raise. A restore reads every node's reserves and continues each partition
//! at the highest: above every offset any node handed out. What is left
//! between the archive's end and that point is a gap in the offsets, never a
//! second record.
//!
//! The step adapts to the write rate so a raise is needed about twice a
//! minute at most: a partition raised again within [`FAST`] takes four times
//! the step, one left alone for [`SLOW`] half of it.
//!
//! A partition nothing was written to for `CHRONIK_OFFSET_RESERVE_SETTLE_SECS`
//! has its reserve lowered to its log end (**settled**): a restore then
//! continues it exactly where its log ended, and a quiet partition whose
//! records were all archived comes back without a gap. Its next write waits
//! for a raise.
//!
//! When the store cannot be written for [`OffsetReserve::max_wait`], writes go
//! on without the reserve (the store being down must not stop produce), the
//! node says so at ERROR, and `chronik_offset_reserve_unprotected` reads 1
//! until a raise succeeds again.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chronik_storage::ObjectStoreTrait;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::metadata_dr::{decode_image, encode_image, get_image, ImageHeader};

/// Smallest and first step: how far past the log a raise reserves.
pub const MIN_STEP: i64 = 100_000;
const MAX_STEP: i64 = 1 << 32;
/// A partition raised again sooner than this was given too small a step.
const FAST: Duration = Duration::from_secs(30);
/// A partition not raised for this long was given too large a one.
const SLOW: Duration = Duration::from_secs(600);
/// Between attempts while the store refuses the write.
const RETRY: Duration = Duration::from_secs(1);

/// Written by a restore, relative to the data directory: the offsets each
/// partition continues at. Applied and removed by the first boot that follows.
pub const RESTORED_FLOORS_FILE: &str = "metadata_wal/restored-offset-floors.json";

pub fn offsets_key(node_id: u64) -> String {
    format!("dr/offsets/node-{node_id}.img")
}

fn settle_after_from_env() -> Duration {
    let secs = std::env::var("CHRONIK_OFFSET_RESERVE_SETTLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60);
    Duration::from_secs(secs.max(1))
}

/// One past the last offset of a partition's log on this node, if it has one.
pub type LogEnd = Box<dyn Fn(&str, i32) -> Option<i64> + Send + Sync>;

fn max_wait_from_env() -> Duration {
    let ms = std::env::var("CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(10_000);
    Duration::from_millis(ms)
}

/// What the object holds: `(topic, partition, reserve)`.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Reserves {
    pub partitions: Vec<(String, i32, i64)>,
}

impl Reserves {
    fn decode(payload: &[u8]) -> Result<Self> {
        serde_json::from_slice(payload).context("offset reserves")
    }

    fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("offset reserves serialize")
    }

    /// Keep, per partition, the highest of both.
    pub fn merge(&mut self, other: Reserves) {
        let mut by_partition: BTreeMap<(String, i32), i64> =
            self.partitions.drain(..).map(|(t, p, o)| ((t, p), o)).collect();
        for (topic, partition, offset) in other.partitions {
            let slot = by_partition.entry((topic, partition)).or_insert(offset);
            *slot = (*slot).max(offset);
        }
        self.partitions = by_partition.into_iter().map(|((t, p), o)| (t, p, o)).collect();
    }
}

struct Slot {
    /// One past the highest offset that may be assigned: stored in the bucket.
    reserved: AtomicI64,
    /// The highest end a writer asked for when the reserve was close, until a
    /// raise has covered it (0: nothing asked).
    wanted: AtomicI64,
    /// The highest end any writer was let through with, set before it reads
    /// `reserved` (see `settle`).
    admitted: AtomicI64,
    /// When a writer last came, in ms since the reserve started.
    last_admit_ms: AtomicU64,
    step: AtomicI64,
    raised_at: std::sync::Mutex<Option<Instant>>,
}

impl Slot {
    fn new(reserved: i64) -> Self {
        Self {
            reserved: AtomicI64::new(reserved),
            wanted: AtomicI64::new(0),
            admitted: AtomicI64::new(0),
            last_admit_ms: AtomicU64::new(0),
            step: AtomicI64::new(MIN_STEP),
            raised_at: std::sync::Mutex::new(None),
        }
    }

    /// The reserve and step to store next and the request they answer, when a
    /// writer asked: the log is within half a step of the reserve, or past it.
    fn plan(&self, now: Instant) -> Option<(i64, i64, i64)> {
        let reserved = self.reserved.load(Ordering::Acquire);
        let wanted = self.wanted.load(Ordering::Acquire);
        let step = self.step.load(Ordering::Acquire);
        if wanted == 0 || wanted <= reserved - step / 2 {
            return None;
        }
        let since = self.raised_at.lock().unwrap().map(|at| now.saturating_duration_since(at));
        let step = match since {
            Some(elapsed) if elapsed < FAST => (step * 4).min(MAX_STEP),
            Some(elapsed) if elapsed > SLOW => (step / 2).max(MIN_STEP),
            _ => step,
        };
        Some((wanted.max(reserved) + step, step, wanted))
    }

    /// Lower the reserve to the log end `log_end` of a partition no writer is
    /// in. Returns the new reserve.
    ///
    /// A writer announces its end in `admitted` and then reads `reserved`;
    /// this lowers `reserved` and then reads `admitted`. One of the two sees
    /// the other: either the writer finds the lowered reserve and waits for a
    /// raise, or this finds the writer and puts the reserve back.
    fn settle(&self, log_end: i64) -> Option<i64> {
        let reserved = self.reserved.load(Ordering::SeqCst);
        let end = log_end.max(self.admitted.load(Ordering::SeqCst));
        if end <= 0 || reserved <= end {
            return None;
        }
        if self.reserved.compare_exchange(reserved, end, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return None;
        }
        if self.admitted.load(Ordering::SeqCst) > end {
            self.reserved.fetch_max(reserved, Ordering::SeqCst);
            return None;
        }
        // The raise that follows answers the pause, not a step that was too
        // small: it keeps the step.
        *self.raised_at.lock().unwrap() = None;
        Some(end)
    }
}

pub struct OffsetReserve {
    store: Arc<dyn ObjectStoreTrait>,
    node_id: u64,
    incarnation: String,
    partitions: DashMap<(String, i32), Arc<Slot>>,
    /// Wakes the task that raises.
    wake: tokio::sync::Notify,
    /// Wakes the writers waiting for a raise.
    raised: tokio::sync::Notify,
    /// A partition was forgotten: the object lists one too many.
    stale: AtomicBool,
    /// The store could not be written in time (or the object under this
    /// node's key is another incarnation's): writers do not wait.
    unprotected: AtomicBool,
    max_wait: Duration,
    settle_after: Duration,
    log_end: LogEnd,
    started: Instant,
    /// What this node stored before has been taken over (see `adopt`).
    adopted: AtomicBool,
    /// One store at a time: the task's and the one at shutdown.
    storing: tokio::sync::Mutex<()>,
}

impl OffsetReserve {
    /// Start reserving for this node. Writers wait from the first write on.
    pub fn spawn(store: Arc<dyn ObjectStoreTrait>, node_id: u64, incarnation: String, log_end: LogEnd) -> Arc<Self> {
        let reserve =
            Arc::new(Self::new(store, node_id, incarnation, max_wait_from_env(), settle_after_from_env(), log_end));
        let task = Arc::clone(&reserve);
        tokio::spawn(async move { task.run().await });
        reserve
    }

    fn new(
        store: Arc<dyn ObjectStoreTrait>,
        node_id: u64,
        incarnation: String,
        max_wait: Duration,
        settle_after: Duration,
        log_end: LogEnd,
    ) -> Self {
        Self {
            store,
            node_id,
            incarnation,
            partitions: DashMap::new(),
            wake: tokio::sync::Notify::new(),
            raised: tokio::sync::Notify::new(),
            stale: AtomicBool::new(false),
            unprotected: AtomicBool::new(false),
            max_wait,
            settle_after,
            log_end,
            started: Instant::now(),
            adopted: AtomicBool::new(false),
            storing: tokio::sync::Mutex::new(()),
        }
    }

    fn slot(&self, topic: &str, partition: i32) -> Arc<Slot> {
        let key = (topic.to_string(), partition);
        if let Some(slot) = self.partitions.get(&key) {
            return Arc::clone(slot.value());
        }
        Arc::clone(self.partitions.entry(key).or_insert_with(|| Arc::new(Slot::new(0))).value())
    }

    /// Before offsets up to `end` (exclusive) are assigned in a partition:
    /// returns once the stored reserve covers them, or once waiting for the
    /// store has taken [`Self::max_wait`].
    pub async fn admit(&self, topic: &str, partition: i32, end: i64) {
        let slot = self.slot(topic, partition);
        // Announced before the reserve is read: see `Slot::settle`.
        slot.admitted.fetch_max(end, Ordering::SeqCst);
        slot.last_admit_ms.store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
        let reserved = slot.reserved.load(Ordering::SeqCst);
        if end <= reserved - slot.step.load(Ordering::Acquire) / 2 {
            return;
        }
        slot.wanted.fetch_max(end, Ordering::AcqRel);
        self.wake.notify_one();
        if end <= reserved || self.unprotected.load(Ordering::Acquire) {
            return;
        }
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + self.max_wait;
        loop {
            let raised = self.raised.notified();
            tokio::pin!(raised);
            raised.as_mut().enable();
            if end <= slot.reserved.load(Ordering::SeqCst) || self.unprotected.load(Ordering::Acquire) {
                break;
            }
            if tokio::time::timeout_at(deadline, raised).await.is_err() {
                self.go_unprotected(&format!(
                    "the object store took no offset reserve for {} s",
                    self.max_wait.as_secs_f32()
                ));
                break;
            }
        }
        chronik_monitoring::MetricsRecorder::record_offset_reserve_wait(started.elapsed().as_millis() as u64);
    }

    fn go_unprotected(&self, why: &str) {
        if !self.unprotected.swap(true, Ordering::AcqRel) {
            error!(
                "Offset reserve: {why}. Writes go on without it: if this node's disk is lost before the \
                 store takes one again, offsets above the last stored reserve can be handed out twice \
                 after a restore."
            );
            chronik_monitoring::MetricsRecorder::set_offset_reserve_unprotected(true);
            self.raised.notify_waiters();
        }
    }

    /// The partition is gone from this node (deleted, or its copy dropped).
    pub fn forget_partition(&self, topic: &str, partition: i32) {
        if self.partitions.remove(&(topic.to_string(), partition)).is_some() {
            self.stale.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }

    pub fn forget_topic(&self, topic: &str) {
        let before = self.partitions.len();
        self.partitions.retain(|key, _| key.0 != topic);
        if self.partitions.len() != before {
            self.stale.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }

    /// The reserve stored for a partition (0: none).
    pub fn reserved(&self, topic: &str, partition: i32) -> i64 {
        self.partitions
            .get(&(topic.to_string(), partition))
            .map(|slot| slot.reserved.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// At a graceful stop, once nothing is written any more: every reserve
    /// down to its log end, so a restore from here leaves no gap.
    pub async fn settle_all(&self) {
        match self.store_reserves(true).await {
            Ok(true) => {}
            Ok(false) => {}
            Err(e) => warn!("Offset reserve: could not be settled at shutdown: {e:#}"),
        }
    }

    /// Adopt if needed, then store. `false`: another incarnation's object is
    /// under this node's key.
    async fn store_reserves(&self, settle_all: bool) -> Result<bool> {
        let _one = self.storing.lock().await;
        if !self.adopted.load(Ordering::Acquire) {
            if !self.adopt().await? {
                return Ok(false);
            }
            self.adopted.store(true, Ordering::Release);
        }
        self.raise(settle_all).await.map(|()| true)
    }

    async fn run(self: Arc<Self>) {
        let mut failing = false;
        // Idle partitions are settled on a timer; raises are asked for.
        let tick = (self.settle_after / 4).clamp(Duration::from_millis(250), Duration::from_secs(15));
        loop {
            let _ = tokio::time::timeout(tick, self.wake.notified()).await;
            loop {
                match self.store_reserves(false).await {
                    Ok(true) => {
                        if failing || self.unprotected.swap(false, Ordering::AcqRel) {
                            info!("Offset reserve: stored in the object store again");
                            chronik_monitoring::MetricsRecorder::set_offset_reserve_unprotected(false);
                        }
                        failing = false;
                        self.raised.notify_waiters();
                        break;
                    }
                    Ok(false) => {
                        // Another incarnation's backup is under this node's
                        // keys: `metadata_dr::Uploader` says what to do about it.
                        self.go_unprotected(&format!(
                            "{} belongs to another catalog incarnation and is left alone",
                            offsets_key(self.node_id)
                        ));
                        return;
                    }
                    Err(e) => {
                        if !failing {
                            warn!("Offset reserve: could not be stored (retrying): {e:#}");
                            failing = true;
                        }
                        tokio::time::sleep(RETRY).await;
                    }
                }
            }
        }
    }

    /// Take over what this node stored before (a restart, or a restore that
    /// continues the incarnation). `false`: the object is another
    /// incarnation's.
    async fn adopt(&self) -> Result<bool> {
        let key = offsets_key(self.node_id);
        let Some(bytes) = get_image(self.store.as_ref(), &key).await? else {
            return Ok(true);
        };
        let (header, payload) = decode_image(&bytes).with_context(|| format!("existing {key}"))?;
        if header.kind != "offsets" {
            bail!("{key} is a {} image, not offset reserves", header.kind);
        }
        if header.incarnation != self.incarnation {
            return Ok(false);
        }
        for (topic, partition, reserved) in Reserves::decode(payload)?.partitions {
            self.slot(&topic, partition).reserved.fetch_max(reserved, Ordering::AcqRel);
        }
        Ok(true)
    }

    /// Store the reserves of every partition: raised where the log is close,
    /// lowered to the log end where nothing was written for a while.
    async fn raise(&self, settle_all: bool) -> Result<()> {
        let now = Instant::now();
        let now_ms = self.started.elapsed().as_millis() as u64;
        let settle_ms = self.settle_after.as_millis() as u64;
        let mut changed = self.stale.swap(false, Ordering::AcqRel);
        let mut raises = Vec::new();
        let mut reserves = Reserves::default();
        for entry in self.partitions.iter() {
            let (topic, partition) = entry.key();
            let slot = entry.value();
            let reserved = match slot.plan(now) {
                Some((reserved, step, wanted)) => {
                    raises.push((Arc::clone(slot), reserved, step, wanted));
                    reserved
                }
                None => {
                    let idle = settle_all
                        || now_ms.saturating_sub(slot.last_admit_ms.load(Ordering::Relaxed)) >= settle_ms;
                    let settled = if idle {
                        slot.settle((self.log_end)(topic, *partition).unwrap_or(0))
                    } else {
                        None
                    };
                    changed |= settled.is_some();
                    settled.unwrap_or_else(|| slot.reserved.load(Ordering::SeqCst))
                }
            };
            if reserved > 0 {
                reserves.partitions.push((topic.clone(), *partition, reserved));
            }
        }
        if raises.is_empty() && !changed {
            return Ok(());
        }
        reserves.partitions.sort();
        let header = ImageHeader {
            kind: "offsets".into(),
            node_id: self.node_id,
            index: 0,
            term: 0,
            created_ms: chrono::Utc::now().timestamp_millis(),
            version: env!("CARGO_PKG_VERSION").into(),
            incarnation: self.incarnation.clone(),
        };
        let stored = self.store.put(&offsets_key(self.node_id), encode_image(&header, &reserves.encode())).await;
        if let Err(e) = stored {
            // What was settled or forgotten is still to be stored.
            if changed {
                self.stale.store(true, Ordering::Release);
            }
            bail!("writing {}: {e}", offsets_key(self.node_id));
        }
        for (slot, reserved, step, wanted) in raises {
            slot.step.store(step, Ordering::Release);
            *slot.raised_at.lock().unwrap() = Some(now);
            slot.reserved.fetch_max(reserved, Ordering::SeqCst);
            // Answered, unless a writer has asked for more meanwhile (it woke
            // this task again).
            let _ = slot.wanted.compare_exchange(wanted, 0, Ordering::AcqRel, Ordering::Acquire);
        }
        chronik_monitoring::MetricsRecorder::record_offset_reserve_upload();
        Ok(())
    }
}

/// At a restore: the reserves of every node in `candidates` that belong to
/// `incarnation`, the highest per partition, written to
/// [`RESTORED_FLOORS_FILE`] (also when there are none: the file tells the
/// first boot that a restore happened).
pub async fn save_restored_floors(
    store: &dyn ObjectStoreTrait,
    data_dir: &Path,
    candidates: &[u64],
    incarnation: &str,
) -> Result<usize> {
    let mut floors = Reserves::default();
    for id in candidates {
        let key = offsets_key(*id);
        let Some(bytes) = get_image(store, &key).await? else {
            continue;
        };
        let (header, payload) = decode_image(&bytes).with_context(|| key.clone())?;
        if header.kind != "offsets" {
            bail!("{key} is a {} image, not offset reserves", header.kind);
        }
        if header.incarnation != incarnation {
            warn!("{key} belongs to another catalog incarnation ({}); not used", header.incarnation);
            continue;
        }
        floors.merge(Reserves::decode(payload)?);
    }
    let path = data_dir.join(RESTORED_FLOORS_FILE);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    chronik_common::durable::write(&path, &floors.encode()).with_context(|| format!("writing {}", path.display()))?;
    Ok(floors.partitions.len())
}

/// The floors a restore left, if this is the first boot after one.
pub fn restored_floors(data_dir: &Path) -> Result<Option<Reserves>> {
    let path = data_dir.join(RESTORED_FLOORS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(Reserves::decode(&bytes).with_context(|| format!("reading {}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn clear_restored_floors(data_dir: &Path) -> Result<()> {
    let path = data_dir.join(RESTORED_FLOORS_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronik_storage::object_store::{ObjectStoreConfig, ObjectStoreFactory, StorageBackend};

    async fn local_store(dir: &Path) -> Arc<dyn ObjectStoreTrait> {
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.to_string_lossy().into_owned() },
            ..ObjectStoreConfig::default()
        };
        Arc::from(ObjectStoreFactory::create(config).await.unwrap())
    }

    fn reserve(store: &Arc<dyn ObjectStoreTrait>, incarnation: &str, max_wait_ms: u64) -> Arc<OffsetReserve> {
        reserve_settling(store, incarnation, max_wait_ms, Duration::from_secs(3600), Box::new(|_, _| None))
    }

    fn reserve_settling(
        store: &Arc<dyn ObjectStoreTrait>,
        incarnation: &str,
        max_wait_ms: u64,
        settle_after: Duration,
        log_end: LogEnd,
    ) -> Arc<OffsetReserve> {
        let reserve = Arc::new(OffsetReserve::new(
            Arc::clone(store),
            1,
            incarnation.into(),
            Duration::from_millis(max_wait_ms),
            settle_after,
            log_end,
        ));
        let task = Arc::clone(&reserve);
        tokio::spawn(async move { task.run().await });
        reserve
    }

    async fn stored(store: &Arc<dyn ObjectStoreTrait>) -> Reserves {
        let bytes = get_image(store.as_ref(), &offsets_key(1)).await.unwrap().expect("reserves stored");
        let (_, payload) = decode_image(&bytes).unwrap();
        Reserves::decode(payload).unwrap()
    }

    #[tokio::test]
    async fn an_offset_is_assigned_only_below_the_stored_reserve() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let r = reserve(&store, "a", 5_000);

        // The first write waits for the first reserve.
        r.admit("t", 0, 10).await;
        assert_eq!(r.reserved("t", 0), 10 + MIN_STEP);
        assert_eq!(stored(&store).await.partitions, vec![("t".to_string(), 0, 10 + MIN_STEP)]);

        // Well inside it: nothing is stored.
        r.admit("t", 0, 1_000).await;
        assert_eq!(r.reserved("t", 0), 10 + MIN_STEP);

        // Past it: the write returns only once the store holds a higher one,
        // and a raise this soon after the last takes four steps.
        let end = 10 + MIN_STEP + 5;
        r.admit("t", 0, end).await;
        assert_eq!(r.reserved("t", 0), end + 4 * MIN_STEP);
        assert_eq!(stored(&store).await.partitions, vec![("t".to_string(), 0, end + 4 * MIN_STEP)]);
    }

    #[tokio::test]
    async fn a_restart_continues_from_what_was_stored_and_a_forgotten_partition_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let first = reserve(&store, "a", 5_000);
        first.admit("t", 0, 500).await;
        first.admit("u", 3, 7).await;
        drop(first);

        // A new process: writing one partition keeps the other's reserve.
        let second = reserve(&store, "a", 5_000);
        second.admit("u", 3, 8).await;
        assert_eq!(second.reserved("t", 0), 500 + MIN_STEP, "adopted from the object");
        assert_eq!(second.reserved("u", 3), 7 + MIN_STEP, "8 is inside the stored reserve");

        second.forget_topic("t");
        for _ in 0..100 {
            if stored(&store).await.partitions.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(stored(&store).await.partitions, vec![("u".to_string(), 3, 7 + MIN_STEP)]);
    }

    #[tokio::test]
    async fn an_idle_partition_settles_at_its_log_end_and_its_next_write_raises_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let r = reserve_settling(&store, "a", 5_000, Duration::from_secs(1), Box::new(|_, _| Some(40)));
        r.admit("t", 0, 40).await;
        assert_eq!(r.reserved("t", 0), 40 + MIN_STEP);

        // Nothing written for the settle time: the reserve is the log end,
        // in memory and in the store.
        for _ in 0..200 {
            if r.reserved("t", 0) == 40 && stored(&store).await.partitions == vec![("t".to_string(), 0, 40)] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(r.reserved("t", 0), 40);
        assert_eq!(stored(&store).await.partitions, vec![("t".to_string(), 0, 40)]);

        // It stays there: nobody asked for more.
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(r.reserved("t", 0), 40);

        // The next write is let through only above a stored reserve again,
        // with the step it had: the pause is no sign of a step too small.
        r.admit("t", 0, 41).await;
        assert_eq!(r.reserved("t", 0), 41 + MIN_STEP);
        assert_eq!(stored(&store).await.partitions[0].2, r.reserved("t", 0));
    }

    #[tokio::test]
    async fn a_graceful_stop_settles_every_partition() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let r = reserve_settling(&store, "a", 5_000, Duration::from_secs(3600), Box::new(|_, p| Some(10 + p as i64)));
        r.admit("t", 0, 10).await;
        r.admit("t", 1, 11).await;
        assert_eq!(r.reserved("t", 1), 11 + MIN_STEP);
        r.settle_all().await;
        assert_eq!(stored(&store).await.partitions, vec![("t".to_string(), 0, 10), ("t".to_string(), 1, 11)]);
    }

    #[test]
    fn settling_gives_way_to_a_writer() {
        let slot = Slot::new(1_000);
        // A writer announced an end above the log end the settle was given.
        slot.admitted.store(700, Ordering::SeqCst);
        assert_eq!(slot.settle(500), Some(700));
        assert_eq!(slot.reserved.load(Ordering::SeqCst), 700);
        // Already at (or below) the end: nothing to lower.
        assert_eq!(slot.settle(700), None);
        assert_eq!(slot.settle(900), None);
        assert_eq!(slot.reserved.load(Ordering::SeqCst), 700);
        // No log on this node and nothing admitted: left alone.
        let unknown = Slot::new(1_000);
        assert_eq!(unknown.settle(0), None);
        assert_eq!(unknown.reserved.load(Ordering::SeqCst), 1_000);
    }

    #[tokio::test]
    async fn another_incarnations_reserves_are_left_alone_and_writes_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let old = reserve(&store, "old", 5_000);
        old.admit("t", 0, 500).await;

        let blank = reserve(&store, "new", 5_000);
        tokio::time::timeout(Duration::from_secs(4), blank.admit("t", 0, 5)).await.expect("not held up");
        assert_eq!(blank.reserved("t", 0), 0);
        assert_eq!(stored(&store).await.partitions, vec![("t".to_string(), 0, 500 + MIN_STEP)], "the backup is intact");
    }

    #[tokio::test]
    async fn a_restore_continues_at_the_highest_reserve_of_any_node() {
        let dir = tempfile::tempdir().unwrap();
        let store = local_store(dir.path()).await;
        let put = |node: u64, incarnation: &str, partitions: Vec<(String, i32, i64)>| {
            let header = ImageHeader {
                kind: "offsets".into(),
                node_id: node,
                index: 0,
                term: 0,
                created_ms: 0,
                version: String::new(),
                incarnation: incarnation.into(),
            };
            let bytes = encode_image(&header, &Reserves { partitions }.encode());
            let store = Arc::clone(&store);
            async move { store.put(&offsets_key(node), bytes).await.unwrap() }
        };
        put(1, "a", vec![("t".into(), 0, 100), ("t".into(), 1, 900)]).await;
        put(2, "a", vec![("t".into(), 0, 700)]).await;
        put(3, "other", vec![("t".into(), 0, 9_999)]).await;

        let data = tempfile::tempdir().unwrap();
        assert_eq!(save_restored_floors(store.as_ref(), data.path(), &[1, 2, 3, 4], "a").await.unwrap(), 2);
        let floors = restored_floors(data.path()).unwrap().expect("written");
        assert_eq!(floors.partitions, vec![("t".to_string(), 0, 700), ("t".to_string(), 1, 900)]);
        clear_restored_floors(data.path()).unwrap();
        assert!(restored_floors(data.path()).unwrap().is_none());
    }
}
