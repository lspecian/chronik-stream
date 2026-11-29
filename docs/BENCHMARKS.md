# Chronik Stream Microbenchmarks

**Measured**: 2026-11-28 on v2.20.10 (`cargo bench -p chronik-columnar`)
**Machine**: AMD Ryzen 9 5900HX (8 cores / 16 threads), 30 GB, NVMe, Linux 7.0

In-process [Criterion](https://github.com/bheisler/criterion.rs) benchmarks of
the columnar (Arrow/Parquet), SQL (DataFusion) and vector (HNSW) components, run
on synthetic records. They time a component on its own, with no network, no
Kafka produce and no other load, so they bound what each component can do; the
end-to-end figures are in [BASELINE_PERFORMANCE.md](../BASELINE_PERFORMANCE.md),
[BARE_METAL_PERFORMANCE.md](../BARE_METAL_PERFORMANCE.md) and
[SCALE_VALIDATION_REPORT.md](SCALE_VALIDATION_REPORT.md#re-measured-2026-11-28-v22010-clients-inside-the-cluster).

Every value is Criterion's median estimate. The previous version of this page
(v2.2.22, 2025-12-31) gave rounded "~" figures with no recorded run behind them;
they are replaced, not compared.

---

## Running Benchmarks

```bash
# All columnar benchmarks (about an hour)
cargo bench -p chronik-columnar

# One group
cargo bench -p chronik-columnar -- record_conversion
cargo bench -p chronik-columnar -- sql_
cargo bench -p chronik-columnar -- vector_

# Save a baseline to compare against later (target/criterion/)
cargo bench -p chronik-columnar -- --save-baseline main
```

---

## Parquet Conversion

### Record conversion (Kafka records → Arrow RecordBatch)

| records | time | throughput |
|---:|---:|---:|
| 1,000 | 32.7 µs | 30.6 M records/s |
| 10,000 | 322 µs | 31.0 M records/s |
| 50,000 | 5.04 ms | 9.9 M records/s |

### Parquet write, 10,000 records, by codec

| codec | time | throughput |
|---|---:|---:|
| none | 2.12 ms | 4.71 M records/s |
| Snappy | 2.73 ms | 3.67 M records/s |
| LZ4 | 2.81 ms | 3.55 M records/s |
| Zstd | 3.68 ms | 2.72 M records/s |
| Gzip | 10.58 ms | 0.95 M records/s |

### End to end (convert + Zstd Parquet write)

| records | time | throughput |
|---:|---:|---:|
| 1,000 | 590 µs | 1.69 M records/s |
| 10,000 | 4.68 ms | 2.14 M records/s |
| 50,000 | 26.3 ms | 1.90 M records/s |
| 10,000 with an embedding column | 3.14 ms | 3.19 M records/s |

---

## SQL Queries (DataFusion over one Parquet file)

| query | 1,000 rows | 10,000 rows | 50,000 rows | 100,000 rows |
|---|---:|---:|---:|---:|
| `SELECT *` | 530 µs | 1.01 ms | 1.01 ms | — |
| `COUNT(*)` | 551 µs | 550 µs | — | 659 µs |
| `WHERE _partition = …` | — | 1.90 ms | 2.02 ms | 3.96 ms |
| `WHERE _offset BETWEEN …` | — | 1.94 ms | 1.94 ms | 2.02 ms |
| `GROUP BY _partition` | — | 962 µs | 1.15 ms | 1.14 ms |
| `MIN`/`MAX` | — | 1.05 ms | 2.77 ms | 1.54 ms |

`EXPLAIN`: 497 µs for a simple select, 989 µs for a complex query. Planning
dominates at these sizes: a query over 100,000 rows costs about the same as one
over 1,000.

---

## Vector Search (HNSW)

Defaults unless stated: 384 dimensions (all-MiniLM-L6-v2 sized), cosine,
`m=16`, `ef_construction=100`, `ef_search=50`, k=10.

### Index build

| vectors | time | throughput |
|---:|---:|---:|
| 1,000 | 1.00 s | ~1,000 vectors/s |
| 5,000 | 3.50 s | ~1,430 vectors/s |
| 10,000 | 7.02 s | ~1,420 vectors/s |

### Search latency

| | latency |
|---|---:|
| 1,000 vectors | 273 µs |
| 10,000 vectors | 305 µs |
| 50,000 vectors | 3.24 ms |
| k = 10 / 50 / 100 / 200 (10,000 vectors) | 297 / 297 / 296 / 296 µs |
| one of 6 partitions | 399 µs |
| all 6 partitions | 1.88 ms |

### Distance metric

| metric | latency |
|---|---:|
| dot product | 104 µs |
| Euclidean | 179 µs |
| cosine | 284 µs |

### Dimensions

| dimensions | latency |
|---:|---:|
| 128 | 121 µs |
| 384 | 279 µs |
| 768 | 602 µs |
| 1,536 | 1.15 ms |

### HNSW `m`

| `m` | latency |
|---:|---:|
| 8 | 281 µs |
| 16 | 265 µs |
| 32 | 276 µs |
| 64 | 373 µs |

Search time grows roughly linearly with dimensions and is flat in k up to 200.
Building the index is the expensive side: about 1,400 vectors/s on one thread,
which is why the hot vector path (brute force over recent vectors) serves new
records until they are indexed. In a cluster the embedding call usually costs
more than either (see SCALE_VALIDATION_REPORT.md).

---

## Tips

### Parquet

1. **Compression**: Zstd costs ~1.7× an uncompressed write and is the default;
   LZ4 or Snappy when write latency matters more than file size. Gzip is 3–5×
   slower than the rest.
2. **Projection**: SELECT only needed columns.

### SQL

1. **Predicate pushdown**: filter on `_partition`, `_offset`, `_timestamp`.
2. **Projected columns** (`columnar.projection`, `columnar.columns`) answer
   filters and GROUP BY in 2–3 ms over 1M records, against ~100 ms decoding the
   JSON value (`tests/cluster/bench_projection.sh`, 2026-11-28).

### Vector Search

1. **Dimensions**: a 384-dimension model searches ~2× faster than a 768 one.
2. **Metric**: dot product on normalised vectors is cosine at ~⅓ the cost.
3. **`m`**: 16 is the sweet spot here; 64 is 40% slower with no gain measured.

---

## Methodology

Criterion defaults (3 s warm-up, 5 s measurement, 100 samples, fewer for the
slow index builds). Numbers vary by a few percent between runs; compare runs on
the same machine with `--save-baseline` / `--baseline`.

---

## Related Documentation

- [Columnar Storage Guide](COLUMNAR_STORAGE_GUIDE.md) - Configuration and usage
- [Vector Search Guide](VECTOR_SEARCH_GUIDE.md) - HNSW tuning
- [API Reference](API_REFERENCE.md) - All endpoints
