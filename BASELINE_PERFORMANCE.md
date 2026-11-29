# Baseline Performance

**Measured 2026-11-28 on v2.20.10** (round-trip and batched throughput,
single-record latency) at 1024 producers, with the io_uring WAL path disabled.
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
| 0 | **1,097,474 msg/s** (267.94 MB/s) | 2.90 ms | 1,077,368 · 1,143,466 · 1,097,474 |
| 1 | **319,124 msg/s** (77.91 MB/s) | 7.08 ms | 317,035 · 319,124 · 321,541 |
| all | **310,730 msg/s** (75.86 MB/s) | 7.81 ms | 310,730 · 310,476 · 317,639 |

`acks=1` and `acks=all` are level, and that is correct: with no followers the
in-sync set is the leader alone, so `acks=all` waits for its own fsync and
nothing more. The remaining **3.4× gap to `acks=0`** is that fsync.

## Three nodes, RF=3, min_insync_replicas=2

Follower-pull replication running; every record reaches all three nodes.

| acks | throughput | p99 | samples |
|---|---:|---:|---|
| 0 | **230,674 msg/s** (56.32 MB/s) | 19.84 ms | 244,711 · 214,695 · 230,674 |
| 1 | **108,234 msg/s** (26.42 MB/s) | 27.01 ms | 107,603 · 108,234 · 109,128 |
| all | **88,555 msg/s** (21.62 MB/s) | 32.09 ms | 88,555 · 93,439 · 87,833 |

`acks=all` costs **18% over `acks=1`** here, against 2.1× in August. The
difference is the follower side: a follower that was measurably behind used to
be ejected from the in-sync set by a record-count bound (`CHRONIK_REPLICA_LAG_MAX_ENTRIES`,
10,000 by default until v2.17.0), and every ejection and re-admission stalled
`acks=all` writes. The bound is now time-based, as in Kafka. The 10× low
outliers the August table flagged (7,758 and 6,277 msg/s, one run in three) did
not recur; the lowest sample here is 80,238 against 97,6xx.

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
| 0 | 1,111,111 msg/s |
| 1 | 680,272 msg/s |
| all | 406,504 msg/s |

All three stored 200,001 records with zero client errors. These answer a
different question — how fast the broker ingests when the client batches — and
should never be compared against the round-trip table above.

## Against the August measurement

| | 2026-08-13/16 | 2026-11-28 (v2.20.10) | |
|---|---:|---:|---|
| single, acks=0 | 515,903 | 1,097,474 | 2.1× |
| single, acks=1 | 230,071 | 319,124 | +39% |
| single, acks=all | 222,059 | 310,730 | +40% |
| 3-node, acks=0 | 171,398 | 230,674 | +35% |
| 3-node, acks=1 | 85,948 | 108,234 | +26% |
| 3-node, acks=all | 40,686 | 88,555 | 2.2× |
| batched, acks=0 | 961,538 | 1,111,111 | +16% |
| batched, acks=1 | 772,200 | 680,272 | −12% |
| batched, acks=all | 542,005 | 406,504 | −25% |

**v2.17.0 to v2.20.9 lost half their `acks=0` throughput to a bug**, fixed in
v2.20.10: every turn a connection's pipelined Produce requests took woke every
waiting request of that connection (CHANGELOG 2.20.10). `acks=0` keeps the most
requests in flight, so it paid the most; on v2.20.8 single-node `acks=0` was
461,860 msg/s. An A/B against v2.17.0 at the time found no difference — both
binaries had the bug. Over loopback the collapse stayed partial; on three
machines over a network it cost 98% (BARE_METAL_PERFORMANCE.md).

**Batched `acks=1` and `acks=all` are below August**, and v2.17.0 measures the
same as v2.20.9 there (436,681 and 440,528 against 426,439 and 437,636 msg/s,
same machine and day, alternating which binary goes first), so the difference
is the machine (kernel 6.11 → 7.0, and what else it runs), not the code.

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
