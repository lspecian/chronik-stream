# Columnar Storage Guide

**Version**: v2.2.22+
**Feature Status**: Production Ready

Chronik Stream supports optional per-topic columnar storage using Apache Arrow and Parquet, enabling SQL queries via DataFusion and high-performance analytics on your streaming data.

---

## Overview

Columnar storage provides:
- **SQL Query Support**: Full SQL via Apache DataFusion
- **Efficient Analytics**: Columnar format optimized for aggregations
- **Predicate Pushdown**: Filter at storage level for fast queries
- **Compression**: Industry-standard codecs (zstd, snappy, lz4)
- **Time Partitioning**: Hourly/daily partitions for efficient pruning

### Architecture

```
Producer ──▶ ProduceHandler ──▶ WAL (fsync) ──▶ Response to client
                                     │
                                     ▼ (background, async)
                                WalIndexer
                                     │
                 ┌───────────────────┼───────────────────┐
                 ▼                   ▼                   ▼
           [If searchable]   [If columnar.enabled]  [If vector.enabled]
           Tantivy Index     Parquet Segment        HNSW + Embeddings
                                     │
                                     ▼
                              Object Store (S3/GCS/Azure/Local)
```

**Key Guarantee**: Columnar processing happens AFTER produce in the background WalIndexer pipeline. Produce latency remains unchanged (~2-10ms).

---

## Quick Start

### 1. Create a Topic with Columnar Storage

```bash
# Using kafka-topics.sh
kafka-topics.sh --create --topic orders \
  --bootstrap-server localhost:9092 \
  --partitions 6 \
  --config columnar.enabled=true \
  --config columnar.format=parquet \
  --config columnar.compression=zstd
```

### 2. Produce Messages

```python
from kafka import KafkaProducer
import json

producer = KafkaProducer(
    bootstrap_servers='localhost:9092',
    value_serializer=lambda v: json.dumps(v).encode('utf-8')
)

# Produce order events
producer.send('orders', {
    'order_id': 'ORD-12345',
    'customer_id': 'CUST-001',
    'amount': 99.99,
    'items': ['SKU-A', 'SKU-B']
})
producer.flush()
```

### 3. Query with SQL

```bash
# Query via the Unified API (port 6092)
curl -X POST http://localhost:6092/_sql \
  -H "Content-Type: application/json" \
  -d '{
    "query": "SELECT * FROM orders WHERE amount > 50 ORDER BY timestamp DESC LIMIT 10"
  }'
```

---

## Configuration Options

Configure columnar storage via topic configuration:

| Config Key | Values | Default | Description |
|------------|--------|---------|-------------|
| `columnar.enabled` | `true`, `false` | `false` | Enable columnar storage for this topic |
| `columnar.format` | `parquet` | `parquet` | Storage format (Parquet is the only one written) |
| `columnar.compression` | `zstd`, `snappy`, `lz4`, `gzip`, `none` | `zstd` | Compression codec |
| `columnar.compression.level` | `1`–`22` | `3` | zstd level. 9 to 19 writes files 10–20% smaller and takes longer to write; reads cost the same |
| `columnar.row_group_size` | rows | `65536` | Rows per Parquet row group |
| `columnar.page_size` | bytes, at least 1024 | `1048576` | Data page size |
| `columnar.dictionary` | `true`, `false` | `true` | Dictionary encoding |
| `columnar.dictionary.columns` | `name;name` | all | Dictionary-encode only these columns |
| `columnar.statistics` | `full`, `chunk`, `none` | `full` | Min/max statistics per page, per row group, or none (queries then cannot skip files or row groups) |
| `columnar.bloom_filter` | `true`, `false` | `true` | Write the bloom filters listed below |
| `columnar.bloom_filter.columns` | `name;name` | none | Columns written with a bloom filter (about 1 byte a row): ID-like columns looked up with `=` or `IN` |
| `columnar.partitioning` | `none`, `hourly`, `daily` | `hourly` | Time-based partitioning |
| `columnar.projection` | `auto`, `otlp-logs`, `none` | `auto` | Which typed columns are projected out of JSON values (see [Projected Columns](#projected-columns)) |
| `columnar.columns` | `name:type:/pointer;...` | none | Declared projected columns |
| `columnar.projection.attributes` | `key;key` | none | `otlp-logs`: attributes projected as `attr_<key>` |

Every Parquet file of the topic is written with these settings: flushes,
merges and the files a merge pass writes again. A setting changed later
applies to files written from then on; older files take it when they are
merged. A value a setting cannot take (a level of 99, `columnar.format=arrow`)
is refused with `INVALID_CONFIG`. Up to v2.23.10 only the codec, the row group
size and the partitioning were used; the other settings were stored and
ignored (#271).

Lists are separated by `;` (a `,` works too, but `kafka-configs.sh` cannot
pass one inside a value).

### Example: Full Configuration

```bash
kafka-topics.sh --create --topic logs --partitions 12 --bootstrap-server localhost:9092
kafka-configs.sh --bootstrap-server localhost:9092 --alter --entity-type topics --entity-name logs \
  --add-config 'columnar.enabled=true,columnar.compression=zstd,columnar.compression.level=9,columnar.row_group_size=50000,columnar.bloom_filter.columns=trace_id;span_id,columnar.partitioning=hourly'
```

---

## SQL Query API

### Execute Query

```http
POST /_sql
Content-Type: application/json

{
  "query": "SELECT * FROM orders WHERE customer_id = 'CUST-001' LIMIT 100"
}
```

**Response:**
```json
{
  "columns": ["offset", "partition", "timestamp", "key", "value"],
  "rows": [
    [12345, 0, 1704067200000, "ORD-12345", "{\"order_id\":\"ORD-12345\",...}"],
    ...
  ],
  "row_count": 42,
  "execution_time_ms": 15,
  "truncated": false
}
```

**Row limits.** A query's own `LIMIT n` is honoured (up to 100,000 rows). Queries
without one return at most 1,000 rows, and set `"truncated": true` when rows were
dropped. Pass `"limit": <n>` in the request body to override both. Aggregates
(`COUNT`, `SUM`, `GROUP BY`) are never limited by this — the cap applies to rows
returned, not rows scanned: aggregation always scans the whole table (hot WAL
records plus every Parquet segment).

### Explain Query Plan

```http
POST /_sql/explain
Content-Type: application/json

{
  "query": "SELECT COUNT(*) FROM orders WHERE amount > 100"
}
```

### List Tables (Topics)

```http
GET /_sql/tables
```

**Response:**
```json
{
  "tables": ["orders", "logs", "events"]
}
```

### Describe Schema

```http
GET /_sql/describe/orders
```

**Response** (abridged):
```json
{
  "table": "orders",
  "columns": [
    {"name": "_topic", "data_type": "Utf8", "nullable": false},
    {"name": "_partition", "data_type": "Int32", "nullable": false},
    {"name": "_offset", "data_type": "Int64", "nullable": false},
    {"name": "_timestamp", "data_type": "Timestamp(Millisecond, Some(\"UTC\"))", "nullable": false},
    {"name": "_timestamp_type", "data_type": "Int8", "nullable": false},
    {"name": "_key", "data_type": "Binary", "nullable": true},
    {"name": "_value", "data_type": "Binary", "nullable": true},
    {"name": "order_id", "data_type": "Utf8", "nullable": true},
    {"name": "amount", "data_type": "Float64", "nullable": true}
  ]
}
```

---

## Schema

Every row carries the Kafka envelope:

| Column | Arrow Type | Nullable | Description |
|--------|------------|----------|-------------|
| `_topic` | Utf8 | No | Topic name |
| `_partition` | Int32 | No | Partition |
| `_offset` | Int64 | No | Offset |
| `_timestamp` | Timestamp(ms, UTC) | No | Record timestamp |
| `_timestamp_type` | Int8 | No | 0 = CreateTime, 1 = LogAppendTime |
| `_key` | Binary | Yes | Record key |
| `_value` | Binary | Yes | Record value, exactly as produced; NULL for a record without one (a tombstone), which is not an empty value |
| `_headers` | Map<Utf8, Binary> | Yes | Headers (`{topic}_cold` only) |

plus the topic's **projected columns**, described next. `{topic}` is the
unified table (recent records from the hot buffer plus Parquet);
`{topic}_hot` and `{topic}_cold` are its two halves.

A tombstone's projected columns are NULL, as are those of an empty value or
any other that is not JSON. `WHERE _value IS NULL` finds the
tombstones; `COUNT(_value)` leaves them out. (Up to v2.23.10 a tombstone was
stored as an empty value; one already in a Parquet file stays so.)

### Projected Columns

A JSON value's fields can be stored as typed columns of their own, written into
the Parquet segments beside `_value`. A filter or aggregate on such a column
reads that one narrow column (with Parquet min/max pruning) instead of decoding
every `_value`:

```sql
SELECT count(*) FROM default_logs WHERE severity = 'ERROR';
SELECT service_name, count(*) FROM default_logs GROUP BY service_name;
```

Which columns a topic projects is set by topic configs:

| Config | Values | Default |
|--------|--------|---------|
| `columnar.projection` | `auto`, `otlp-logs`, `none` | `auto` |
| `columnar.columns` | declared columns, `;`-separated (below) | none |
| `columnar.projection.attributes` | `otlp-logs` only: attribute keys, `;`-separated | none |

- **`auto`** infers the top-level fields of the values (up to 64) and projects
  each as its JSON type; nested objects and arrays become their JSON text. The
  list is kept in the topic config as `columnar.json_schema`. A field first
  seen later is added, and a known field's type widens to hold what arrives,
  whichever partition or order it arrives in: a field that is a number in some
  records and an object or array in others is numeric (`float64` if any number
  has a fraction or exponent), its structured values NULL, so a metrics
  `value` sums whether a gauge or a histogram came first. A field that has
  only been `null` has no type yet: it reads as NULL, compares with anything,
  and takes the type of its first value. Any other mix (number and text,
  boolean and number, ...) is text when a topic's first Parquet write holds
  both; a column already numeric or boolean keeps its type when text arrives
  later, and reads the text as NULL. Parquet files written under an earlier
  type answer from the message value, more slowly. Fields not yet stored
  (each Parquet write stores its own, 30–60 s after the records) are inferred
  from the hot buffer, so a new topic, or a new field, answers at once.
  Declare a column (`columnar.columns=value:float64`) for a fixed type.
- **`otlp-logs`** projects one OpenTelemetry log record per message:
  `timestamp`, `observed_timestamp` (timestamp), `severity`, `severity_text`,
  `severity_number` (int64), `body`, `service_name` (from
  `resource."service.name"`), `trace_id`, `span_id`, `scope_name`, and
  `attributes` / `resource` as JSON text, plus `attr_<key>` for each key in
  `columnar.projection.attributes`. It reads both the flattened shape
  chronik-signal writes and the OTLP/JSON `LogRecord` names (`severityText`,
  `timeUnixNano`, `body.stringValue`, ...).
- **`none`** projects only declared columns.

**Declared columns** (`columnar.columns`) are added to the mode's columns, and
replace one of the same name. Each is `name[:type][:/path[|/path...]]` (no `=`: `kafka-configs.sh` refuses values containing one):

- `name`: a letter first, then letters, digits and `_` (the `_` prefix is the
  envelope's).
- `type`: `string`, `int64`, `float64`, `boolean`, `timestamp` (UTC,
  nanoseconds), `json` (the value's JSON text). Omitted: `string`.
- `path`: a JSON Pointer — `/resource/service.name` reads key `service.name`
  of object `resource`; `~1` stands for `/` and `~0` for `~`; a number indexes
  an array. Alternatives separated by `|` are tried in order and the first
  present, non-null one wins. Omitted: `/<name>`.

```bash
kafka-configs.sh --bootstrap-server localhost:9092 --alter --entity-type topics --entity-name default-logs \
  --add-config 'columnar.projection=otlp-logs,columnar.projection.attributes=http.status_code;user.id'

kafka-configs.sh --bootstrap-server localhost:9092 --alter --entity-type topics --entity-name orders \
  --add-config 'columnar.columns=region:string:/customer/address/region;amount:float64:/amount|/total'
```

An invalid declaration is refused by the admin call (`INVALID_CONFIG`, naming
the entry).

**Conversions.** Numbers and booleans read as text in a `string` column;
numeric strings read as numbers in `int64` / `float64` (OTLP/JSON writes 64-bit
integers as strings); a `timestamp` reads RFC 3339 text, or epoch time as a
number or numeric string, the unit taken from its magnitude (seconds below
1e11, milliseconds below 1e14, microseconds below 1e17, else nanoseconds).
Anything that does not convert is NULL. `_value` is never changed.

**History.** A column applies to every record of the topic, not just those
written after it was configured. Segments written earlier do not carry it;
for those, the scan reads `_value` and computes the column exactly as the
writer would have, so counts over the whole topic are complete. Only those
older segments pay for decoding `_value`, and only until the Parquet merge
job has written them again with the column: each pass (every
`CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS`, 300) rewrites such files, the newest
first, up to `CHRONIK_COLUMNAR_BACKFILL_BYTES` (1GB) of them.
`chronik_sql_derived_file_rows_total` counts the rows queries still computed
this way and stands still once the files are done;
`chronik_columnar_backfilled_files_total` counts the files written again. A
column whose type changed reads older segments through a cast where the
stored values allow it (integers as floats), and is computed again from
`_value` otherwise.

**Checking pushdown.** `POST /_sql/explain` returns the physical plan; a
filter on a projected column shows a Parquet scan whose `projection=[...]`
lists that column and not `_value`.

### Querying fields that are not projected

Any field can still be read from `_value` with the JSON functions:

```sql
SELECT json_extract_string(_value, '$.order_id') AS order_id FROM orders;
SELECT count(*) FROM orders WHERE json_extract_float(_value, '$.amount') > 100;
```

They read a JSON text column the same way (an object or array field is
projected as its JSON text):

```sql
SELECT json_extract_string(attributes, '$["http.method"]') AS method, count(*)
FROM metrics GROUP BY method;
```

`json_extract_string`, `json_extract_int`, `json_extract_float` and
`json_extract` (JSON text) take `$.a.b` paths; `[0]` is an array element and
`["a.b"]` a key holding a dot. `json_project_string`,
`json_project_int`, `json_project_float`, `json_project_bool`,
`json_project_timestamp` and `json_project_json` take a projected column's
pointer list (`'/resource/service.name'`) and convert exactly as projected
columns do. These decode `_value` row by row; a projected column does not.

---

## File Layout

Parquet files are organized by topic, partition, and time:

```
{data_dir}/columnar/
├── orders/
│   ├── partition=0/
│   │   ├── 2024-01-01/
│   │   │   ├── segment_0000000000.parquet
│   │   │   └── segment_0000001000.parquet
│   │   └── 2024-01-02/
│   │       └── segment_0000002000.parquet
│   └── partition=1/
│       └── ...
└── logs/
    └── ...
```

### Partitioning Strategies

| Strategy | Path Pattern | Use Case |
|----------|--------------|----------|
| `none` | `{topic}/partition={p}/segment_{offset}.parquet` | Small topics |
| `hourly` | `{topic}/partition={p}/{YYYY-MM-DD-HH}/segment_{offset}.parquet` | High-volume, recent queries |
| `daily` | `{topic}/partition={p}/{YYYY-MM-DD}/segment_{offset}.parquet` | Default, balanced |

---

## Performance Tuning

### Compression Selection

| Codec | Ratio | Speed | Use Case |
|-------|-------|-------|----------|
| `zstd` | Best (~4-5x) | Medium | Default, balanced |
| `snappy` | Good (~2-3x) | Fastest | Low-latency queries |
| `lz4` | Good (~2-3x) | Fast | Good balance |
| `none` | 1x | N/A | Maximum query speed |

### Row Group Size

- **Larger** (100K-1M): Better compression, slower point queries
- **Smaller** (10K-50K): Faster point queries, less compression
- **Default** (100K): Good balance for mixed workloads

### Bloom Filters

List the columns you look up by exact value (`=`, `IN`) and whose values are
spread over every file, such as IDs. Row-group min/max statistics cannot rule
such a value out; a bloom filter can. None are written by default: `_offset`
and `_timestamp` are in order, so their statistics already decide.

```bash
--add-config 'columnar.bloom_filter.columns=customer_id;order_id'
```

### Result Cache (repeated aggregates)

Dashboards ask the same aggregates every few seconds. Parquet segments never
change once written, so each node keeps every segment's partial result of a
repeated aggregate (`COUNT`, `SUM`, `MIN`, `MAX`, `AVG`, with or without
`GROUP BY` / `HAVING` / `ORDER BY` / `LIMIT`, over one topic) and only scans the
hot buffer and segments it has not seen. Time windows on `_timestamp`
(`>= now() - INTERVAL '1 hour'`, `BETWEEN`) are handled per segment from its
footer time range, so a sliding window hits the cache on every refresh. Distinct
counts, quantiles, joins and subqueries run uncached.

On the 16.6M-record Thunderbird topic (3-node local cluster): `GROUP BY` over
all archived rows p50 19 → 2 ms alone, 72 → 550 q/s at 128 concurrent (server
nearly idle; the curl client was the limit); a sliding two-hour `GROUP BY` p50
60 → 10 ms; the 8-shape mix at 128 concurrent p95 806 → 55 ms.

| Setting | Default | |
|---|---|---|
| `CHRONIK_SQL_RESULT_CACHE_BYTES` | `64MB` | memory budget; `0` turns it off |
| `CHRONIK_SQL_RESULT_CACHE_TIME_WINDOWS` | `true` | per-segment handling of `_timestamp` windows |
| `CHRONIK_SQL_RESULT_CACHE_MIN_USES` | `2` | uses before a query is cached |
| `CHRONIK_SQL_RESULT_CACHE_MAX_ROWS` | `10000` | largest per-segment part kept |

Metrics: `chronik_sql_result_cache_hits_total`, `_misses_total`, `_bytes`,
`_entries`. Segments in a remote object store are scanned every time.

---

## Monitoring

### Prometheus Metrics

```
# Parquet segment creation
chronik_columnar_segments_created_total{topic="orders"} 42

# Query execution
chronik_sql_queries_total{result="success"} 1234
chronik_sql_queries_total{result="error"} 5
chronik_sql_query_latency_ms{type="average"} 15

# Storage usage
chronik_columnar_storage_bytes{topic="orders"} 1073741824
```

### Query Performance

Use the explain endpoint to understand query plans:

```bash
curl -X POST http://localhost:6092/_sql/explain \
  -H "Content-Type: application/json" \
  -d '{"query": "SELECT * FROM orders WHERE offset > 1000000"}'
```

Look for:
- **Predicate pushdown**: Filters should be pushed to Parquet scan
- **Projection pushdown**: Only required columns should be read
- **Partition pruning**: Time filters should skip irrelevant partitions

---

## Best Practices

### 1. Choose Appropriate Topics

Enable columnar storage for topics that benefit from SQL analytics:
- Order/transaction streams (aggregations, reporting)
- Log analytics (filtering, searching)
- Metrics/events (time-series analysis)

Don't enable for:
- High-throughput, simple consume patterns
- Topics where data is never queried via SQL

### 2. Use Time-Based Partitioning

```bash
--config columnar.partitioning=daily
```

Benefits:
- Efficient time-range queries
- Easy data lifecycle management
- Better cache locality

### 3. Configure Bloom Filters Wisely

Only add bloom filters for columns you filter on:
```bash
--add-config 'columnar.bloom_filter.columns=customer_id;order_id'
```

### 4. Monitor Indexing Lag

Check the WalIndexer metrics to ensure background processing keeps up:
```
chronik_wal_indexer_lag_seconds
```

If lag grows consistently, consider:
- Increasing indexer batch size
- Adding more partitions
- Using faster compression

---

## Troubleshooting

### Queries Return Empty Results

1. **Check topic has columnar enabled**:
   ```bash
   kafka-topics.sh --describe --topic orders | grep columnar
   ```

2. **Check indexer is running**:
   ```bash
   curl http://localhost:6092/admin/status
   ```

3. **Check for indexing lag**:
   - Parquet files are created ~30-60s after produce
   - Check `chronik_wal_indexer_lag_seconds` metric

### Query Performance Issues

1. **Check query plan**:
   ```bash
   POST /_sql/explain
   ```

2. **Add appropriate indexes**:
   - Enable bloom filters for filtered columns
   - Use time partitioning for time-range queries

3. **Tune row group size**:
   - Smaller for point queries
   - Larger for full-scan analytics

### High Storage Usage

1. **Use compression**:
   ```bash
   --config columnar.compression=zstd
   ```

2. **Reduce retention**:
   - Old Parquet files follow WAL retention policies

---

## API Reference

### Endpoints

| Method | Path | Description |
|--------|------|-------------|
| POST | `/_sql` | Execute SQL query |
| POST | `/_sql/explain` | Explain query plan |
| GET | `/_sql/tables` | List queryable topics |
| GET | `/_sql/describe/:table` | Describe table schema |

### SQL Functions

DataFusion provides extensive SQL support:
- Aggregates: `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `STDDEV`, etc.
- String: `CONCAT`, `LENGTH`, `LOWER`, `UPPER`, `TRIM`, etc.
- JSON: `json_extract_string`, `json_extract_int`, `json_extract_float`, `json_extract`, `json_project_*` (see Projected Columns)
- Regular expressions: `regexp_matches(text, pattern [, flags])` returns every match as a list (the capture groups of each, or the whole match when the pattern has none; empty when nothing matches). `regexp_match` returns the first. Lists are JSON arrays in the response.
- Time: `DATE_TRUNC`, `EXTRACT`, `TO_TIMESTAMP`, etc.

See [DataFusion SQL Reference](https://datafusion.apache.org/user-guide/sql/index.html) for full documentation.

---

## Related Documentation

- [Vector Search Guide](VECTOR_SEARCH_GUIDE.md) - Semantic search with embeddings
- [Disaster Recovery](DISASTER_RECOVERY.md) - Backup and restore
- [Advanced Storage Roadmap](ADVANCED_STORAGE_ROADMAP.md) - Feature roadmap
