# Archives built from the hot index

Status: approved 2026-12-16; in progress on `feat/archive-from-hot`.

## Goal

Index every record once. Today a searchable record is analyzed twice: by the
hot index when it is produced, and again by the WAL indexer when its WAL
segment is sealed and turned into an archive. The proposal: the hot index
writes its segments in the archive's format, and an archive is made by merging
the hot index's segments for the sealed range, without analyzing the text again.

## What we measured

Throwaway test (branch `exp/archive-from-hot`, never merged), dell-2 idle,
SearchBench records as `searchbench-load` produces them, three runs each.
CPU-seconds per archive:

| | 300K records | 1.2M records |
|---|---:|---:|
| Today: hot index | 5.4–5.9 | 22.7–23.0 |
| Today: archive built from the records | 6.0–6.5 | 26.6–28.9 |
| **Today, total** | **~11.8** | **~50** |
| New: hot index in the archive's format | 6.6–6.7 | 27.3–28.0 |
| New: hand-off (merge into an archive) | 0.9 | 3.2 |
| **New, total** | **~7.5** | **~31** |

About 37% less indexing CPU. In the 100M-record load (325 archives of ~300K
records) that is ~1,400 of 6,631 CPU-seconds, about 21% of the load, which is
CPU-bound while it produces.

The archives were equivalent: same document count, same counts for five test
terms, sorted newest first. The merged one was a single segment (today: 2–4)
and 5% smaller.

The archive format costs the hot index 15–20% more (records sorted by offset at
each commit, stored records in zstd); that is included above.

## Today

```
produce ──► WAL ──► (async) hot index: own schema, RAM, commit every 100–500 ms
                │
                └─ segment sealed ──► WAL indexer: read records, build archive
                                       (2 threads, 256 MB), upload, catalogue,
                                       notify hot index ──► hot trims archived
```

The hot index (`chronik-search/src/hot_text_index.rs`) has its own schema
(`offset`, `timestamp` in ms, `key` STRING, `_stored_value` text, ...). The
archive schema is `SchemaFields` in `chronik-storage/src/tantivy_segment.rs`
(`_offset`, `_ts` in seconds, `_value` bytes, the Kafka batch fields). Search
code handles both shapes (`resolve_field`, `hot_hit_to_es_hit`, the "plain-style
schema" branches in `handlers.rs` and `ranking.rs`).

## Proposed

```
produce ──► WAL ──► (async) hot index: ARCHIVE schema + settings, RAM, same commits
                │
                └─ segment sealed ──► WAL indexer, for a partition this node leads:
                                       hand-off: merge the hot segments that hold
                                       [base, last], dropping other offsets
                                       ──► same tar, term filter, upload, catalogue,
                                       notify ──► hot trims archived (unchanged)
                                       otherwise, or if the hot index lacks any
                                       offset of the range: build from the WAL
                                       (today's code, unchanged)
```

### 1. The hot index writes the archive's format

- `HotPartitionIndex` creates its index with `SchemaFields::build_schema()` and
  `archive_settings()`, and builds documents with the archive writer's code
  (`TantivySegmentWriter::write_batch`'s document construction, shared, not
  copied). Commits, merge policy (`CHRONIK_HOT_TEXT_MERGE_MAX_DOCS`), burst
  writers, trims and caps stay as they are.
- `HotDoc` becomes the record as the archive needs it: the hot path today drops
  the Kafka batch fields (producer id, sequence, ...). The produce handler has
  them when it hands records over (`produce_handler.rs`), so they travel along.
- Behaviour change: hot timestamps compare by the second, as archives already
  do (`_ts`). Sorting by timestamp within one second then falls back to offset,
  as it does for archived records.

### 2. One search path

The hot index is searched as an archive is. The "plain-style schema" branches
go: field resolution, hit conversion and the hot-only sort and aggregation
code. Hot and archived records then answer identically by construction (today
`key` was kept consistent by hand). Exact totals keep counting each record once
(hot only above its partition's archived watermark), unchanged.

### 3. The hand-off

In the WAL indexer, where an archive is prepared for a sealed segment
(`build_archive_local`, `wal_indexer.rs`):

1. Ask the hot index for the partition's segments, under its lock: a snapshot of
   the segments whose offset range meets `[base, last]`, and whether every
   offset of the range is present (the count of documents in range equals
   `last − base + 1`; offsets are unique per partition).
2. Complete: merge those segments into a new RAM index with Tantivy's
   `merge_filtered_segments` (in the fork: merges segments of other indexes, an
   alive bitset per segment) with the bitset keeping only `[base, last]`.
   Single segment, archive settings. Then the existing path: tar
   (`write_archive_from_index`), term filter, pattern terms, bounds, hotcache.
3. Not complete (a follower has no hot index for the partition, so its
   segments are never complete), or the hot index is off for the topic: build
   from the WAL as today.

The rest of the indexer is unchanged: raw segment, Parquet and vectors still
read the WAL segment; uploads, catalogue entries, eviction and WAL deletion
keep their order.

Decided (2026-12-16): a snapshot directory, no fork change.
`merge_filtered_segments` warns against running while an `IndexWriter` is open
on the source, because the merge reopens segment files by name
(`SegmentReader::open_read`) and the hot writer's merges can delete them
meanwhile. A file opened from a `RamDirectory` is a shared reference to its
bytes, valid after the file is deleted. So under the partition's lock the
hand-off takes the segment list and a reference to every file of the segments
it needs (pointer copies), puts them in a read-only directory of its own,
releases the lock, and merges from that directory. No lock is held during the
merge, and the hot index merges and trims as usual.

### Restarts

Not a special case. At boot the hot index is reloaded from the WAL with every
record not yet archived (as today); those records are archived by hand-off like
any others. Today they are indexed twice after a restart (warm-up, then the
archive build); with this, once.

### Followers

A follower has no hot index for a partition it does not lead, and keeps
building archives from the WAL. Giving followers a hot index would cost more
than today (7.5 against 6.2 CPU-s per 300K) plus memory. So the saving is the
leaders' share: all of it on a single node, about a third on a cluster with
replication factor 3. Later, followers could receive the leader's archive
instead of building one; that is the same piece the "raw copy off" idea needs
(a replica rebuilt from archives), and the two should be designed together.

Leadership moves: the hand-off decides per sealed segment from the hot index's
contents, not from the node's role, so a new leader whose hot index is still
warming up takes the WAL path for that segment.

### Gaps in the hot index

Records can miss the hot index: the partition at its hard cap
(`skipped_full`), a record arriving after its archive, the hot index off. The
completeness check in step 3.1 sends those segments down today's path, so
correctness never depends on the hand-off. Metric:
`chronik_archive_builds_total{source="hot"|"wal"}`, and the reason for each
WAL build at debug.

### Memory

Unchanged in kind: the hot index already holds every record no archive covers
yet. The archive's stored records (zstd, 64 KB blocks) should take no more memory
than the hot index's stored text does today (Tantivy's default LZ4); to check
in the ABAB. The hand-off holds one merged archive in
memory, as an in-memory archive build does now, under the same build budget
(`CHRONIK_ARCHIVE_BUILD_MEMORY_BYTES`).

## Tests

- Unit: hand-off archive equals the WAL-built archive for the same range
  (documents, stored records, terms, sort order), including ranges that start
  or end inside a hot segment.
- Unit: a range with one missing offset takes the WAL path; so does a topic
  with the hot index off.
- e2e, new `tests/cluster/e2e/archive_from_hot.sh`: produce while the indexer
  runs, check every record searchable and every archive's counts against the
  log; kill -9 mid-load, restart, the same; a burst past the hot index's hard
  cap (WAL path for the affected segments, no record lost).
- The existing search e2e checks (`search_query_dsl.sh`, `search_sort.sh`,
  `search_scoring_across_archives.sh`, `search_coverage_metric.sh`) must pass
  unchanged: they cover the hot and archived answers this unifies.
- Full e2e suite on dell-2 before merging.

## Measuring

100M-record SearchBench load on dell-2, ABAB against main: load time, CPU,
peak memory, archives built from the hot index versus the WAL, all records
searchable. Then the cold and hot SearchBench queries on the result, to check
the single-segment archives change no answer and no query gets slower.

## Size

About a week: the hot index on the archive schema and one search path (the
largest part, mostly removing code), the hand-off and its completeness check,
the fork variant if needed, tests, then the ABAB and the e2e suite.

## Not in this

- Archive merges (28% of load CPU): a separate lever.
- Followers receiving the leader's archives, and the per-topic raw copy off.

## Decisions

1. Hot timestamps compare by the second, as archived ones always have
   (2026-12-16).
2. The hand-off merges from a snapshot directory; no Tantivy fork change
   (2026-12-16).
