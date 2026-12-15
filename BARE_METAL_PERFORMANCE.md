# Bare-Metal Performance

Produce throughput and latency for a 3-node Chronik cluster on dedicated
hardware (three Dell R630s), with replication active. **Every figure in the
1 GbE and 10 GbE matrices was re-measured 2026-12-14/15 on v2.23.1**; the
previous measurements are kept beside them. Sections marked *2026-08* are from
an older measurement and were not repeated. On 10 GbE with clients inside the
cluster and data on the PERC disks, v2.23.1 pipelines 3.22M msg/s at 256 B
`acks=0`, 835,158 at `acks=1` and 692,020 at `acks=all`; round trip 483,363 /
338,776 / 188,175.

| 256 B, 1024 producers, 1 GbE, broker data on the PERC disk | msg/s | p99 |
|---|---:|---:|
| `acks=0` | 318,676 | 11.3 ms |
| `acks=1` | 149,355 | 23.3 ms |
| `acks=all` | 149,156 | 21.6 ms |

All figures are the median of three runs on a freshly started cluster, with the
individual samples published beside them.

---

## Round-trip throughput

1024 concurrent producers, each awaiting delivery before sending again;
3 partitions, RF=3, `min_insync_replicas=2`, `--linger-ms 0`, 30-second runs,
default WAL profile. Load generated from a fourth machine (a laptop on the same
1 GbE switch), so no broker shares a host with the client.
`BAREMETAL_REMOTE=/storage/chronik-baremetal tests/cluster/baremetal.sh all`.

### 256-byte messages (v2.23.1, 2026-12-14)

| `acks` | throughput | bandwidth | p99 | leader NIC peak | samples (msg/s) | v2.20.10 |
|---|---:|---:|---:|---:|---|---:|
| `0` | **318,676 msg/s** | 77.80 MB/s | 11.29 ms | 925 Mbit/s | 287,603 · 323,143 · 318,676 | 336,049 |
| `1` | **149,355 msg/s** | 36.46 MB/s | 23.30 ms | 553 Mbit/s | 149,355 · 140,296 · 150,732 | 91,640 |
| `all` | **149,156 msg/s** | 36.42 MB/s | 21.60 ms | 522 Mbit/s | 149,156 · 141,557 · 149,276 | 96,572 |

### 1 KB messages (v2.23.1, 2026-12-14)

| `acks` | throughput | bandwidth | p99 | leader NIC peak | samples (msg/s) | v2.20.10 |
|---|---:|---:|---:|---:|---|---:|
| `0` | **91,120 msg/s** | 88.98 MB/s | 34.98 ms | 952 Mbit/s | 91,520 · 91,120 · 88,296 | 91,554 |
| `1` | **73,497 msg/s** | 71.78 MB/s | 52.96 ms | 880 Mbit/s | 73,675 · 73,497 · 55,250 | 67,950 |
| `all` | **64,316 msg/s** | 62.81 MB/s | 36.45 ms | 759 Mbit/s | 64,316 · 64,348 · 63,911 | 38,114 |

`acks=0` is bound by the link: the leader's NIC peaked at 925 and 952 Mbit/s
of 1 Gbit, so it cannot go faster here, and 256 B is within the spread of its
samples of v2.20.10's figure. `acks=1` and `acks=all` rose 54–69% (8% at 1 KB
`acks=1`, which now peaks at 880 Mbit/s): v2.22.0 stores each batch in the WAL
once instead of three times, v2.22.1 finds a follower's offset in the in-memory
log tail by binary search, and v2.22.2 lets an `acks=1` produce wait for its
own commit receipt and serves follower fetches from that tail without copying
it under the commit lock. At 256 B `acks=all` matches
`acks=1`: each producer's wait is the leader's fsync either way, and the
follower round trip overlaps it; at 1 KB it runs at 88% of `acks=1` (56% on
v2.20.10).

### Against the previous measurements

| | 2026-08 (v2.11.0) | 2026-11-28 (v2.20.10) | 2026-12-14 (v2.23.1) | vs 2026-08 |
|---|---:|---:|---:|---:|
| 256 B `acks=0` | 162,230 | 336,049 | 318,676 | 2.0× |
| 256 B `acks=1` | 42,804 | 91,640 | 149,355 | 3.5× |
| 256 B `acks=all` | 18,589 | 96,572 | 149,156 | 8.0× |
| 1 KB `acks=0` | 72,451 | 91,554 | 91,120 | 1.3× |
| 1 KB `acks=1` | 12,727 | 67,950 | 73,497 | 5.8× |
| 1 KB `acks=all` | 10,624 | 38,114 | 64,316 | 6.1× |

The August run kept broker data in the home directory, on the root volume; the
same PERC controller fronts both, so the storage is comparable. The gains to
2026-11-28 are the replication and produce-path fixes (v2.16–v2.17: follower
lag bound, acks=all fencing; v2.20.10: the produce-order fix below); those
since are the WAL and replication changes above.

### A regression this benchmark found

Between v2.17.0 and v2.20.9 this table could not have been reproduced: at 1024
producers, `acks=1` measured **~1,700 msg/s with p99 ~1.9 s**. A connection's
pipelined Produce requests take offsets in send order (v2.17.0), and every turn
that passed woke every waiting request of the connection. With a thousand
requests in flight over a few connections, the brokers spent their time on
wake-ups, the queue grew, and each turn cost more. At 64 producers it was
invisible (~65,000 msg/s), and on one machine over loopback the queue drained
before it ran away, so `BASELINE_PERFORMANCE.md` never showed it. Bisected to
one commit on this cluster; fixed in v2.20.10, where a turn wakes only the next
request (CHANGELOG 2.20.10).

### Storage: PERC volume versus consumer NVMe

Each Dell has two SATA SSDs behind a PERC H730P RAID controller with a
non-volatile write cache, and a consumer NVMe SSD (Kingston NV3 / Crucial P3,
T500 — no power-loss protection). The same benchmark (2026-11-28, v2.20.10, not
repeated) with broker data on the
NVMe:

| | PERC `/storage` | NVMe `/nvme` | NVMe vs PERC |
|---|---:|---:|---:|
| 256 B `acks=0` | 336,049 | 333,078 | −1% |
| 256 B `acks=1` | 91,640 (p99 31 ms) | 79,983 (p99 49 ms) | −13% |
| 256 B `acks=all` | 96,572 (p99 23 ms) | 65,547 (p99 62 ms) | −32% |
| 1 KB `acks=0` | 91,554 | 94,068 | +3% |
| 1 KB `acks=1` | 67,950 (p99 67 ms) | 45,329 (p99 143 ms) | −33% |
| 1 KB `acks=all` | 38,114 (p99 52 ms) | 26,054 (p99 168 ms) | −32% |

Every acknowledged write waits for an fsync, and a synchronous 4 KB write takes
**0.15 ms** on the PERC volume against **1.87 ms** on the NVMe (`dd oflag=dsync`,
2,000 writes). The SSDs behind the PERC are slower than the NVMe at raw writes;
the difference is the controller's protected cache, which confirms a write as
soon as it holds it, while the consumer NVMe has no protected cache and must
commit to flash first. `acks=0` does not wait and is the same on both. For the
write-ahead log, a controller with a non-volatile write cache beats a consumer
NVMe without power-loss protection; the NVMe's raw speed shows in bulk
throughput and reads.

---

## Clients inside the cluster

The tables above use one client machine, whose single 1 GbE link and laptop CPU
bound `acks=0`. The same cluster type measured with the clients spread across
the three Dells: a ChronikCluster on the Dell MicroK8s cluster (data on the
PERC disk), next to the live clusters on the same machines, v2.20.10.

**Kafka produce, `chronik-bench` as a 3-pod Job** (one pod per node, 256 B,
30 s; `tests/k8s-perf/run-chronik-bench-job.sh`):

| producers | `acks=1` | `acks=all` |
|---|---|---|
| 3 × 21 | ~44,000–50,000 msg/s, p99 ~2.5 ms | 18,275 msg/s, p99 4.8 ms |
| 3 × 342 | 93,982 msg/s, p99 41 ms | 110,874 msg/s, p99 16 ms |

(At 3 × 342 producers v2.20.9 measured 7,950 and 8,987 msg/s — the regression
above.)

**HTTP ingest** (k6 → 6 ingestor pods → Kafka, `acks=all`;
`tests/k8s-perf/k6-scripts/load-test.js`, a ramp to 500 virtual users with think
time): 649,017 messages in ~4 minutes, every one landed (broker end offsets grew
by exactly what the clients sent), HTTP produce latency p50 14–29 ms, p95
300–390 ms, no failed requests. This is a load test, not a ceiling test.

## On 10 GbE, clients inside the cluster (2026-12-04 to 12-15)

The Dells' pod network moved to 10 GbE (each node's 10 GbE port is the active
link of an active-backup bond; 9.3 Gbit/s node to node). Measured on a
ChronikCluster `stress` (3 brokers, one per Dell, data on the NVMe for the
tables below, on the PERC volume for the sustained runs and the v2.22.1
matrix after them, raw
segments and archives on an S3 store — RustFS on the PERC disks), built from
main after v2.21.1 (the `acks=0` backpressure below), WAL profile `high`,
produce profile `balanced`. The clients run as Kubernetes Jobs, one pod per
Dell, so each client shares its host with a broker. Before every run the
harness waits until all three nodes write under 20 MB/s and the object store is
idle, so no run inherits the previous one's archiving. Every run's records were
counted afterwards from the brokers' end offsets: all landed in every run.
Three rounds of the whole matrix; the tables give the median and each round in
order. Runs: `tests/k8s-perf/stress-bench.sh` (round trip) and
`tests/k8s-perf/stress-pipe.sh` (pipelined).

**Round trip** (`chronik-bench`, 3 pods × 342 producers each awaiting its
acknowledgement, 3 partitions, RF=3, 30 s):

| | msg/s (median) | rounds 1 · 2 · 3 | worst p99 |
|---|---:|---|---:|
| 256 B `acks=0` | **366,465** | 311,798 · 419,956 · 366,465 | 38 ms |
| 256 B `acks=1` | **90,926** | 90,926 · 84,151 · 106,522 | 79 ms |
| 256 B `acks=all` | **72,990** | 67,702 · 72,990 · 73,789 | 75 ms |
| 1 KB `acks=0` | **139,702** | 139,702 · 165,182 · 132,536 | 49 ms |
| 1 KB `acks=1` | **49,687** | 49,687 · 46,475 · 51,380 | 150 ms |
| 1 KB `acks=all` | **48,884** | 51,102 · 43,383 · 48,884 | 110 ms |

These match the 1 GbE figures above: a producer that waits for every
acknowledgement is bound by the round trip (fsync plus, for `acks=all`, the
follower), not by the link.

**Pipelined** (`kafka-producer-perf-test`, 3 pods × 2 producers, asynchronous
sends, 256 KB batches, linger 10 ms, 5 requests in flight per connection,
12 partitions, RF=3; 30M records at 256 B, 12M at 1 KB):

| | msg/s (median) | rounds 1 · 2 · 3 | MB/s (median) | `acks=all` refusals |
|---|---:|---|---:|---|
| 256 B `acks=0` | **1,945,751** | 1,945,751 · 2,274,690 · 1,768,402 | 475 | — |
| 256 B `acks=1` | **1,575,895** | 1,549,660 · 1,691,761 · 1,575,895 | 385 | — |
| 256 B `acks=all` | 783,998 | **974,838** · 783,998 · 405,772 | 191 | 0 · 0 · 88 |
| 1 KB `acks=0` | **337,925** | 314,122 · 535,757 · 337,925 | 330 | — |
| 1 KB `acks=1` | 308,598 | 500,122 · 308,598 · 225,496 | 301 | — |
| 1 KB `acks=all` | 96,795 | 210,531 · 96,795 · 79,893 | 95 | 0 · 36 · 138 |

The p99 of a pipelined run is the time a record waits in the client's queue at
full load (seconds), not a latency figure; the round-trip table gives those.

**The pipelined `acks=all` rows above are bursts on consumer NVMe, not a
sustained rate.** They fall across rounds (974,838 → 783,998 → 405,772 msg/s
at 256 B) and vary run to run, with followers leaving the in-sync set and
writes refused. The drives explain it: during a slow run the Kingston NV3 on
dell-1 took 170–400 ms per write at 90–97% busy (the Crucial T500 25–110 ms,
the P3 under 3 ms). Consumer NVMe has no power-loss protection, so every
fsync waits for flash, and once its fast write area fills it slows sharply
until it has been idle a while; dell-1's drive also carries the live clusters.
A fresh run after a long idle period was fast, back-to-back runs were not.

**Sustained, on the PERC disks.** The same cluster recreated on the PERC
volume (`perc-storage`), 256 B `acks=all` pipelined, back to back, every run
30M of 30M records landed:

| build | runs (msg/s) | median | worst p99 | in-sync changes / run | refusals |
|---|---|---:|---:|---|---|
| v2.21.x | 245,855 · 244,628 · 241,538 · 237,079 | 243,083 | 30–37 s | 24–36 | 0–123 |
| **v2.22.0** | 865,278 · 722,039 · 697,201 · 801,397 · 749,190 · 683,049 | **735,615** | 13–18 s | 8–16 | 0 |

The v2.22.0 runs (2026-12-05) spread ±12% around the median with no trend:
the fourth ran without a restart, the fifth and sixth after restarting every
broker, and broker memory stayed between 0.1 and 1.8 GB. Each broker used
about 3 of its 32 cores; the PERC volumes averaged 23–72% busy and peaked at
89–94%, so a run goes at the pace of whichever disk is busiest.

**Write amplification was the limit.** Up to v2.21.x a WAL entry held each
batch three times: the decoded records, the records section as received, and
the whole original batch (kept so Java clients' CRCs verify). About 60 MB/s of
payload was all 200 MB/s of disk carried. v2.22.0 stores a v2 batch once, as
the batch itself. Per node, per payload byte (every node holds a full copy):

| per node | v2.21.x (one run, 7.7 GB) | v2.22.0 (three runs, 23.0 GB) |
|---|---:|---:|
| broker process | 24.7 GB · 3.2× | 24.0 GB · **1.04×** |
| S3 store (RustFS; compressed raw segments) | 2.6 GB · 0.34× | 8.0 GB · 0.35× |
| PERC device, total | 27.7 GB · 3.6× | 32.8 GB · **1.42×** |

The `acks=0` and `acks=1` rows at 256 B held steady on the NVMe as well.

**The whole matrix on the PERC disks, v2.22.1 (2026-12-06).** Same cluster,
harness and three rounds as the NVMe tables above, broker data on
`perc-storage`. Every pipelined run landed all its records, with no `acks=all`
refusals.

| round trip | msg/s (median) | rounds 1 · 2 · 3 | worst p99 | NVMe, v2.21.1 |
|---|---:|---|---:|---:|
| 256 B `acks=0` | **466,049** | 466,049 · 423,533 · 468,455 | 26 ms | 366,465 |
| 256 B `acks=1` | **147,503** | 151,290 · 147,503 · 140,492 | 21 ms | 90,926 |
| 256 B `acks=all` | **239,036** | 229,495 · 248,342 · 239,036 | 7 ms | 72,990 |
| 1 KB `acks=0` | **206,056** | 206,056 · 173,368 · 215,477 | 58 ms | 139,702 |
| 1 KB `acks=1` | **94,814** | 86,036 · 96,421 · 94,814 | 32 ms | 49,687 |
| 1 KB `acks=all` | **130,474** | 135,930 · 130,474 · 93,836 | 88 ms | 48,884 |

| pipelined | msg/s (median) | rounds 1 · 2 · 3 | MB/s (median) | NVMe, v2.21.1 |
|---|---:|---|---:|---:|
| 256 B `acks=0` | **3,197,094** | 3,197,094 · 3,235,588 · 3,187,265 | 781 | 1,945,751 |
| 256 B `acks=1` | **810,581** | 788,217 · 876,015 · 810,581 | 198 | 1,575,895 |
| 256 B `acks=all` | **730,348** | 748,079 · 730,348 · 728,545 | 178 | 783,998 |
| 1 KB `acks=0` | **578,100** | 781,024 · 565,042 · 578,100 | 565 | 337,925 |
| 1 KB `acks=1` | **193,481** | 193,481 · 196,200 · 179,508 | 189 | 308,598 |
| 1 KB `acks=all` | **170,368** | 174,432 · 170,368 · 164,999 | 166 | 96,795 |

Round trip is higher than the v2.21.1 NVMe figures at every size and level.
`acks=all` now beats `acks=1` (239,036
against 147,503 msg/s at 256 B, p99 7 against 21 ms); the two wait for the
commit by different paths, and why `acks=1`'s is slower is not yet
explained. Pipelined `acks=1` and `acks=all` sit at 165–200 MB/s, steady across rounds:
about what a PERC volume sustains (each wrote 180–210 MB/s at 90–95% busy in
the v2.21.x runs), so these rows are disk-bound. On the NVMe `acks=1` reached
385 MB/s. `acks=0` does not wait for the disk and reached 781
MB/s.

v2.22.0 itself measured 20,572 msg/s round trip at 256 B `acks=1` (p99 over
400 ms): a follower's read of the in-memory log tail walked it from the
oldest record, under the lock every produce takes, and v2.22.0 had made that
tail three times longer. v2.22.1 finds the offset by binary search.

**The whole matrix again on v2.23.1 (2026-12-15).** Same cluster, PERC disks,
harness, gate and three rounds as the v2.22.1 matrix, image
`ghcr.io/lspecian/chronik-stream:2.23.1`. All 36 runs landed every record they
sent, with no `acks=all` refusals and no broker restarts.

| round trip | msg/s (median) | rounds 1 · 2 · 3 | worst p99 (median run) | v2.22.1 |
|---|---:|---|---:|---:|
| 256 B `acks=0` | **483,363** | 539,611 · 469,015 · 483,363 | 28 ms | 466,049 |
| 256 B `acks=1` | **338,776** | 380,633 · 300,835 · 338,776 | 9 ms | 147,503 |
| 256 B `acks=all` | **188,175** | 179,074 · 188,175 · 271,008 | 42 ms | 239,036 |
| 1 KB `acks=0` | **229,334** | 270,827 · 223,563 · 229,334 | 45 ms | 206,056 |
| 1 KB `acks=1` | **127,934** | 142,629 · 112,440 · 127,934 | 30 ms | 94,814 |
| 1 KB `acks=all` | **116,771** | 88,569 · 116,771 · 124,390 | 62 ms | 130,474 |

| pipelined | msg/s (median) | rounds 1 · 2 · 3 | MB/s (median) | v2.22.1 |
|---|---:|---|---:|---:|
| 256 B `acks=0` | **3,222,180** | 3,188,927 · 3,356,542 · 3,222,180 | 787 | 3,197,094 |
| 256 B `acks=1` | **835,158** | 780,147 · 835,158 · 867,060 | 204 | 810,581 |
| 256 B `acks=all` | **692,020** | 673,253 · 692,020 · 702,418 | 169 | 730,348 |
| 1 KB `acks=0` | **577,136** | 523,879 · 577,136 · 608,403 | 564 | 578,100 |
| 1 KB `acks=1` | **199,655** | 203,505 · 196,051 · 199,655 | 195 | 193,481 |
| 1 KB `acks=all` | **172,624** | 171,473 · 175,700 · 172,624 | 169 | 170,368 |

Round-trip `acks=1` is 35% (1 KB) to 130% (256 B) above v2.22.1: v2.22.2 lets
an `acks=1` produce wait for its own commit receipt instead of a task the
commit callback spawned, which had left many requests waiting ~17 ms. It now
runs above `acks=all`, as it should. Round-trip `acks=all` came out 10–20%
below v2.22.1, but its rounds spread wide (179,074 to 271,008 at 256 B, the
highest above v2.22.1's median), so no change is claimed either way. The
pipelined rows are within 5% of v2.22.1; `acks=1` and `acks=all` stay at
the PERC volume's ~200 MB/s.

**`acks=0` faster than the disk.** Before this build, pipelined `acks=0` at
these rates grew the brokers' memory until the kernel killed them: nothing
held back a client that does not wait for answers. A partition's WAL queue now
holds at most ten batches and a connection at most
`CHRONIK_CONNECTION_MAX_INFLIGHT_BYTES` (64 MB) of unhandled requests, past
which the broker stops reading the connection and TCP slows the client, as
Kafka does. Measured: no restarts, broker memory under 10 GB, every record
landed.

## Batched throughput (2026-08, not repeated)

`kcat` piping 5,000,000 records without awaiting individual acknowledgements, so
librdkafka batches for real. 256 B payloads. The client's own NIC is sampled
during each run, because at these rates it is a bottleneck candidate.

| `acks` | run 1 | run 2 | client tx (run 1) |
|---|---:|---:|---:|
| `0` | 429,737 msg/s | 429,368 msg/s | **983 Mbit/s (98% of link)** |
| `1` | 122,828 msg/s | 394,539 msg/s | 281 Mbit/s (28%) |
| `all` | 52,931 msg/s | 74,335 msg/s | 122 Mbit/s (12%) |

**`acks=0` here is a floor, not a ceiling.** It reproduces to 0.1% across runs
because it is pinned at the client's 1 GbE uplink at 98% utilisation. The broker
was never the constraint and would go faster behind a faster link.

**`acks=1` and `acks=all` batched are not reproducible, and no single figure is
claimed for them.** Two runs of an identical configuration returned 122,828 and
394,539 — a 3.2× spread, which is two behaviours rather than noise around a
value. Both runs stored every record with zero client errors, so this is not a
failure mode; the most likely cause is how partition leadership happens to
distribute across the three nodes, and therefore where the fsync load lands.
A median of those two numbers would carry no meaning, so none is given.

What is established: batching helps substantially, and the acks ordering is
monotonic in every individual run (`acks=0` > `acks=1` > `acks=all`).

### Scaling under batched load (2026-08)

36 producer processes across 8 load generators, 100 messages per batch, 256 B,
`acks=all`, constant concurrency for 3 minutes per step.

| concurrent producers | msg/s | batch latency | errors |
|---:|---:|---:|---:|
| 1,000 | 8,500 | 11.28 s | 0 |
| 3,000 | 23,741 | 12.04 s | 0 |
| 6,000 | 42,396 | 13.36 s | 0 |
| 12,000 | 82,643 | 13.62 s | 0 |
| 24,000 | **160,329** | 14.21 s | 0 |

Throughput scales close to linearly to 24,000 concurrent producers with no
errors. Batch latency is dominated by queueing at the client, not by the broker.

---

## What limits each number (2026-08)

Each broker's NIC was sampled during every run. On a 1 GbE link (~940 Mbit/s
usable) the results split cleanly, and the split matters more than any single
number:

- **`acks=0` and `acks=1` are transport-bound.** 573–943 Mbit/s, i.e. 61–98% of
  line rate. Sender-side optimisation will not move these; a faster fabric will.
- **`acks=all` is not.** 124 Mbit/s at 256 B and 138 Mbit/s at 1 KB — 13% and
  15% of line rate. It is bounded by the replication round trip, not by bytes on
  the wire.

### Moving replication onto a dedicated 10 GbE fabric (2026-08)

Replication traffic shares the client-facing link by default. Pointing it at a
separate 10 GbE interface isolates the two. Measured at 64 producers on both
fabrics (a lighter load than the tables above — compare the two columns to each
other, not to the headline figures):

| `acks` | replication on 1 GbE | on 10 GbE | change | leader NIC peak |
|---|---:|---:|---:|---|
| `0` | 104,937 msg/s | 106,690 msg/s | +1.7% | 693 → 131 Mbit/s |
| `1` | 21,802 msg/s | **28,587 msg/s** | **+31%** | 690 → 46 Mbit/s |
| `all` | 11,499 msg/s | 11,877 msg/s | +3.3% | 54 → 19 Mbit/s |

`acks=1` gains 31%: it was genuinely competing with client traffic for the same
link. `acks=all` barely moves, consistent with it being bound by the round trip
rather than by bandwidth.

`acks=0` is the instructive one. It sat at 693 Mbit/s — 69% of line rate, which
reads as "nearly saturated" — and yet freeing the link gained 1.7%. High link
utilisation is not by itself evidence that the link is the constraint.

---

## Single-node ceiling (2026-08; current figures in BASELINE_PERFORMANCE.md)

8-core/16-thread single socket, NVMe. 256 B payloads, 3 partitions,
interleaved median of three.

| | msg/s | p50 |
|---|---:|---:|
| `acks=1`, 1024 producers | **228,874** | 3.42 ms |
| `acks=0`, 1024 producers | **513,260** | — |

Throughput scales close to linearly with producer count to roughly 1024.
Measurements taken at low concurrency (64 producers → ~13,500 msg/s) describe the
load generator, not the broker.

Durability at `acks=1` is verified rather than assumed: 200,000 records
acknowledged, `SIGKILL` with no flush, restart on the same data directory —
200,000 unique records recovered, zero lost, zero duplicated, across four runs.

### io_uring is disabled by default (2026-08)

The io_uring WAL path is opt-in via `CHRONIK_WAL_IO_URING=true`. It is off
because it costs throughput on local NVMe:

| | msg/s | p50 |
|---|---:|---:|
| io_uring | 152,851 | 5.30 ms |
| standard tokio file I/O | **228,874** | **3.42 ms** |

io_uring's advantage is amortising I/O syscalls at high IOPS, and after group
commit there are few left to amortise. At 229k msg/s the broker issues 11,618
`fsync` per 10 s — 197 messages per fsync — and I/O syscalls account for **6.3%**
of syscall time, against **92%** for `futex` (thread wake-ups and scheduling).
Perfect batching would save around 0.65 core-seconds per second on a machine
running 16 cores at 14% utilisation: it optimises a resource that is not scarce.

The implementation's obvious inefficiencies were addressed without changing the
result — the command loop no longer blocks inside the async runtime, writes run
concurrently across partitions, and buffers are submitted without a copy. The
remaining gap is architectural: `tokio-uring` submits one operation per
`io_uring_enter`, so it provides no syscall amortisation while still paying a
cross-thread round trip per operation. Its API exposes no linked submissions,
registered buffers, or batched submission, so this cannot be closed within the
library.

A version that could win would use the raw `io-uring` crate with a hand-written
driver: a whole group-commit batch as one linked write→fsync, one ring per core,
registered buffers, no channel on the hot path. That is worthwhile when the
workload is genuinely I/O-bound — cloud block storage at 125–250 MB/s rather
than 1.4 GB/s local NVMe.

---

## Dedicated hardware versus a shared development machine (2026-08)

`BASELINE_PERFORMANCE.md` runs the same benchmark with all three brokers and the
client on one 16-core host. Both columns are at 64 producers.

| | dev host (3 brokers + client) | dedicated (3 nodes, separate client) |
|---|---:|---:|
| `acks=0` | 111,146 msg/s | 110,427 msg/s |
| `acks=1` | 8,029 msg/s | 22,690 msg/s |
| `acks=all` | 6,197 msg/s | 12,475 msg/s |

`acks=0` is identical, and that is the useful signal: it is the one mode that
does no replication and no fsync wait, so it measures how fast a client can push
and a broker can accept. Both setups reach the same ceiling for different
reasons — loopback and contended cores on one, the 1 GbE link on the other. The
modes that wait are **2.8×** and **2.0×** faster on dedicated hardware, which is
the disk and the cores that were being shared four ways.

---

## Reproducing these numbers

### Hardware

Three identical cluster nodes, plus a fourth machine for the load generator.

| Component | Specification |
|-----------|--------------|
| Server | Dell PowerEdge R630 |
| CPU | Intel Xeon E5-2667 v4 (3.20 GHz), 32 threads per node |
| Memory | 251 GB DDR4 ECC |
| Storage | 2× 1.8 TB SATA SSD behind a PERC H730P (non-volatile write cache); 1 TB consumer NVMe SSD |
| Client link | 1 GbE |
| Replication link | 2× 10 GbE (2026-08 only; no link in 2026-11) |
| Pod network (2026-12) | 10 GbE, active-backup bond with 1 GbE |
| Load generator | laptop, Ryzen 9 5900HX (8C/16T), 1 GbE |

The nodes also run the MicroK8s clusters (four live Chronik clusters among
them) during the measurement; the brokers here run as plain processes on ports
Kubernetes does not use.

### Commands

```bash
# Round-trip matrix, broker data on the PERC disk (default: the home directory)
BAREMETAL_REMOTE=/storage/chronik-baremetal ./tests/cluster/baremetal.sh all
# Batched matrix
./tests/cluster/baremetal.sh batched
```

### Method

- **Median of three runs**, each against a freshly started cluster. Individual
  samples are published so the spread is visible.
- **Replication verified before measuring, not assumed**: 100 records produced at
  `acks=all`, then counted on each node's disk — 100, 100, 100.
- **Per-node NIC sampled during each run**, so a transport-bound result is
  distinguishable from a sender-bound one.
- **Load generator on its own machine.** Co-locating it with a broker makes those
  two cases indistinguishable.

### Measurement traps worth knowing

These cost real time to diagnose, and any benchmark of this system will hit them.

**A run shorter than ten seconds measures the client's send buffer draining, not
the broker.** At these rates 200,000 records complete in about half a second,
which yields `acks=1` at 386,100 against `acks=0` at 355,871 — acknowledging
every batch on the leader's disk appearing *free, and faster than not
acknowledging at all*. Over a proper window the same runs give 429,737 and
122,828. The harness defaults to 5,000,000 records and prints run length beside
every row, warning below ten seconds.

**`--linger-ms` cannot batch a synchronous benchmark, and setting it destroys the
result.** `chronik-bench` awaits each message's delivery before sending the next,
so a producer never has more than one message in flight and linger has nothing to
accumulate — it only adds dead time. At 256 B `acks=0`: **5,359 msg/s with
`--linger-ms 10` against 110,427 with 0**, NIC falling from 627 to 18 Mbit/s.
64 producers ÷ 10 ms = 6,400, which is the entire result.

**Throughput alone cannot tell a fast broker from a failing one.** A rejected
produce returns faster than a served one, so msg/s rises when the broker starts
refusing work. Every figure here is accompanied by bytes landed on disk or by a
record count read back.

---

## Known limits of this report

- **Consume throughput is not measured.** These figures are produce-side only.
- **Batched figures are from 2026-08** and were not repeated; batched `acks=1`
  and `acks=all` were not reproducible then, and no figure is claimed for them.
- **`acks=0` may be bound by the single client** (one laptop, one 1 GbE link):
  336,049 msg/s at 665 Mbit/s on the leader. With clients inside the cluster
  on 10 GbE it measured 466,049 round trip and 3.20M pipelined (v2.22.1).
- **Pipelined `acks=1` and `acks=all` are bound by the PERC disks** (10 GbE
  section): 165–200 MB/s, about what a volume sustains; sustained 256 B
  `acks=all` varies ±12% run to run (median 735,615 msg/s over six runs, ~245K
  before v2.22.0, when the broker wrote 3.2× the payload). The NVMe figures
  are bursts.
- **The nodes are shared** with live MicroK8s workloads, which adds noise.

## Withdrawn figures

Earlier revisions of this file reported substantially higher numbers — including
837,284 msg/s at 256 B — along with scaling projections derived from them. Those
measurements were taken on a build where `acks=1` and `acks=all` did not
replicate at all: the cluster held a single copy of the data while reporting a
full in-sync replica set. They are withdrawn in full and share no lineage with
anything above.

They were also batched aggregates rather than round-trip figures, so they were
never comparable to the round-trip tables here in the first place. The batched
section above is the like-for-like comparison, and `acks=0` — the one mode
unaffected by the replication bug — reproduces there.
