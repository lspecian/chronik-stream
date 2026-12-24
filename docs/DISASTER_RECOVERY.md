# Disaster Recovery Guide

With a remote object store (S3, GCS or Azure), a node whose data directory is
lost, or a whole cluster, can be brought back from the bucket: topics, partition
assignments, topic configs, ACLs, SCRAM users, consumer offsets and groups, and
every archived record.

On a local object store (`OBJECT_STORE_BACKEND=local` or unset) there is nothing
to recover from: the "bucket" is on the same disk. Disaster-recovery uploads
are off there.

## What is in the bucket

| Object | What | Written |
|--------|------|---------|
| `segments/<topic>/<partition>/…` | Archived records (raw segments) | When a WAL segment is sealed and indexed |
| Tantivy archives | Full-text indexes of archived records (searchable topics) | Same |
| `columnar/…` | Parquet files, only with `CHRONIK_COLUMNAR_USE_OBJECT_STORE=true` | Same |
| `dr/catalog/node-<id>.img` | The cluster catalog: topics, assignments, configs, ACLs, SCRAM users, brokers; with the Raft index it was applied through | When the applied index moves, checked every `CHRONIK_DR_UPLOAD_INTERVAL_SECS` (default 60) |
| `dr/offsets/node-<id>.img` | Per partition, the offset this node will not assign past before storing a higher one (see below) | Before the log reaches it |
| `dr/local/node-<id>.img` | The node's local metadata: consumer offsets and groups, segment and Parquet records, watermarks, transactions, producer ids | When it changes, same interval |

All keys are under the store's prefix (`S3_PREFIX`, `GCS_PREFIX`,
`AZURE_PREFIX`). In a cluster each node's data (raw segments, search archives,
Parquet) lives under `<prefix>/node-<id>/`, its own replica, written and
deleted only by that node; the images above stay at the shared prefix, where a
restore reads every node's. The images are snapshots of state, a few MB, not logs: the
node-local metadata WAL is never uploaded (on a long-running node it reaches
gigabytes).

Each node uploads only while it is caught up with the catalog leader, and only
images of its own **incarnation**: a node that founded an empty catalog has a
new one; a restored node continues the incarnation of the image it was restored
from. A node never overwrites an image of another incarnation. A blank node
started against the bucket of a lost cluster without restoring logs:

```
Disaster recovery uploads paused: dr/catalog/node-1.img belongs to another catalog incarnation (…)
```

and leaves the backup alone. To start a new cluster on purpose, use a new
prefix (or delete the `dr/` objects).

## What is restored

Restore runs before the catalog starts, and only when the node's data directory
is blank (no `catalog-raft/`, no `metadata_wal/`). `CHRONIK_DR_RESTORE`
decides:

| Value | Single node | Cluster node |
|-------|-------------|--------------|
| unset / `auto` | restores | never restores (logs how to) |
| `true` | restores; fails if the bucket has no image | restores; fails if the bucket has no image |
| `false` | never | never |

A restore installs the catalog image as the node's first Raft snapshot (at the
image's index and term), writes the local image as
`metadata_wal/base-state.json.gz` (the base the metadata WAL replays on top of
at every boot), and logs:

```
Restored from the object store: catalog of node 3 at index 16 (term 2, 3 topics, taken …); local state of node 1 (taken …)
```

On the first boot after a restore, Parquet records whose files did not survive
(local Parquet files died with the disk) are dropped, and columnar catch-up
rewrites those ranges from the archive (`CHRONIK_COLUMNAR_CATCHUP_DELAY_SECS`
after boot). Until it has, `/_sql` is missing those rows. Vector indexes are
local too; vector catch-up re-embeds archived records, which costs embedding
API calls on large topics.

### What is lost, and what the offsets do

Records not yet archived are lost with the disk, as anything not yet in the
bucket is. A record is archived once its WAL segment is sealed (at
`CHRONIK_WAL_ROTATION_SIZE`, or 30 s after the partition's last segment was
opened) and the indexer's next run, every 30 s, has taken it: about a minute
of records at most on a quiet partition, less on a busy one.

On a single node, no offset is handed out twice. The node assigns offsets only below a **reserve**
it has stored in the bucket first (`dr/offsets/node-<id>.img`, per partition;
raised in the background as the log approaches it, by at least 100,000
offsets and by more on a busy partition, so a raise is needed about twice a
minute at most; a whole cluster restored at once is under Known limits). A partition nothing was written to for
`CHRONIK_OFFSET_RESERVE_SETTLE_SECS` (default 60) has its reserve lowered to
its log end, and a graceful stop lowers every partition's; the next write
to such a partition, like the first write to a new one, waits for one PUT. A restore continues each partition at the highest of its
reserve, the recorded high watermark and the archive's end. So after a restore:

- a partition that was quiet and archived continues exactly where it ended,
  with no gap, and nothing is reported for it;

- for the others, the first boot names the offsets that went with the disk:

  ```
  orders-0: restored from the object store, which holds its records up to offset 5000. Offsets 5000..108000 were handed out or reserved before the disk was lost (…): records acknowledged there are lost. New records continue at offset 108000, so no offset is used twice.
  ```

- a consumer that had read past the archive's end continues with the new
  records; one reading from the start sees a gap in the offsets there, as it
  does on a compacted topic, never another record at an offset it has seen.
  Lag reported for the partition includes the gap until consumers pass it.

When the object store cannot be written, a write that needs a higher reserve
waits `CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS` (default 10000) and then goes on
without it: an outage of the store does not stop produce. The node says so at
ERROR, `chronik_offset_reserve_unprotected` reads 1 until a reserve is stored
again, and a disk lost in that window can reuse the offsets handed out during
it. Metrics: `chronik_offset_reserve_uploads_total`,
`chronik_offset_reserve_wait_ms_total`.

## Procedures

### A single node lost its disk

Give it an empty data directory with the same object-store configuration and
start it. It restores automatically.

### One node of a running cluster lost its disk

Do **not** restore it from the bucket: its peers hold a newer catalog, and a
node that comes back with an older log is refused ("this node lost raft state
it had acknowledged"). Recover it from the cluster instead:

```bash
chronik-server cluster remove-node 3 --force --config cluster.toml
chronik-server cluster add-node 3 --kafka … --wal … --raft … --config cluster.toml
CHRONIK_CLUSTER_JOIN=true chronik-server start --config node3.toml   # empty data dir
```

The leader sends it the catalog; its partitions re-replicate from the other
replicas.

### The whole cluster lost its disks

Start **every** node with empty data directories, the same object-store
configuration, and `CHRONIK_DR_RESTORE=true`. Each node reads the catalog
images of the configured nodes and picks the same one (highest index, then
term, then node id), so all of them found the cluster on one catalog; each
loads its own local image. Remove `CHRONIK_DR_RESTORE` afterwards (it does
nothing on a non-blank directory, but `auto` is the safe default).

The node ids must be those of the lost cluster (local images are per node id).

## Known limits

- **A whole cluster restored at once** (`CHRONIK_DR_RESTORE=true` on every
  node) has no offset reserve: each replica comes back with its own archive,
  which ends at a different offset on each, and continues at the high
  watermark its backup recorded (up to an upload interval old). Records
  acknowledged after that and not archived are lost and their offsets are
  handed out again; a replica whose archive ends below the leader's is not
  filled in from it. Restore a cluster that was writing when it was lost only
  as a last resort, and check the replicas against each other afterwards.
- Parquet files and vector indexes are local unless
  `CHRONIK_COLUMNAR_USE_OBJECT_STORE=true`; they are rebuilt from the archive
  after a restore (see above).
- There is no point-in-time restore: the bucket holds the latest image of each
  node.

## Verifying

- `tests/cluster/e2e/dr_restore.sh`: one node; data directory deleted; topics,
  config, consumer offsets, every record (byte for byte), `/_sql` after
  catch-up; a control run with `CHRONIK_DR_RESTORE=false` proves the restore
  did it and that the blank node does not overwrite the backup.
- `tests/cluster/e2e/dr_cluster_restore.sh`: three nodes; every data directory
  deleted; a control run without the flag; then restored with
  `CHRONIK_DR_RESTORE=true`: the same image on every node, topics, config,
  SCRAM logins, records, offsets, acks=all writes and full ISR.
- `tests/cluster/e2e/s3_roundtrip.sh`: archived records are read back from S3
  and not at all with the bucket stopped.
