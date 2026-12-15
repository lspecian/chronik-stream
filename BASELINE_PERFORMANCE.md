# Baseline Performance

**Throughput measured 2026-12-14 on v2.23.1** (round-trip and batched;
single-record latency 2026-11-28 on v2.20.10) at 1024 producers, with the io_uring WAL path disabled.
The previous measurement (2026-08-13/16) is kept at the bottom for comparison.

> ### Everything measured before 2026-08-13 was deleted, not archived
>
> Every cluster figure this repo published before then was taken while
> replication was silently disabled: `acks=1` and `acks=all` replicated
> **nothing** until PR #29, so a "3-node cluster at acks=1" number described one
> node writing to its own disk. They are gone rather than annotated: a table of
> invalid numbers with a warning above it is worse than no table, because the
> warning is read once and the numbers get cited forever. The tell was visible
> in the old data — standalone `acks=all` was reported *faster* than `acks=1`
> (347,585 vs 309,590 msg/s), which is only possible if `acks=all` was not
> waiting for anything.

---

## Hardware

These numbers come from **one developer machine**, not a server. Stated up front
because it is the single most important caveat: the 3-node shape runs three
brokers on this one box, sharing its disk, cores and loopback.

| | |
|---|---|
| CPU | AMD Ryzen 9 5900HX (8 cores / 16 threads) |
| Memory | 30 GB |
| Storage | NVMe SSD (Crucial P5) |
| OS | Linux 7.0 (6.11 for the August figures) |

Bare-metal numbers on the Dell cluster: `BARE_METAL_PERFORMANCE.md`.

## Method

`chronik-bench`, 1024 concurrent producers, 256-byte messages, 30 s measured
after a warmup, 3 partitions, no compression, **WAL profile left at its
default**. Rates are the harness's summary figure: total messages over the
measured window, excluding the warmup.

**Every figure is the median of three runs, each on a freshly started cluster**
(the individual samples are listed). A single measurement is not reproducible
on this box: three brokers, a load generator and the page cache share one
machine, and whatever ran before leaves the disk busy. The harness tears each
cluster down, waits for the ports to close and the disk to drain, and reports a
median.

Reproduce: `tests/cluster/perf_matrix.sh`.

`chronik-bench` measures **round-trip throughput at a fixed concurrency** — each
producer waits for its acknowledgement. It is not a maximum-batched-throughput
benchmark; for that, see the kcat figures below.

## Single node

No replication to do, so this is the ceiling of the local write path.

| acks | throughput | p99 | samples |
|---|---:|---:|---|
| 0 | **865,250 msg/s** (211.24 MB/s) | 5.92 ms | 847,159 · 876,855 · 865,250 |
| 1 | **289,339 msg/s** (70.64 MB/s) | 15.93 ms | 337,021 · 156,046 · 289,339 |
| all | **340,269 msg/s** (83.07 MB/s) | 11.49 ms | 340,269 · 341,457 · 337,897 |

`acks=1` and `acks=all` should be level: with no followers the in-sync set
is the leader alone, so `acks=all` waits for its own fsync and nothing more.
The remaining **2.5× gap to `acks=0`** is that fsync. `acks=1` came in below
`acks=all` here because of one low run (156,046); its other two (337,021 and
289,339) bracket `acks=all`.

Against v2.22.1 the single-node rows are 4–21% lower. In alternating A/B
rounds of the two release binaries (`perf_ab_single.sh`) the gap was 5–11%;
v2.23.0 doubled the archive builds the indexer runs at once (half the cores,
up to 16), which on this box likely compete with the client and broker in a
30 s run. The produce path itself did not change for uncompressed records.
`acks=0` is still below v2.20.10's 1,097,474, a drop that came between
v2.20.10 and v2.21.1 and is not explained.

## Three nodes, RF=3, min_insync_replicas=2

Follower-pull replication running; every record reaches all three nodes.

| acks | throughput | p99 | samples |
|---|---:|---:|---|
| 0 | **267,766 msg/s** (65.37 MB/s) | 20.99 ms | 274,796 · 267,766 · 256,215 |
| 1 | **120,352 msg/s** (29.38 MB/s) | 37.76 ms | 119,191 · 120,352 · 150,087 |
| all | **122,061 msg/s** (29.80 MB/s) | 39.52 ms | 122,061 · 119,819 · 130,947 |

`acks=all` is level with `acks=1` here (4% below on v2.22.1, 18% on v2.20.10,
2.1× in August). The
difference is the follower side: a follower that was measurably behind used to
be ejected from the in-sync set by a record-count bound (`CHRONIK_REPLICA_LAG_MAX_ENTRIES`,
10,000 by default until v2.17.0), and every ejection and re-admission stalled
`acks=all` writes. The bound is now time-based, as in Kafka. The 10× low
outliers the August table flagged (7,758 and 6,277 msg/s, one run in three) did
not recur: the samples here sit within 10% of their median, except one high
`acks=1` run (150,087).

Single-record latency on this cluster (`tests/cluster/acks_all_latency.sh`):

| | |
|---|---:|
| `acks=all`, first write to a new topic | 39 ms |
| `acks=1`, steady state, per request | 12 ms |
| `acks=all`, steady state, per request | 13 ms |

## Batched throughput, for contrast

The same 3-node cluster measured with `kcat`, which batches thousands of records
per request instead of waiting per message (`tests/cluster/perf_replication.sh`,
200,000 × 100 B, median of three):

| acks | throughput |
|---|---:|
| 0 | 1,075,268 msg/s |
| 1 | 980,392 msg/s |
| all | 970,873 msg/s |

All three stored 200,001 records with zero client errors. These answer a
different question — how fast the broker ingests when the client batches — and
should never be compared against the round-trip table above.

## Against the August measurement

| | 2026-08-13/16 | 2026-11-28 (v2.20.10) | 2026-12-06 (v2.22.1) | 2026-12-14 (v2.23.1) |
|---|---:|---:|---:|---:|
| single, acks=0 | 515,903 | 1,097,474 | 936,276 | 865,250 |
| single, acks=1 | 230,071 | 319,124 | 364,430 | 289,339 |
| single, acks=all | 222,059 | 310,730 | 353,372 | 340,269 |
| 3-node, acks=0 | 171,398 | 230,674 | 253,982 | 267,766 |
| 3-node, acks=1 | 85,948 | 108,234 | 141,704 | 120,352 |
| 3-node, acks=all | 40,686 | 88,555 | 135,579 | 122,061 |
| batched, acks=0 | 961,538 | 1,111,111 | 1,219,512 | 1,075,268 |
| batched, acks=1 | 772,200 | 680,272 | 966,183 | 980,392 |
| batched, acks=all | 542,005 | 406,504 | 921,658 | 970,873 |

**v2.17.0 to v2.20.9 lost half their `acks=0` throughput to a bug**, fixed in
v2.20.10: every turn a connection's pipelined Produce requests took woke every
waiting request of that connection (CHANGELOG 2.20.10). `acks=0` keeps the most
requests in flight, so it paid the most; on v2.20.8 single-node `acks=0` was
461,860 msg/s. An A/B against v2.17.0 at the time found no difference — both
binaries had the bug. Over loopback the collapse stayed partial; on three
machines over a network it cost 98% (BARE_METAL_PERFORMANCE.md).

**Batched `acks=1` and `acks=all` were below August on v2.20.10**, and v2.17.0 measured the
same as v2.20.9 there (436,681 and 440,528 against 426,439 and 437,636 msg/s,
same machine and day, alternating which binary goes first), so the difference
was the machine (kernel 6.11 → 7.0, and what else it runs), not the code.
v2.22.0 stores each batch in the WAL once instead of three times, and batched
`acks=1` and `acks=all` rose to 980,392 and 952,380 (v2.22.1: 966,183 and
921,658), above August.

A/B scripts: single node `tests/cluster/perf_ab_single.sh <old> <new>`;
batched `CHRONIK_BIN=<binary> tests/cluster/perf_replication.sh`, alternating.

## What is not measured here

- **Bare metal.** All of the above is one machine, with the client sharing it
  with all three brokers. `BARE_METAL_PERFORMANCE.md` has the Dell cluster over
  a real network with the client on a separate machine.
- **Consume throughput.** `chronik-bench -m consume` exists; these runs are
  produce-only.
- **Searchable topics** are measured separately: every record is also indexed,
  which costs 59–82% of this throughput at 256 B ([docs/SEARCHABLE_TOPICS.md](docs/SEARCHABLE_TOPICS.md#performance-impact)).
  Columnar and vector topics are not measured here.
