# Chronik on SearchBench (1B log records on S3)

[SearchBench](https://github.com/quickwit-oss/searchbench) is a log-search
benchmark published by Datadog (the Quickwit team) in November 2026. It loads
1 billion OpenTelemetry log records into each engine, with the data on S3, and
times 92 queries cold and hot. Its published comparison scores the 57 queries
that every engine in it answers: counts, group-bys and "latest 100 records"
lists.

We ran Chronik through the same harness, on the same machine type, with the
same dataset and the same scoring. **This is our run, not part of Datadog's
board.** The other engines' figures are quoted from Datadog's published run set
(see [Sources](#sources)); we did not rerun them.

## Results

Geomean over the 57 scored queries. Per query, the median of 3 rounds; cold is
the first try after a restart with the page cache dropped, hot the faster of
tries 2 and 3.

| Engine | Cold | Hot | Load | Stored on S3 | Cold S3 GETs (57 queries) | Measured |
|---|--:|--:|--:|--:|--:|---|
| Datadog BYOC 0.1.36 | 515 ms | 338 ms | 2,364 s | 42.1 GiB | 26.4k | 2026-11-04, Datadog |
| **Chronik 2.23.1** | **930 ms** | **100 ms** | **2,941 s** | **129.4 GiB** | **21.5k** | **2026-12-14, us** |
| ClickHouse 26.10.2.103 | 1,343 ms | 894 ms | 1,288 s | 58.1 GiB | 64.1k | 2026-11-03, Datadog |
| OpenSearch 3.8.0 | 6,089 ms | 266 ms\* | 8,847 s | 80.0 GiB | 10.6k | 2026-11-19, Datadog |
| DuckDB 2.0.0 | 7,769 ms | 6,683 ms | 1,453 s | 24.7 GiB | 401.6k | 2026-11-01, Datadog (one run) |

\* Datadog notes that OpenSearch's hot tries read its local file cache, so only
its cold figure compares with the others. The same applies to Chronik: see
[Caveats](#caveats).

Chronik answered all 57 scored queries in every round, and 83 of the 92 in
total. The 9 it does not answer are the ES|QL join queries (Q84–Q92), which the
published comparison leaves out as well.

By kind of query, Chronik's cold times against Datadog BYOC's (geomean of the
per-query ratios):

| Kind | Queries | Chronik / Datadog BYOC, cold |
|---|--:|--:|
| count | 28 | 1.26x |
| group-by | 13 | 2.12x |
| latest records | 16 | 2.99x |

Chronik is faster than Datadog BYOC on 10 of the 57, all counts. The largest
gaps are in "latest records" queries: Q78 takes 4.1 s against 0.30 s.

An earlier Chronik run on 2026-12-13, from an unreleased branch before the
2.23.0 search changes, measured 1,031 ms cold and 126 ms hot.

## Caveats

- **Hot numbers come largely from memory.** Chronik keeps the 64 KB blocks it
  read from S3 in a 1 GB block cache and keeps decoded term-dictionary blocks.
  Its result cache for counts and aggregations was off for the whole run (the
  adapter sets `CHRONIK_SEARCH_RESULT_CACHE_BYTES=0`, as the other adapters turn
  their result caches off). We did not count S3 reads on hot tries. Compare
  cold first.
- **Chronik stores the most.** 129.4 GiB (139.0 GB) on S3: the search archives
  plus the raw Kafka log, which Chronik keeps as its own copy of every record.
  Datadog BYOC stores 42.1 GiB, ClickHouse 58.1 GiB.
- **Loading is slower than Datadog BYOC, ClickHouse and DuckDB**, faster than OpenSearch: 2,941 s from the first record produced until every
  record was searchable and the archive merges had settled. That includes
  writing each record to a Kafka topic first. Load CPU was not recorded on our
  run.
- **The query file is our own translation**, as every engine on the board has
  its own. It is the Elasticsearch adapter's file with one change: a `term` on
  `ServiceName` uses `ServiceName.keyword`, because in Chronik a `term` on a
  JSON string matches the word (`frontend` would also count
  `frontend-proxy`). See [the adapter's README](../../tests/searchbench/chronik/README.md).
- **Some answers differ from Elasticsearch's.** Chronik's analyzer stems words
  and drops stop words; the Elasticsearch adapter's does neither. Patterns
  match indexed (stemmed) terms, so `*tion` (Q26, one of the scored queries)
  misses `connection`, which is indexed as `connect`, and `c.che` (Q19)
  finds nothing. SearchBench times queries; it does not check their answers.
  Q26 is one of the 10 queries Chronik answers faster than Datadog BYOC.
- **Not the same box.** Each engine ran on its own m8gd.4xlarge. Datadog's run
  set itself notes that its columns ran on different boxes on different days.
- **Settings.** Chronik ran as one node with 16 partitions. The adapter raises
  the largest merged archive to 8 GB so that 1B records end as one archive per
  partition, instead of about six per partition at the 1 GB default; every
  archive a query opens costs its own S3 reads. It also raises the search time
  limit above the harness cap (so a slow query is recorded as a timeout, not a
  partial answer) and runs the coverage and merge checks more often, so the
  load ends soon after the last merge. Everything else is the server's default.

## How it was run

- **Machine:** AWS m8gd.4xlarge (16 Graviton4 vCPU, 64 GiB), Ubuntu 24.04, in
  us-east-1, with the S3 bucket in the same region.
- **Software:** the `chronik-server-linux-arm64-gnu` binary from the
  [v2.23.1 release](https://github.com/lspecian/chronik-stream/releases/tag/v2.23.1);
  the loader (`searchbench-load`) built from the same tag. SearchBench at
  commit `1c980fe` (2026-11-25, its latest on the day).
- **Data:** `part_000.parquet` of SearchBench's `otel_logs_1b` dataset (1B rows),
  loaded through the Kafka protocol into a searchable topic.
- **Rounds:** SearchBench's `benchmark.sh` three times: round 1 loads and
  queries, rounds 2 and 3 query only. 3 tries per query, the harness's 60 s cap
  per query (none reached it).
- **Scoring:** [`board.jq`](searchbench-v2.23.1/board.jq) computes the table
  from Datadog's `rounds.json` (run set `hippo-20261105`) and our three rounds.
  Run on their data alone it gives their published figures: 515 / 1,343 /
  6,089 ms cold exactly, and hot within 1 ms (265 against OpenSearch's
  published 266).
- **S3 reads:** after the rounds, one more cold pass ran every query once after a
  restart and a page-cache drop. It counted the node's S3 GETs and bytes per
  query from its metrics (`chronik_search_remote_reads_total`,
  `chronik_search_remote_read_bytes_total`). Over the 57 scored queries: 21,472
  GETs and 25.6 GB.

To reproduce, follow [the adapter's README](../../tests/searchbench/chronik/README.md)
with `SEARCHBENCH_DATASET=otel_logs_1b` and `OBJECT_STORE_BACKEND=s3`.

## Raw results

In [`searchbench-v2.23.1/`](searchbench-v2.23.1/):

- `round1.json`, `round2.json`, `round3.json`: SearchBench's result files, every
  try of every query, as the harness wrote them.
- `cold_s3_reads.tsv`: the S3 pass, one row per query: seconds, GETs, bytes,
  exit code.
- `board.jq`: the scoring. Run it as `jq -s -f board.jq rounds.json
  <duckdb result>.json round1.json round2.json round3.json`. The first two
  files are from Datadog's run set; the DuckDB result decides which queries are
  common to all engines.

## Sources

- SearchBench repository: <https://github.com/quickwit-oss/searchbench>
  (Apache-2.0).
- The published numbers and where each comes from:
  [`PUBLIC_BENCH.md`](https://github.com/quickwit-oss/searchbench/blob/main/PUBLIC_BENCH.md).
- The run set, its method and caveats:
  [`runs/hippo-20261105/README.md`](https://github.com/quickwit-oss/searchbench/blob/main/runs/hippo-20261105/README.md).
