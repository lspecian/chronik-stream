# Chronik adapter for SearchBench

[SearchBench](https://github.com/quickwit-oss/searchbench) runs 92 log-search
queries over 1B OpenTelemetry log rows; Datadog's 2026-11 benchmark scores 57 of
them (count, group-by and recent-logs queries). This directory is a SearchBench
engine adapter for a single Chronik node, queried through its
Elasticsearch-compatible `/{topic}/_search`.

## Run

```bash
cargo build --release --bin chronik-server
cargo build --release -p chronik-bench --bin searchbench-load

git clone https://github.com/quickwit-oss/searchbench
cp -r tests/searchbench/chronik searchbench/chronik   # a copy: the scripts reach ../lib from where they are

# The corpus: one 1B-row part (~40 GB). Smoke scales load its first rows.
mkdir -p /data/sb/otel_logs_1b /data/sb/otel_logs_100m
wget -P /data/sb/otel_logs_1b https://public-pme.s3.eu-west-3.amazonaws.com/text_bench/part_000.parquet
ln -s ../otel_logs_1b/part_000.parquet /data/sb/otel_logs_100m/

cd searchbench/chronik
export CHRONIK_BIN=/path/to/chronik-server SEARCHBENCH_LOADER=/path/to/searchbench-load
export CHRONIK_DATA_DIR=/data/chronik KAFKA_HOME=/path/to/kafka_2.13-3.7.0
SEARCHBENCH_DATA_DIR=/data/sb SEARCHBENCH_DATASET=otel_logs_100m \
  SEARCHBENCH_SKIP_DOWNLOAD=yes ./benchmark.sh --index
```

`SEARCHBENCH_SKIP_DOWNLOAD=yes` because SearchBench's download step slices
smoke scales with Python; the loader reads the full part and stops after the
smoke scale's row count instead.

| Variable | Default | |
|---|---|---|
| `CHRONIK_BIN` | required | `chronik-server` binary |
| `CHRONIK_DATA_DIR` | required | node data directory, **wiped by `./install`** |
| `KAFKA_HOME` | required | Kafka distribution, for `kafka-topics.sh` / `kafka-configs.sh` |
| `SEARCHBENCH_LOADER` | `searchbench-load` | the Parquet → Kafka loader |
| `CHRONIK_PARTITIONS` | `16` | topic partitions |
| `SEARCHBENCH_LOAD_THREADS` | `8` | loader reader threads |
| `CHRONIK_KAFKA_PORT` / `CHRONIK_API_PORT` / `CHRONIK_METRICS_PORT` | `9092` / `6092` / `13092` | |
| `CHRONIK_SEARCH_COVERAGE_INTERVAL_SECS` | `5` | how often the node checks every offset is searchable; `load` waits for two clean checks (server default 60) |
| `CHRONIK_SEARCH_RESULT_CACHE_BYTES` | `0` | per-archive count/aggregation result cache; off so hot tries measure the engine, not a cached answer, as the Elasticsearch, OpenSearch and Quickwit adapters run |
| `CHRONIK_ARCHIVE_MERGE_TARGET_BYTES` | `8GB` | largest merged archive: 1B rows end as one archive per partition (~63M rows, ~5.9 GB); the server default, 1 GB, leaves about six per partition, and every archive a query opens costs its own reads on S3 |
| `CHRONIK_ARCHIVE_MERGE_INTERVAL_SECS` | `60` | how often the node looks for archives to merge; `load` returns once a pass finds nothing (server default 900) |
| `CHRONIK_SEARCH_TIMEOUT_MS` | driver cap + 10 s (70000) | the node's time limit per search (server default 10000); above the driver's cap so a slow query is recorded as a timeout. `query` fails on a partial answer (`timed_out`, or `_shards.failed` > 0) |
| `CHRONIK_SLICE` | unset | a cgroup (`searchbench.slice`) `start` moves the node into, with sudo, so `SEARCHBENCH_CPU=on` records the load CPU as it does for the engines in Docker containers; `cpu-usage` gives each try's CPU |

## What it does

- `load` creates topic `otel_logs` (`searchable=true`; `retention.ms=-1`: the
  corpus is stamped 2025-09; `searchable.value.index=false`: every query names
  its field, so records are indexed by field only and not a second time as one
  text under `value`, as the OpenSearch entry uses a lean mapping), produces one JSON record per row with the fields
  the queries use (`Timestamp` as epoch milliseconds, `ServiceName`,
  `SeverityText`, `SeverityNumber`, `ScopeName`, `Body`), and returns once a
  `match_all` counts every row, the node's coverage check finds no
  unsearchable offset, and the archive merges have settled (two merge passes
  after that, the last finding nothing to merge:
  `chronik_archive_merge_last_pass_runs` = 0). Queries run on the archives as
  merges leave them, so the load time includes the merges, as Quickwit's runs
  until its merges settle.
- `check` (also after every restart) waits until a search counts every loaded
  row, so a cold query never runs against a node still warming up.
- `query` posts the DSL to `/otel_logs/_search` and prints rows like the
  elastic and opensearch adapters; the time is curl's `%{time_total}`.
- `data-size` is the whole data directory: WAL, raw segments (the Kafka log)
  and search archives; on S3 (`OBJECT_STORE_BACKEND=s3`) plus the objects
  under `S3_PREFIX`, where the raw segments and archives are.

## Differences from the elastic queries

`queries.dsl` is the elastic adapter's file with these changes:

- `term` on `ServiceName` uses `ServiceName.keyword`. Elasticsearch maps
  `ServiceName` as a keyword (exact); in Chronik a `term` on a JSON string
  matches the word, so `frontend` would also count `frontend-proxy`.

Ranges on `Timestamp` keep their ISO dates: Chronik reads a date bound as the
epoch milliseconds it stands for.

Chronik's analyzer stems and drops stop words; Elasticsearch's
`body_analyzer` (split on punctuation, lowercase) does neither. So counts can
differ where that matters: patterns match indexed terms, so `c.che` (Q19)
finds nothing (`cache` is indexed as `cach`) and `*tion` (Q26) misses
`connection` (indexed as `connect`); a term can also match its other forms
(`charge` finds `charged`). Fuzzy queries (Q22–Q24, Q59) and the ES|QL joins
(Q84–Q92) are not supported; Datadog's scoring excludes both.
