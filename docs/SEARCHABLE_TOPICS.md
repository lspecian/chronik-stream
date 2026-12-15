# Searchable Topics

**Available since v2.2.16**

Searchable topics enable real-time full-text indexing of messages using Tantivy, allowing you to search message content immediately after production.

## Overview

By default, topics are **not searchable** for maximum throughput. When searchable is enabled:
- Messages are indexed in real-time during the produce path
- Full-text search is available immediately after message acknowledgment
- There is a small performance overhead (~3% standalone, ~33% cluster)

## Configuration

### Server-Wide Default

Enable searchable by default for all new topics:

```bash
# All new topics will be searchable
CHRONIK_DEFAULT_SEARCHABLE=true ./chronik-server start
```

### Per-Topic Configuration

Topics can be configured individually via the CreateTopics API or topic configuration:

```python
from kafka.admin import KafkaAdminClient, NewTopic

admin = KafkaAdminClient(bootstrap_servers='localhost:9092')

# Create a searchable topic
admin.create_topics([
    NewTopic(
        name='searchable-events',
        num_partitions=3,
        replication_factor=1,
        topic_configs={'searchable': 'true'}
    )
])
```

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `CHRONIK_DEFAULT_SEARCHABLE` | `false` | Default searchable setting for new topics |

## Performance Impact

Measured 2026-12-14 on v2.23.1 with `tests/cluster/perf_matrix.sh` (and
`PERF_SERVER_ENV=CHRONIK_DEFAULT_SEARCHABLE=true` for the searchable rows):
`chronik-bench`, 1024 producers each waiting for its acknowledgement, 256-byte
messages, 3 partitions, median of three runs on fresh clusters, both columns
the same day. One developer machine (Ryzen 9 5900HX, 8C/16T, NVMe); the
3-node cluster runs all three brokers and the client on it.

| msg/s | not searchable | searchable | cost | searchable, v2.21.0 |
|---|---:|---:|---:|---:|
| single node, acks=0 | 865,250 | 166,231 | −81% | 237,322 |
| single node, acks=1 | 289,339 | 119,881 | −59% | 102,588 |
| single node, acks=all | 340,269 | 118,249 | −65% | 103,783 |
| 3 nodes, acks=0 | 267,766 | 128,129 | −52% | 88,207 |
| 3 nodes, acks=1 | 120,352 | 73,216 | −39% | 60,897 |
| 3 nodes, acks=all | 122,061 | 64,561 | −47% | 46,823 |

p99 rises with it (single node, acks=1: 15.93 → 25.57 ms; 3 nodes, acks=all:
39.52 → 47.62 ms). Searchable throughput rose 15–45% since v2.21.0 at every
level but single-node `acks=0`, which fell 30% (samples 157,339–167,291); the
run logged no produce waits or skipped records, and the cause is not
established. History of the searchable column (single node, acks=1):
77,662 before PR #147 (commits every 100 ms, half the CPU merging); 145,582
after it, a figure that relied on a bug: under load the hot index's commits
queued behind every pending add, so records were not searchable until the load
stopped and the hot index grew past its memory cap (7.8 GB after two minutes,
rising). With commits and the cap working, records are searchable within
~0.5 s during the load and memory stays flat (~3.5 GB, measured on v2.21.0), at 102,588 on v2.21.0
and 119,881 on v2.23.1. In the 3-node rows three brokers and the client share
this one machine.

**Searchable topics cost a large share of write throughput** on this box,
because every record is also tokenised into the in-memory hot text index
(near-real-time search, `CHRONIK_HOT_TEXT_ENABLED`, on by default) and later
archived into Tantivy. Small records are the worst case: the indexing cost is
per record and the write path is otherwise cheap. Turn search on for the topics
you query, not as a cluster-wide default, and set `searchable.hot.enabled=false`
on a high-volume topic whose records need only become searchable at archive
time.

The figures published here before (3% standalone, 33% cluster overhead) were
measured while replication was not running (before PR #29) and are withdrawn.

## How It Works

### Real-time Indexing

Indexing never holds up a produce (unless the topic opts into
`searchable.throttle.enabled`, below):

1. **Producer sends a batch**; it is written to the WAL and acknowledged once
   the acks level is met (replication for acks=all).
2. **Hot text index** (in memory, `CHRONIK_HOT_TEXT_ENABLED`, on by default):
   the batch is handed over fire-and-forget after the WAL write. It becomes
   searchable at the partition's next commit: every 100 ms, or every 500 ms for
   a partition taking 500+ records per tick (`CHRONIK_HOT_TEXT_BUSY_*`). A single
   record under no load is found after ~20 ms.
3. **Archive tier**: the WalIndexer builds Tantivy archives from sealed WAL
   segments in the background; once an archive covers a record, the hot index
   may drop it.

```
Producer            Chronik Server
   |                      |
   |-- Produce ---------->|-- write WAL
   |                      |-- hand batch to hot text index (not awaited)
   |                      |-- wait for acks level (replication)
   |<-- Acknowledgment ---|
   |                      |   hot index: searchable at next commit (~20 ms idle)
   |                      |-- WalIndexer: sealed segment -> Tantivy archive
```

When ingest outruns indexing (a burst), search lags the log until indexing
catches up; no record is lost (the WAL and the archive tier still cover it).
`searchable.throttle.enabled=true` on a topic makes produce wait for room in the
hot index instead, bounding that lag at the cost of ingest speed.

### Indexer Configuration

The real-time indexer processes messages for searchable topics:

- **Tantivy** full-text search engine
- Indexes message keys and values
- Supports field-level search queries
- Durability comes from the WAL; the hot index is memory only and is rebuilt from the WAL and archives at boot

## Use Cases

### When to Enable Searchable Topics

**Recommended:**
- Log aggregation with search requirements
- Event sourcing with content queries
- Audit trails with search capability
- Real-time analytics dashboards

**Not Recommended:**
- High-throughput data pipelines where search isn't needed
- Latency-sensitive applications requiring sub-1ms p99
- Cost-sensitive deployments (indexing uses additional CPU/memory)

### Query Examples

Once indexed, messages can be searched:

```bash
# Search for messages containing "error"
curl "http://localhost:9091/search?topic=logs&q=error"

# Search with field filters
curl "http://localhost:9091/search?topic=events&q=user:john+action:login"

# Time-range search
curl "http://localhost:9091/search?topic=metrics&q=cpu&from=2024-01-01&to=2024-01-02"
```

## Best Practices

### 1. Separate Searchable and Non-Searchable Topics

Don't enable searchable globally if only some topics need search:

```bash
# Create dedicated searchable topics
./chronik-server start  # Default: non-searchable

# Create specific searchable topic via API
kafka-topics.sh --create --topic audit-logs --config searchable=true
```

### 2. Consider Cluster Mode Carefully

In cluster mode, searchable topics have ~33% overhead. Consider:
- Using standalone mode for search-heavy workloads
- Separating search workloads from high-throughput pipelines
- Accepting the latency trade-off if search is critical

### 3. Monitor Performance

Key metrics to watch:
- `chronik_realtime_indexer_lag_seconds` - Indexing lag
- `chronik_search_query_latency_seconds` - Search latency
- `chronik_produce_latency_seconds` - Produce latency impact

### 4. Capacity Planning

Searchable topics require additional resources:
- **CPU**: ~10-20% additional for indexing
- **Memory**: Tantivy index cache
- **Disk**: Index storage (typically 10-30% of message size)

## Migration Guide

### Enabling Search on Existing Topics

Existing non-searchable topics can be made searchable, but historical messages won't be indexed automatically. Options:

1. **Create new searchable topic** and migrate data
2. **Run batch indexer** on historical WAL segments
3. **Accept that only new messages** will be searchable

### Disabling Search

To disable search on a topic:
- Update topic config: `searchable=false`
- New messages won't be indexed
- Existing indexes remain until cleaned up

## Troubleshooting

### Messages Not Appearing in Search

1. **Check topic is searchable:**
   ```bash
   kafka-topics.sh --describe --topic my-topic
   # Look for searchable=true in config
   ```

2. **Check indexer is running:**
   ```bash
   curl http://localhost:9091/metrics | grep indexer
   ```

3. **Check for indexing errors:**
   ```bash
   grep "indexer" /var/log/chronik/server.log
   ```

### High Latency on Searchable Topics

1. Reduce indexing batch size
2. Increase indexer thread count
3. Consider non-searchable for latency-critical topics

### Index Corruption

If the search index becomes corrupted:
```bash
# Stop server
./chronik-server stop

# Remove index directory
rm -rf /data/indexes/

# Restart - index will rebuild from WAL
./chronik-server start
```

## See Also

- [BASELINE_PERFORMANCE.md](../BASELINE_PERFORMANCE.md) - Full benchmark results
- [docs/realtime_indexing.md](realtime_indexing.md) - Indexer architecture
- [docs/WAL_AUTO_TUNING.md](WAL_AUTO_TUNING.md) - WAL performance tuning
