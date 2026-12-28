# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Chronik Stream is a high-performance Kafka-compatible streaming platform written in Rust that implements the Kafka wire protocol with comprehensive Write-Ahead Log (WAL) durability and automatic recovery. Current version: v2.23.11.

**Key Differentiators:**
- Full Kafka protocol compatibility tested with real clients (kafka-python, confluent-kafka, KSQL, Apache Flink)
- WAL-based metadata store (ChronikMetaLog) for event-sourced metadata persistence
- Zero message loss guarantee through WAL persistence and automatic recovery
- Single unified binary (`chronik-server`) with multiple operational modes
- **Per-topic columnar storage** (Arrow/Parquet) with SQL queries via DataFusion
- **Per-topic vector search** (HNSW + embeddings) for semantic search
- **Unified API on port 6092** for SQL, vector search, admin, and Elasticsearch-compatible endpoints

## Build & Test Commands

### Building
```bash
# Build all components (default: standalone, ingest, search, all modes)
cargo build --release

# Build specific binary
cargo build --release --bin chronik-server

# Check without building
cargo check --all-features --workspace
```

**IMPORTANT**: The chronik-server binary includes both standalone and multi-node Raft cluster modes. All modes (`standalone`, `ingest`, `search`, `all`, `raft-cluster`) are available in a single binary.

### Testing
```bash
# Run unit tests (lib and bins only - skip integration)
cargo test --workspace --lib --bins

# Run specific test
cargo test --test <test_name>

# Run test with output
cargo test <test_name> -- --nocapture

# Run integration tests (requires Docker for some)
cargo test --test integration

# Run benchmarks
cargo bench
```

### Running the Server (v2.2.0+ CLI)

**IMPORTANT**: CLI redesigned in v2.2.0 for simplicity. Old commands removed.

```bash
# Single-node mode (simplest - just works)
cargo run --bin chronik-server start

# Single-node with custom data directory
cargo run --bin chronik-server start --data-dir ./my-data

# Single-node with advertised address (for Docker/remote clients)
cargo run --bin chronik-server start --advertise my-hostname.com:9092

# Cluster mode (from config file)
cargo run --bin chronik-server start --config examples/cluster-3node.toml

# Cluster mode with node ID override
cargo run --bin chronik-server start --config cluster.toml --node-id 2

# Check version and features
cargo run --bin chronik-server version

# Cluster management (Priorities 2-4: All Complete)

# Add node to running cluster (zero-downtime)
cargo run --bin chronik-server cluster add-node 4 --kafka node4:9092 --wal node4:9291 --raft node4:5001 --config cluster.toml

# Query cluster status
cargo run --bin chronik-server cluster status --config cluster.toml

# Remove node from cluster (zero-downtime) - NEW in Priority 4
cargo run --bin chronik-server cluster remove-node 4 --config cluster.toml

# Force remove (for dead/crashed nodes)
cargo run --bin chronik-server cluster remove-node 4 --force --config cluster.toml
```

**Zero-Downtime Node Addition** (Priority 2 - Complete):
- Nodes can be added to a running cluster without downtime
- Automatic partition rebalancing
- Requires authentication via `CHRONIK_ADMIN_API_KEY`
- See [docs/ADMIN_API_SECURITY.md](docs/ADMIN_API_SECURITY.md) for security setup

**Cluster Status Command** (Priority 3 - Complete):
- Query cluster state: nodes, leader, partitions, ISR
- Pretty-printed output with node roles and partition assignments
- Automatically discovers cluster leader
- Requires authentication via `CHRONIK_ADMIN_API_KEY`

**Zero-Downtime Node Removal** (Priority 4 - Complete):
- Graceful removal: Reassigns partitions away from node before removal
- Force removal: Handles dead/crashed nodes (skips partition reassignment)
- Safety checks: Prevents removing below minimum quorum (3 nodes)
- Automatic re-replication to remaining nodes
- See [docs/TESTING_NODE_REMOVAL.md](docs/TESTING_NODE_REMOVAL.md) for testing guide
- See [docs/PRIORITY4_COMPLETE.md](docs/PRIORITY4_COMPLETE.md) for implementation details

**Auto-detection**: The `start` command automatically detects:
- If `--config` provided or `CHRONIK_CONFIG` set → cluster mode
- If `CHRONIK_CLUSTER_PEERS` env var set → cluster mode
- Otherwise → single-node mode

### Docker

**IMPORTANT: DO NOT use Docker for testing during development on macOS.**
- Docker Desktop on macOS is slow and resource-intensive
- Native binary testing is much faster and more reliable
- Use Docker only for CI/CD or final integration testing, not for iterative development

```bash
# Build Docker image (CI/CD only)
docker build -t chronik-stream .

# Run with Docker (CI/CD only)
docker run -d -p 9092:9092 \
  -e CHRONIK_ADVERTISED_ADDR=localhost \
  chronik-stream

# Using docker-compose (CI/CD only)
docker-compose up -d
```

**For development testing - Local Cluster:**

**DEFINITIVE METHOD** - This is THE ONLY way to run a local test cluster:

```bash
# Start 3-node cluster (ports 9092, 9093, 9094)
./tests/cluster/start.sh

# Test with Python Kafka clients
python3 test_node_ready.py

# Stop cluster
./tests/cluster/stop.sh

# View logs
tail -f tests/cluster/logs/node*.log
```

**Location:** `tests/cluster/` contains:
- `node1.toml`, `node2.toml`, `node3.toml` - Node configurations
- `start.sh` - Start cluster script
- `stop.sh` - Stop cluster script
- `logs/` - Log files
- `data/` - Data directories (cleaned on start)

**DO NOT:**
- ❌ Create cluster configs elsewhere
- ❌ Start nodes manually
- ❌ Use Docker on macOS for testing

See [tests/cluster/README.md](tests/cluster/README.md) for details.

## Layered Storage Architecture

Chronik implements a 3-tier storage system for infinite retention:

**Tier 1 (Hot - WAL)**: `<1ms` latency, local disk, GroupCommitWal with bincode
**Tier 2 (Warm - Segments)**: `1-10ms` latency, S3/GCS/Azure/local, raw message data (the WAL batches in zstd chunks of ~1 MB behind an index, so a fetch reads only its chunk; a batch is stored once, as the v2 wire batch the producer sent, and decoded from it on read: `stored`/`whole` in `chronik-storage/src/archive.rs`, #269; test `tests/cluster/e2e/raw_segment_one_copy.sh`)
**Tier 3 (Cold - Tantivy)**: `100-500ms` latency, S3/GCS/Azure/local, searchable indexes

### Object Store Configuration

| Backend | Key Environment Variables |
|---------|---------------------------|
| **S3** (default) | `S3_BUCKET`, `S3_REGION`, `S3_ENDPOINT` (for MinIO), `S3_ACCESS_KEY`, `S3_SECRET_KEY` |
| **GCS** | `GCS_BUCKET`, `GCS_PROJECT_ID`, `GCS_PREFIX` |
| **Azure** | `AZURE_ACCOUNT_NAME`, `AZURE_CONTAINER`, `AZURE_USE_EMULATOR` |
| **Local** | `LOCAL_STORAGE_PATH=/data/segments` (default if no backend set) |

### Data Flow

**Write**: Producer → WAL (fsync) → Segments (background) → Tantivy (indexer, every 30s)
**Read**: Try WAL → Try Segments (cached) → Try Tantivy (S3 download) → Metadata fallback
**Shared bucket in a cluster**: each node keeps its data under `<prefix>/node-<id>/` (raw segments, search archives, Parquet), written and deleted only by that node; disaster-recovery images stay at the shared prefix. Every replica archives what it holds, and with shared keys the replicas would write the same objects and one node's trims delete others' data. Single-node and local stores are unchanged (`object_store_layout.rs`, test `tests/cluster/e2e/cluster_shared_bucket.sh`).
**Local window** (#261): with a remote store, archived files (raw segments, search archives, Parquet) of a topic with `local.retention.ms` / `local.retention.bytes` (or the node's `CHRONIK_LOCAL_RETENTION_MS` / `_BYTES`) are kept in `{data_dir}/local-window` as well, written after the bucket took them, and read from there; a pass every `CHRONIK_LOCAL_WINDOW_INTERVAL_SECS` (60) removes copies outside the window, newest kept first; the bucket copy stays. `-1`/`-2` keep all, `0` none (`object_store/local_window.rs`, a store in front of the remote one; test `tests/cluster/e2e/local_window.sh`).

**Metadata DR**: each node uploads its catalog image (`dr/catalog/node-<id>.img`) and node-local metadata image (`dr/local/node-<id>.img`) when they change (`CHRONIK_DR_UPLOAD_INTERVAL_SECS`, default 60); remote object stores only

**Offsets across a lost disk** (single node): with a remote store the node assigns offsets only below a reserve it stored in the bucket first (`dr/offsets/node-<id>.img`, `offset_reserve.rs`; raised in the background, at least 100,000 offsets a step; lowered to the log end of a partition idle for `CHRONIK_OFFSET_RESERVE_SETTLE_SECS`, 60, whose next write then waits for one PUT). A restore continues each partition at its reserve, so records lost with the disk leave a gap in the offsets, never a second record at one (#263); the first boot names the lost range per partition. If the store cannot be written for `CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS` (10000) produce goes on unprotected (`chronik_offset_reserve_unprotected` 1). Test: `tests/cluster/e2e/dr_offsets_not_reused.sh`.

**Disaster Recovery**: a blank single node restores from the bucket automatically; a whole lost cluster restores with `CHRONIK_DR_RESTORE=true` on every node (one lost cluster node rejoins via remove-node/add-node/`CHRONIK_CLUSTER_JOIN` instead). The first boot after a restore rebuilds the search archives' catalogue from the bucket (`catalogue_rebuild.rs`), and a graceful stop uploads the images once more after archiving the last records. Tests: `tests/cluster/e2e/dr_restore.sh`, `dr_cluster_restore.sh`, `dr_restore_queryable.sh`. See [docs/DISASTER_RECOVERY.md](docs/DISASTER_RECOVERY.md).

**vs. Kafka Tiered Storage**: Chronik Tier 3 provides full-text search on archived data (Tantivy indexes), not just offset-based retrieval. Query old messages by content without scanning.

**Monitoring**: Key metrics: `fetch_*_hit_rate`, `wal_indexer_lag_seconds`. Logs: `RUST_LOG=chronik_server::fetch_handler=debug`

## Architecture Overview

### Core Components

**1. Kafka Protocol Layer** (`chronik-protocol`)
- Implements Kafka wire protocol (19 APIs fully supported)
- Frame-based codec with length-prefixed messages
- Request/response handling for Produce (v0-v9), Fetch (v0-v12), Metadata, Consumer Groups, etc.
- Protocol version negotiation and compatibility
- Location: `crates/chronik-protocol/src/`

**2. Write-Ahead Log (WAL)** (`chronik-wal`)
- **Mandatory for all deployments** - provides zero message loss guarantee
- Segments with rotation and checkpointing
- Automatic recovery on startup from WAL records
- Truncation of old segments after persistence
- Location: `crates/chronik-wal/src/`
- Key modules:
  - `manager.rs` - WalManager for lifecycle
  - `segment.rs` - Segment handling
  - `checkpoint.rs` - CheckpointManager

**3. Metadata Store** (`chronik-common/metadata`)
- Trait-based abstraction (`MetadataStore`)
- **ChronikMetaLog (WAL-based)** - Event-sourced metadata persistence
- Stores topics, partitions, consumer groups, offsets
- Location: `crates/chronik-common/src/metadata/`

**4. Storage Layer** (`chronik-storage`)
- Segment-based storage with writers and readers
- Object store abstraction (local, S3, GCS, Azure)
- `SegmentWriter` - Buffered writes with batching
- `SegmentReader` - Efficient fetch with caching
- Optional indexing for search (Tantivy integration)
- Location: `crates/chronik-storage/src/`

**5. Server** (`chronik-server`)
- Unified binary supporting multiple modes
- Integrated Kafka server with request routing
- Handlers for Produce, Fetch, Consumer Groups
- Main entry: `crates/chronik-server/src/main.rs`
- Protocol handler: `crates/chronik-server/src/kafka_handler.rs`

### Data Flow

1. **Write Path (Produce)**:
   - Kafka client → Protocol handler → WalProduceHandler (WAL write) → ProduceHandler → SegmentWriter → Object Store
   - WAL record written FIRST for durability, then in-memory + disk

2. **Read Path (Fetch)**:
   - Kafka client → Protocol handler → FetchHandler → SegmentReader → Object Store
   - Metadata consulted for partition offsets and segment locations

3. **Recovery Path**:
   - Server startup → WalManager.recover() → Replay WAL records → Restore in-memory state
   - Automatic and transparent to clients

### Key Architecture Patterns

**Request Routing** (`crates/chronik-server/src/kafka_handler.rs`):
```rust
// Parse API key from request header
let header = parse_request_header(&mut buf)?;
match ApiKey::try_from(header.api_key)? {
    ApiKey::Produce => self.wal_handler.handle_produce(...),
    ApiKey::Fetch => self.fetch_handler.handle_fetch(...),
    ApiKey::Metadata => self.protocol_handler.handle_metadata(...),
    // ... consumer group APIs, etc.
}
```

**WAL Integration** (MANDATORY):
- `WalProduceHandler` wraps `ProduceHandler`
- All produce requests write to WAL before in-memory state
- `IntegratedKafkaServerBuilder` orchestrates WAL component initialization
- Config flag `use_wal_metadata` controls metadata store type (default: true)

**Builder Pattern for Server Initialization** (v2.2.8+):
The `IntegratedKafkaServer` is assembled in stages by `IntegratedKafkaServerBuilder`:

```rust
// Single-node mode (starts a one-voter catalog, no network)
let server = IntegratedKafkaServerBuilder::new(config)
    .build()
    .await?;

// Cluster mode (main starts the ClusterCatalog and its gRPC endpoint)
let server = IntegratedKafkaServerBuilder::new(config)
    .with_cluster_catalog(catalog)
    .build()
    .await?;
```

**Builder Stages**:
1. **Directories** - Data directory structure creation
2. **Cluster Catalog** - The Raft-replicated catalog (adopted in cluster mode, one-voter in single-node)
3. **Metadata WAL** - Local event-sourced persistence for node-local metadata
4. **Event Bus** - Local metadata change notifications
5. **Metadata Store** - `CatalogMetadataStore`: catalog state via Raft, local state via `WalMetadataStore`
6. **Catalog Bridge** - Applied catalog changes → local purge, security reload, event bus (fetcher re-plan)
7. **Storage Layer** - ObjectStore, StorageService, SegmentReader
8. **WAL Manager** - Message WAL with group commit
9. **ProduceHandler** - Message production with ISR tracking
10. **WAL Recovery** - Watermark restoration from WAL
11. **FetchHandler** - Message consumption
12. **KafkaProtocolHandler** - Request routing
13. **WalIndexer** - Background Tantivy indexing
14. **MetadataUploader** - Disaster recovery (S3/GCS/Azure only)
16–19. **ReplicaFetcher, PartitionFailover, IsrPublisher, AssignmentRepair** (cluster mode)

See [crates/chronik-server/src/integrated_server/builder.rs](crates/chronik-server/src/integrated_server/builder.rs) for implementation.

**Metadata Store Abstraction**:
```rust
#[async_trait]
pub trait MetadataStore: Send + Sync {
    async fn create_topic(&self, topic: &str, config: TopicConfig) -> Result<TopicMetadata>;
    async fn get_topic(&self, topic: &str) -> Result<Option<TopicMetadata>>;
    async fn list_topics(&self) -> Result<Vec<TopicMetadata>>;
    async fn get_partition_count(&self, topic: &str) -> Result<i32>;
    async fn get_high_watermark(&self, topic: &str, partition: i32) -> Result<i64>;
    async fn set_high_watermark(&self, topic: &str, partition: i32, offset: i64) -> Result<()>;
    // ... consumer group methods
}
```

## Testing Strategy

### Integration Tests
Location: `tests/integration/`

**Key Test Files:**
- `kafka_compatibility_test.rs` - Real Kafka client testing
- `wal_recovery_test.rs` - Crash recovery scenarios
- `consumer_groups.rs` - Consumer group functionality
- `kafka_protocol_test.rs` - Protocol conformance

**Running Integration Tests:**
```bash
# WAL recovery tests
cargo test --test wal_recovery_test

# Kafka compatibility (may need Docker)
cargo test --test kafka_compatibility_test

# Specific test
cargo test test_basic_produce_fetch -- --nocapture
```

### Protocol Conformance Tests
Location: `crates/chronik-protocol/tests/`

Tests wire format compliance, version negotiation, error handling

### Testing with Real Clients

**Python (kafka-python):**
```python
from kafka import KafkaProducer, KafkaConsumer

producer = KafkaProducer(
    bootstrap_servers='localhost:9092',
    api_version=(0, 10, 0)  # Specify version
)
producer.send('test-topic', b'Hello Chronik!')
```

**KSQL Integration:**
Full KSQL compatibility - see `docs/KSQL_INTEGRATION_GUIDE.md`

## Critical Implementation Details

### Advertised Address Configuration
**CRITICAL**: When binding to `0.0.0.0` or running in Docker, `CHRONIK_ADVERTISED_ADDR` MUST be set, or clients will receive `0.0.0.0:9092` and fail to connect.

```bash
# Correct
CHRONIK_ADVERTISED_ADDR=localhost cargo run --bin chronik-server

# Docker
docker run -e CHRONIK_ADVERTISED_ADDR=chronik-stream chronik-stream
```

### WAL Recovery Flow
1. Server starts → `WalManager::recover(config)`
2. Scans WAL directory for segments
3. Replays records in order to restore state
4. Sets high watermarks for partitions
5. Server ready to accept requests

After successful persistence, old WAL segments are truncated.

**A failed WAL write or fsync stops the broker (exit code 74).** The partition is fenced first (every waiting write gets the error, nothing more is written behind the failure), then `halt_on_wal_failure` (`wal_integration.rs`) exits, for the message and metadata WALs alike. Restart once the disk is fixed: each partition writes a new segment, and reading an old one stops at a partial record. `WalWriter::write_all` flushes because tokio's `File::sync_all` swallows the previous write's error. Test: `tests/cluster/e2e/wal_write_failure.sh`.

### Protocol Version Handling
- `ApiVersions` (v0-v3) - Negotiate supported versions
- Version-specific encoding/decoding in `chronik-protocol`
- Flexible tag field support for newer protocol versions
- Must handle kafka-python's v0 compatibility requirements
- Topic config names are checked (`check_topic_config_name`, `chronik-common/src/metadata/traits.rs`; #262): Kafka's own topic configs are accepted (most change nothing here), this broker's (`searchable*`, `columnar.*`, `vector.*`, and `local.retention.ms`/`.bytes` for the local window) too, Kafka's other tiered-storage ones and any other name are refused with `INVALID_CONFIG` by CreateTopics, AlterConfigs and IncrementalAlterConfigs. A new per-topic config must be added to that list. Test: `tests/cluster/e2e/unknown_topic_configs.sh`.

### Consumer Group Coordination
- `GroupManager` tracks groups and members
- In a cluster the catalog Raft leader coordinates every group: `FindCoordinator` names it, other brokers answer group/offset/transactional-coordinator requests with `NOT_COORDINATOR` (16), and group state moves with catalog leadership (`CatalogCoordination` in `catalog_metadata_store.rs`). Single node: itself.
- Committed offsets are catalog state (`CatalogCommand::CommitOffsets`), read the same through every node. Test: `tests/cluster/e2e/group_coordination.sh`.
- Transactions (exactly-once) are catalog state too (`CatalogCommand::Txn`, `catalog_txn.rs`): producer ids and epochs, the open transaction's partitions, and its offsets, which reach the group only when it commits. The catalog leader coordinates (`txn_coordinator.rs`): it writes the COMMIT/ABORT markers, finishes decided transactions after a failover, and aborts and fences one left open past its timeout. `read_committed` ListOffsets and Fetch stop at the last stable offset; OffsetFetch with `require_stable` answers `UNSTABLE_OFFSET_COMMIT` while a transaction holds offsets for the partition. Which transactions of a partition were aborted or are still open is derived from its log: from each batch as it lands, and at boot from what the archived segments said (`txn-index/<topic>/<partition>.json`, written by the indexer before a segment's WAL is deleted; `chronik-storage/src/txn_state.rs`) plus the WAL that is left. Tests: `tests/cluster/e2e/txn_eos.sh`, `txn_eos_cluster.sh` (catalog leader killed twice mid-copy), `txn_aborted_after_archive.sh`.
- `/_sql`, `/_search` and `/_vector` show what a `read_committed` consumer reads: every store derived from the log is written that way (`CommittedView` in `chronik-storage/src/txn_state.rs`, `committed_gate.rs` for the hot indexes, the WalIndexer for archives, Parquet and vectors). Markers and aborted records never go in; on a topic with one of those stores, records above the last stable offset wait for their transaction to end, and so does a sealed WAL segment holding them. A segment with only markers and aborted records is archived with the next one; its batches go to the raw tier and the transaction state at once. A new derived store must read through the same view. Tests: `tests/cluster/e2e/txn_derived_stores.sh`, `txn_derived_stores_cluster.sh`.
- Idempotent producers: each partition's last sequence per producer comes from the log, not the accepting leader's memory: the leader records it on produce, followers as they replicate (`observe_producer_batch`), the indexer stores it with the transaction state before a WAL file goes (`TxnState::producers`, #289), a boot loads that and replays the WAL tail, a truncation rebuilds it (`rebuild_producer_state`). So a new leader or a restarted broker answers a resend `DUPLICATE_SEQUENCE_NUMBER` instead of writing it twice. Test: `tests/cluster/e2e/idem_producer_failover.sh`.
- `JoinGroup` / `SyncGroup` / `Heartbeat` / `LeaveGroup` fully implemented

## Common Development Tasks

### Adding a New Kafka API
1. Define request/response types in `chronik-protocol/src/` (follow existing patterns like `create_topics_types.rs`)
2. Add ApiKey enum variant
3. Implement handler in `chronik-server/src/` or `chronik-protocol/src/handler.rs`
4. Add routing in `kafka_handler.rs`
5. Write protocol conformance test in `chronik-protocol/tests/`
6. Test with real Kafka client

### Modifying WAL Behavior
1. Update `WalConfig` in `chronik-wal/src/config.rs`
2. Modify `WalManager` or `WalSegment` logic
3. **CRITICAL**: Ensure recovery logic (`WalManager::recover()`) handles changes
4. Add integration test in `tests/integration/wal_recovery_test.rs`
5. Test crash scenarios

### Storage Backend Changes
1. Implement `ObjectStoreTrait` for new backend
2. Add to `ObjectStoreFactory` in `chronik-storage/src/object_store.rs`
3. Update `ObjectStoreConfig` enum
4. Test with `storage_test.rs`

## Operational Modes (v2.2.0+)

**IMPORTANT**: CLI redesigned in v2.2.0. Old subcommands removed.

The `chronik-server` binary now has a single `start` command that auto-detects mode:
- **Single-Node** (default) - Standalone Kafka server with WAL durability
- **Cluster** (from config) - Multi-node cluster: Raft for consensus, follower-pull for partition data (requires config file)

**Removed in v2.2.0**: `standalone`, `raft-cluster`, `ingest`, `search`, `all` subcommands

### Raft Clustering (Multi-Node Replication)

**CRITICAL**: Raft is ONLY for multi-node clusters (3+ nodes for quorum). Single-node deployments should use standalone mode.

#### Single-Node Mode

Single-node mode has no cluster config and no network Raft. Its catalog is a
one-voter Raft group that commits locally (an fsync, no round trips); data
durability comes from the WAL as before. Clustering needs 3+ nodes for quorum.

**Use single-node mode** (v2.2.0+):
```bash
# Correct: Single-node with WAL durability
cargo run --bin chronik-server start
```

#### Multi-Node Cluster Setup (v2.2.0+)

**NEW in v2.2.0**: Cluster configuration via TOML file for clarity and validation.

**Example config files provided**:
- `examples/cluster-3node.toml` - Production template
- `examples/cluster-local-3node.toml` - Local testing template

**Quick Start - 3-Node Local Cluster:**

1. **Create config files** (copy and customize `examples/cluster-local-3node.toml`):
```bash
# Node 1: cluster-node1.toml (set node_id=1, ports: 9092, 9291, 5001)
# Node 2: cluster-node2.toml (set node_id=2, ports: 9093, 9292, 5002)
# Node 3: cluster-node3.toml (set node_id=3, ports: 9094, 9293, 5003)
```

2. **Start nodes**:
```bash
# Build server binary
cargo build --release --bin chronik-server

# Terminal 1 - Node 1
./target/release/chronik-server start --config cluster-node1.toml

# Terminal 2 - Node 2
./target/release/chronik-server start --config cluster-node2.toml

# Terminal 3 - Node 3
./target/release/chronik-server start --config cluster-node3.toml
```

**Config File Format** (see examples/cluster-3node.toml):
```toml
node_id = 1  # CHANGE THIS on each node (1, 2, 3)

replication_factor = 3
min_insync_replicas = 2

[node.addresses]
kafka = "0.0.0.0:9092"    # Where to bind
wal = "0.0.0.0:9291"      # Unused since the catalog moved to Raft (kept for config compatibility)
raft = "0.0.0.0:5001"     # Raft consensus

[node.advertise]
kafka = "localhost:9092"   # What clients connect to
wal = "localhost:9291"     # Unused (see above)
raft = "localhost:5001"    # What peers connect to

[[peers]]
id = 1
kafka = "localhost:9092"
wal = "localhost:9291"
raft = "localhost:5001"

[[peers]]
id = 2
kafka = "localhost:9093"
wal = "localhost:9292"
raft = "localhost:5002"

[[peers]]
id = 3
kafka = "localhost:9094"
wal = "localhost:9293"
raft = "localhost:5003"
```

**Benefits**:
- ✅ All configuration in one file (reviewable, versionable)
- ✅ Clear separation: bind (where to listen) vs advertise (what clients see)
- ✅ WAL address is explicit (enables automatic replication discovery)
- ✅ No magic port offsets or confusing flags

**Benefits of Raft Cluster:**
- ✅ Quorum-based replication (survives minority failures)
- ✅ Automatic leader election
- ✅ Strong consistency (linearizable reads/writes)
- ✅ Fault tolerance (can lose minority of nodes)
- ✅ Automatic log compaction via snapshots (prevents unbounded log growth)
- ✅ Zero-downtime node addition and removal (v2.2.0+)

### Cluster Management (v2.2.0 - Priorities 2-4 Complete)

**NEW in v2.2.0**: Complete zero-downtime cluster management via CLI and HTTP API.

#### Node Addition (Priority 2)

Add a new node to a running cluster without downtime:

```bash
# Step 1: Add node to cluster membership (run on any existing node)
./target/release/chronik-server cluster add-node 4 \
  --kafka localhost:9095 \
  --wal localhost:9294 \
  --raft localhost:5004 \
  --config cluster.toml

# Step 2: Start the new node, joining (not founding) the cluster
CHRONIK_CLUSTER_JOIN=true ./target/release/chronik-server start --config cluster-node4.toml

# Step 3: Verify (partitions automatically rebalance)
./target/release/chronik-server cluster status --config cluster.toml
```

**What happens automatically:**
- Node 4 joins Raft cluster
- Partition rebalancer detects new capacity
- Partitions redistribute across all 4 nodes
- The new node begins fetching from its partition leaders
- Zero client interruptions

#### Node Removal (Priority 4 - NEW!)

Remove a node from a running cluster gracefully:

```bash
# Graceful removal (reassigns partitions first)
./target/release/chronik-server cluster remove-node 4 --config cluster.toml

# What happens automatically:
# 1. Finds all partitions where node 4 is a replica
# 2. Reassigns partitions to other nodes (excluding node 4)
# 3. Waits for new replicas to catch up
# 4. Removes node 4 from Raft cluster
# 5. Node 4 can be safely shut down
```

**Force removal** (for dead/crashed nodes):

```bash
# Skip partition reassignment - use when node is already dead
./target/release/chronik-server cluster remove-node 4 --force --config cluster.toml

# WARNING: Partitions on dead node become under-replicated
# Automatic re-replication will begin to restore replication factor
```

**Safety checks** (prevent invalid operations):
- ✅ Can't remove below minimum 3 nodes (prevents split-brain)
- ✅ Can't remove non-existent node
- ✅ Can't remove self without `--force` (prevents accidental leader removal)
- ✅ Validates quorum will be maintained after removal

#### Cluster Status (Priority 3)

Query cluster state at any time:

```bash
./target/release/chronik-server cluster status --config cluster.toml
```

**Example output:**
```
Chronik Cluster Status
======================

Nodes: 3
Leader: Node 1 (elected by Raft)

Node Details:
  Node 1: kafka=localhost:9092, wal=localhost:9291, raft=localhost:5001
  Node 2: kafka=localhost:9093, wal=localhost:9292, raft=localhost:5002
  Node 3: kafka=localhost:9094, wal=localhost:9293, raft=localhost:5003

Partition Assignments:
  topic1-0: leader=1, replicas=[1, 2, 3], ISR=[1, 2, 3]
  topic1-1: leader=2, replicas=[2, 3, 1], ISR=[2, 3, 1]
  topic2-0: leader=3, replicas=[3, 1, 2], ISR=[3, 1, 2]
```

#### Complete Workflow Example

End-to-end cluster lifecycle:

```bash
# 1. Start 3-node cluster
./target/release/chronik-server start --config cluster-node{1,2,3}.toml

# 2. Check initial status
./target/release/chronik-server cluster status --config cluster-node1.toml
# Shows: 3 nodes

# 3. Add node 4 (zero downtime)
./target/release/chronik-server cluster add-node 4 \
  --kafka localhost:9095 --wal localhost:9294 --raft localhost:5004 \
  --config cluster-node1.toml

# 4. Start node 4
./target/release/chronik-server start --config cluster-node4.toml

# 5. Verify 4 nodes with rebalanced partitions
./target/release/chronik-server cluster status --config cluster-node1.toml
# Shows: 4 nodes, partitions redistributed

# 6. Remove node 4 (zero downtime)
./target/release/chronik-server cluster remove-node 4 --config cluster-node1.toml

# 7. Verify back to 3 nodes
./target/release/chronik-server cluster status --config cluster-node1.toml
# Shows: 3 nodes, partitions rebalanced again

# 8. Stop node 4 (safe - no longer owns partitions)
kill <node4-pid>
```

**Zero downtime achieved:** Clients never interrupted, partitions always available.

#### HTTP Admin API (Alternative Interface)

All cluster commands also available via HTTP API:

```bash
# Get API key from server logs
grep "Admin API key" ./data/node1/chronik.log

# Query status
curl http://localhost:6092/admin/status \
  -H "X-API-Key: <api-key>"

# Add node
curl -X POST http://localhost:6092/admin/add-node \
  -H "X-API-Key: <api-key>" \
  -H "Content-Type: application/json" \
  -d '{"node_id": 4, "kafka_addr": "localhost:9095", "wal_addr": "localhost:9294", "raft_addr": "localhost:5004"}'

# Remove node
curl -X POST http://localhost:6092/admin/remove-node \
  -H "X-API-Key: <api-key>" \
  -H "Content-Type: application/json" \
  -d '{"node_id": 4, "force": false}'
```

**Admin API lives on the Unified API (port 6092)** under `/admin/*`. Available in both single-node and cluster modes (single-node mutation routes return a JSON "not supported" body). Legacy separate port `10000 + node_id` exists for cluster backward compatibility only and is deprecated.

**Security:** All endpoints except `/admin/health` require `X-API-Key` (value of `CHRONIK_ADMIN_API_KEY`). Auth failures return a JSON body (v2.5.2+), not empty.

See [docs/ADMIN_API_SECURITY.md](docs/ADMIN_API_SECURITY.md) for details.

### Schema Registry (v2.2.20+)

Chronik includes a Confluent-compatible Schema Registry for managing Avro, JSON Schema, and Protobuf schemas.

**Key Features:**
- Full Confluent Schema Registry REST API compatibility
- Avro, JSON Schema, and Protobuf support
- Schema compatibility checking (BACKWARD, FORWARD, FULL, NONE)
- Optional HTTP Basic Auth (Confluent-compatible)
- Runs on the Unified API (port 6092) under `/subjects/*`, `/schemas/*`, `/config/*`

#### Quick Start

```bash
# Register a schema
curl -X POST http://localhost:6092/subjects/user-value/versions \
  -H "Content-Type: application/json" \
  -d '{"schema": "{\"type\": \"record\", \"name\": \"User\", \"fields\": [{\"name\": \"id\", \"type\": \"long\"}]}"}'

# List subjects
curl http://localhost:6092/subjects

# Get schema by ID
curl http://localhost:6092/schemas/ids/1
```

#### Authentication

Schema Registry supports optional HTTP Basic Auth:

```bash
# Enable with environment variables
export CHRONIK_SCHEMA_REGISTRY_AUTH_ENABLED=true
export CHRONIK_SCHEMA_REGISTRY_USERS="admin:secret123,readonly:viewonly"

# Usage with curl
curl -u admin:secret123 http://localhost:6092/subjects
```

**See [docs/SCHEMA_REGISTRY.md](docs/SCHEMA_REGISTRY.md) for full documentation.**

#### Testing

Comprehensive test suite for node management:

```bash
# Automated check (also part of tests/cluster/e2e/run_all.sh)
KAFKA_HOME=/path/to/kafka tests/cluster/e2e/node_removal.sh target/release/chronik-server local

# Manual testing guide
# See docs/TESTING_NODE_REMOVAL.md for step-by-step instructions
```

**Implementation details:**
- [docs/PRIORITY4_COMPLETE.md](docs/PRIORITY4_COMPLETE.md) - Node removal design
- [docs/CLUSTER_PLAN_STATUS_UPDATE.md](docs/CLUSTER_PLAN_STATUS_UPDATE.md) - Complete status

### Cluster Catalog on Raft (v2.17.0+)

Topics, partition assignments (replicas, leader, leader epoch, ISR), brokers, ACLs, SCRAM credentials and node addresses form the **cluster catalog**. It is a deterministic state machine (`chronik-common/src/metadata/catalog.rs`) replicated by one Raft group on every node, single-node included.

- **One writer, one order.** Every change is a `CatalogCommand`. Any node accepts a write and forwards it to the catalog leader; the caller is answered once the command is applied **on the node it asked** (read-your-writes). Validation happens at apply time, so two concurrent creates of a name both commit and exactly one succeeds (`TOPIC_ALREADY_EXISTS` for the other). Auto-create and explicit create go through the same path.
- **Placement** is decided by the catalog: round-robin over registered brokers, replication factor honoured, a cursor rotates first replicas across topics. Explicit client replica assignments pass through.
- **Fencing.** Leader epochs move only when the leader changes, inside the state machine. ISR reports (`UpdateIsr`) are accepted only from the current leader at the current epoch; failover/preferred-leader moves carry the epoch they were planned at and are refused if it moved on.
- **Convergence by replay.** A node that was down reads the log (or installs a snapshot) when it returns. There is no anti-entropy, pruning or push replication; port 9291 (`wal` address) is no longer used.
- **Caught-up gate.** A node that has not heard from a leader within an election timeout, or has not applied what the leader had committed since boot, does not auto-create topics.

**Code:**
- `crates/chronik-raft/src/log_store.rs` - durable Raft log (segments, no gap filling, torn-tail cut)
- `crates/chronik-raft/src/driver.rs` - event-driven driver on its own thread; proposals resolve with the applied result
- `crates/chronik-raft/src/net.rs` - `CatalogRaft` gRPC service (message batches, forwarded proposals)
- `crates/chronik-server/src/cluster_catalog.rs` - `ClusterCatalog` (execute, membership, caught-up gate)
- `crates/chronik-server/src/catalog_metadata_store.rs` - `MetadataStore` over the catalog

**Storage:** `<data_dir>/catalog-raft/` (`state`, `snapshot`, `log/*.seg`). A snapshot is taken every `CHRONIK_CATALOG_SNAPSHOT_EVERY` applied entries (default 10,000); a follower too far behind receives it.

**Membership:** `cluster add-node` records the node's raft address and broker in the catalog and makes it a voter. Start the new node with `CHRONIK_CLUSTER_JOIN=true` so it starts blank instead of founding its own cluster. `cluster remove-node` moves the node's replicas away (epoch-fenced) before the membership change.

**Reassignment (#221):** `kafka-reassign-partitions.sh` / AdminClient `alterPartitionReassignments` change a partition's replicas in place (raise or lower RF, move it). The move is catalog state (`CatalogCommand::Reassign`, `Reassignment` in `catalog.rs`): target and leaving replicas replicate until every target replica is in the ISR, then the state machine drops those leaving (applied with the ISR report, no background task) and hands leadership to a target replica if needed. Cancel returns to the original replicas; an explicit placement (remove-node) replaces a move. Handlers in `kafka_handler.rs`. Test: `tests/cluster/e2e/partition_reassignment.sh`.

**Acceptance suite:** `tests/cluster/catalog/t*.sh` (needs `KAFKA_HOME` and JDK 17). `CHRONIK_FAULT_FILE=<path with %n>` enables test-only fault injection on catalog traffic (`drop <peer>`, `delay <ms>`).

## Performance Tuning

### ProduceHandler Flush Profiles (v1.3.56+)

The ProduceHandler has configurable flush profiles that control when buffered messages become visible to consumers. Choose the profile that matches your workload:

#### Available Profiles

**1. Low-Latency** (`CHRONIK_PRODUCE_PROFILE=low-latency`)
- **Use case**: Real-time analytics, instant messaging, live dashboards
- **Settings**: 1 batch / 10ms flush
- **Expected latency**: < 20ms p99
- **Buffer memory**: 16MB
- **Trade-off**: More CPU usage for minimal latency

**2. Balanced** (default)
- **Use case**: General-purpose streaming, typical microservices
- **Settings**: 10 batches / 100ms flush
- **Expected latency**: 100-150ms p99
- **Buffer memory**: 32MB
- **Trade-off**: Good balance of throughput and latency

**3. High-Throughput** (`CHRONIK_PRODUCE_PROFILE=high-throughput`)
- **Use case**: Log aggregation, data pipelines, ETL, batch processing
- **Settings**: 100 batches / 500ms flush
- **Expected latency**: < 500ms p99
- **Buffer memory**: 128MB
- **Trade-off**: Maximum throughput at cost of higher latency

#### Usage Examples

```bash
# Low-latency for real-time applications
CHRONIK_PRODUCE_PROFILE=low-latency ./target/release/chronik-server --advertised-addr localhost standalone

# High-throughput for bulk ingestion
CHRONIK_PRODUCE_PROFILE=high-throughput ./target/release/chronik-server --advertised-addr localhost standalone

# Balanced (default, no env var needed)
./target/release/chronik-server --advertised-addr localhost standalone
```

#### Benchmarking Profiles

Measure a profile with the throughput harness (single node and 3-node cluster, acks 0/1/all, median of three):
```bash
cargo build --release --bin chronik-server --bin chronik-bench
PERF_SERVER_ENV=CHRONIK_PRODUCE_PROFILE=low-latency tests/cluster/perf_matrix.sh
```

The latency figures in the profile list above are targets, not measurements.

### WAL Performance Profiles

See GroupCommitWal configuration in `chronik-wal/src/group_commit.rs` for WAL-level tuning via `CHRONIK_WAL_PROFILE`.

## Columnar Storage & SQL Queries (v2.2.22+)

Chronik supports optional per-topic columnar storage using Apache Arrow and Parquet, enabling SQL queries via DataFusion.

### Enabling Columnar Storage

```bash
# Create the topic, then set its columnar configs. Stock kafka-topics.sh
# refuses config names Kafka itself does not define ("Unknown topic config
# name: columnar.enabled") before the request reaches Chronik; kafka-configs.sh
# --alter, or any AdminClient createTopics with configs, passes them through.
kafka-topics.sh --create --topic orders --bootstrap-server localhost:9092
kafka-configs.sh --bootstrap-server localhost:9092 --alter --entity-type topics --entity-name orders \
  --add-config 'columnar.enabled=true,columnar.format=parquet,columnar.compression=zstd'
```

### SQL Query API (Port 6092)

```bash
# Execute SQL query
curl -X POST http://localhost:6092/_sql \
  -H "Content-Type: application/json" \
  -d '{"query": "SELECT * FROM orders WHERE amount > 50 LIMIT 10"}'

# Explain query plan
curl -X POST http://localhost:6092/_sql/explain \
  -H "Content-Type: application/json" \
  -d '{"query": "SELECT COUNT(*) FROM orders"}'

# List tables
curl http://localhost:6092/_sql/tables

# Describe schema
curl http://localhost:6092/_sql/describe/orders
```

**Rows returned:** the request's `limit`, else the query's own top-level `LIMIT`, else 1,000; never more than 100,000. `truncated: true` means more rows matched than were returned (any of those caps cut it; up to v2.23.6 a cut at 100,000 said `false`, #225); page with `LIMIT`/`OFFSET` or narrow with `WHERE`. Aggregate in SQL rather than over returned rows.

**On a cluster** each node runs a query over the partitions it leads and the coordinator merges (`query_router.rs`, `sql_merge_strategy`): rows, `COUNT`/`SUM`/`MIN`/`MAX`/`AVG`/variances, expressions over them, `COUNT(DISTINCT)` and exact quantiles; `approx_distinct`, `approx_median`, `approx_percentile_cont`, `first_value`, `last_value` by merging each node's accumulator state (`__chronik_partial_<f>`, `chronik-columnar/src/partial_agg.rs`; #213). A shape needing rows of several nodes at once (joins, window functions, subqueries used as values, aggregates or LIMIT inside a subquery, several topics) runs whole on a node holding an in-sync copy of every partition it reads (`holders_of_all`; forwarded with `X-Chronik-Scope: replicas`; it reads followed copies too, which can trail by the replication delay), and is refused with `DistributedQueryUnsupported` when none does. Test: `tests/cluster/e2e/sql_distributed_shapes.sh`.

### Configuration Options

| Config Key | Values | Default | Description |
|------------|--------|---------|-------------|
| `columnar.enabled` | `true`, `false` | `false` | Enable columnar storage |
| `columnar.format` | `parquet` | `parquet` | Storage format (the only one written) |
| `columnar.compression` | `zstd`, `snappy`, `lz4`, `gzip`, `none` | `zstd` | Compression codec |
| `columnar.compression.level` | `1`–`22` | `3` | zstd level (9–19: files 10–20% smaller, slower to write) |
| `columnar.partitioning` | `none`, `hourly`, `daily` | `hourly` | Time partitioning |
| `columnar.bloom_filter.columns` | `name;name` | none | Columns written with a bloom filter (ID lookups) |
| `columnar.projection` | `auto`, `otlp-logs`, `none` | `auto` | Typed columns projected out of JSON values (#73) |
| `columnar.columns` | `name:type:/json/pointer;...` | none | Declared projected columns (string, int64, float64, boolean, timestamp, json) |
| `columnar.projection.attributes` | `key;key` | none | `otlp-logs`: attributes projected as `attr_<key>` |

Every writer setting of a topic (also `columnar.row_group_size`, `.page_size`, `.dictionary`, `.dictionary.columns`, `.statistics`, `.bloom_filter`) is read in one place, `ColumnarConfig::for_topic` (`chronik-columnar/src/config.rs`), and its values are checked when set (`check_topic_config_value`, `chronik-common/src/metadata/traits.rs`; #271: up to v2.23.10 all but three were stored and ignored). A new `columnar.*` writer setting needs both. Test: `tests/cluster/e2e/columnar_settings.sh`.

**See [docs/COLUMNAR_STORAGE_GUIDE.md](docs/COLUMNAR_STORAGE_GUIDE.md) for full documentation.**

## Vector Search & Semantic Queries (v2.2.22+)

Chronik supports optional per-topic vector search using HNSW indexes and embeddings for semantic search.

### Enabling Vector Search

```bash
# Create the topic, then set its vector configs (see Columnar above for why
# not kafka-topics.sh --config)
kafka-topics.sh --create --topic logs --bootstrap-server localhost:9092
kafka-configs.sh --bootstrap-server localhost:9092 --alter --entity-type topics --entity-name logs \
  --add-config 'vector.enabled=true,vector.embedding.provider=openai,vector.embedding.model=text-embedding-3-small,vector.field=value'

# Set OpenAI API key
export OPENAI_API_KEY="sk-..."
```

### Vector Search API (Port 6092)

```bash
# Semantic search by text
curl -X POST http://localhost:6092/_vector/logs/search \
  -H "Content-Type: application/json" \
  -d '{"query": "database connection errors", "k": 10}'

# Hybrid search (vector + full-text)
curl -X POST http://localhost:6092/_vector/logs/hybrid \
  -H "Content-Type: application/json" \
  -d '{"query": "connection timeout", "k": 10, "vector_weight": 0.7}'

# Get index stats
curl http://localhost:6092/_vector/logs/stats

# List vector-enabled topics
curl http://localhost:6092/_vector/topics
```

### Configuration Options

| Config Key | Values | Default | Description |
|------------|--------|---------|-------------|
| `vector.enabled` | `true`, `false` | `false` | Enable vector search |
| `vector.embedding.provider` | `openai`, `external` | `openai` | Embedding provider |
| `vector.embedding.model` | model name | `text-embedding-3-small` | Model to use |
| `vector.field` | `value`, `key`, `$.json.path` | `value` | Field to embed |
| `vector.index.metric` | `cosine`, `euclidean`, `dot` | `cosine` | Distance metric (fresh and indexed vectors alike; `vector.hnsw.metric` also read) |

**See [docs/VECTOR_SEARCH_GUIDE.md](docs/VECTOR_SEARCH_GUIDE.md) for full documentation.**

## Unified API (Port 6092)

The Unified API provides a single endpoint for all query and admin operations:

```
┌─────────────────────────────────────────────────────────────┐
│                   Unified API (Port 6092)                    │
├─────────────────────────────────────────────────────────────┤
│  /_sql/*           SQL queries (DataFusion)                 │
│  /_vector/*        Vector search (HNSW + embeddings)        │
│  /_search/*        Full-text search (Elasticsearch-compat)  │
│  /admin/*          Cluster management                       │
│  /subjects/*       Schema Registry (Confluent-compatible)   │
│  /health           Health check                             │
└─────────────────────────────────────────────────────────────┘
```

### Key Endpoints

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/_sql` | POST | Execute SQL query |
| `/_sql/tables` | GET | List queryable topics |
| `/_vector/{topic}/search` | POST | Semantic search |
| `/_vector/{topic}/hybrid` | POST | Hybrid vector + text search |
| `/_search` | POST | Elasticsearch-compatible search |
| `/admin/status` | GET | Cluster status |
| `/subjects` | GET | List Schema Registry subjects |
| `/_stats/topics` | GET | Stored bytes per topic and layer (this node) |
| `/health` | GET | Health check |

### Full-text search (`/_search`, `/{topic}/_search`)

Elasticsearch query DSL over a searchable topic's records (hot index + archives). A field name is a record field (`value`, `key`, `offset`, `partition`, `timestamp`, `headers`, `topic`) or a path in the record's JSON value (`level`, `user.name`); internal archive columns only by their exact `_` name. Since the JSON field is columnar (archives written from this version; older ones answer neither):
- `range` on JSON numbers and strings; `term`/`match` as before.
- Aggregations on `/{topic}/_search`: terms, histogram, `date_histogram` (fixed intervals; run as a millisecond histogram, keys in ms with `key_as_string`), range, stats, avg/sum/min/max, cardinality, percentiles; `x.keyword` means `x`. Partials merge across archives, hot partitions and nodes (`topic_aggs.rs`).
- Exact `hits.total` for `size: 0`, aggregations or `track_total_hits: true`; otherwise the total is what the page collection saw (`gte`). Each record is counted once: hot only above what the archives listed for the same request hold (the hot index is snapshotted first, then the catalogue is read; #257), and each node only the partitions it leads.
- Query types: `match` (with `operator` and `minimum_should_match`; up to v2.22.2 both were ignored and every match ran as OR), `match_phrase` (`slop`), `term`, `range`, `bool`, `match_all`, `prefix`, `wildcard`, `regexp`, `fuzzy` (`fuzziness` 0–2 or `AUTO`, on the analyzed value: `connection` is `connect`; every term within the distance counts, matches score alike; refused with 422 up to v2.22.x), geo. A `term` on a JSON string needs all its words (`frontend` also finds `frontend-proxy`); `x.keyword` is the exact, case-sensitive value (raw column); each index segment reads the column's distinct values first (up to 1,024, single-valued): value absent, nothing matches; no other value holding all its words, the words alone answer (one word counts from its document frequency); else every candidate is checked against the column (`keyword_query.rs`). Patterns match indexed terms, lowercased and stemmed (`charg.*` finds "charging"; `*tion` misses "connection" = `connect`), in `term_patterns.rs`. A pattern on a JSON path whose fixed start is shorter than the longest literal every match holds (`*tion`, `c.che`; not `conn.*`) is matched against the archive's pattern term lists (`<segment>.patterns` inside the archive, its string terms laid out flat with a trigram index, about 5% of its size; `pattern_terms.rs`) instead of walking every term at the path in the dictionary (~0.5 s per archive with a million log-body terms). A literal of three bytes or more is looked up by its trigrams, and only the candidates' blocks of 64 terms are read and run through the automaton (`nnec` over 18.75M terms: 16 candidates, a few KB read instead of the 319 MB section); trigrams are indexed rarest first until their postings reach the section's term count, so the common ones (hex digits of identifiers) are left out. A literal with no indexed trigram, or a shorter one, scans the whole section by substring search, except on an archive read by range when the pattern has a fixed start: that walks (a few dictionary blocks). The hot index walks. Test: `tests/cluster/e2e/search_query_dsl.sh`.
- Bool `filter` clauses restrict without scoring (v2.20.2+; they were scored as `must` before) and are checked only for documents the scoring clauses' pruning lets through (`filtered_query.rs`). Per archive, a filter matching every document (a range covering it all) is left out and one matching nothing skips it; a range on a JSON number is decided from the archive's column bounds (and the column's cardinality byte) without opening its column (`range_filter.rs`); a bool of filters alone scores 0 and stops once the page is full.
- Relevance scores use the topic's statistics, not each index's: every archive and hot partition a search reads scores with the summed BM25 statistics of all of them (`corpus_stats.rs`, as Elasticsearch's `dfs_query_then_fetch`), so the same text scores the same everywhere and equal scores rank newest first. Per node: each node sums the indexes it holds (replicas included), so nodes agree when every node holds every partition (replication factor = node count); with fewer replicas, scores can still differ slightly between nodes. Test: `tests/cluster/e2e/search_scoring_across_archives.sh`.
- `sort` (v2.20.2+; parsed and ignored before): `_score`, `_doc` (= offset ascending), record fields (`offset`, `timestamp`, `partition`) and JSON paths (`status`, `user.name`, `x.keyword` = `x`); `"asc"`/`"desc"` or `{"order": …}`; ascending by default (`_score` descending); a missing value sorts last both ways; numbers before strings. Each source collects its top `from + size` from the fields' columns (`sort.rs`), hits carry `sort` values and no `_score` unless a key uses it, and the node and cluster merges order by them. Timestamps compare by the millisecond, as in `range`s and aggregations (archives written up to v2.23.7 store seconds, and those up to v2.23.8 have no usable bounds: reindex them). A numeric first key stops early: each block of 1,024 documents is bounded by its lowest and highest value (from `<segment>.bounds` inside the archive, every numeric column's per-block extremes behind a directory, so a search reads one column's; `column_bounds.rs`; else one pass over the column), blocks are read best bound first, and the first that cannot reach the threshold ends the segment; in newest-first archives a timestamp sort reads a block or two, ascending or descending. The threshold is the worst of the page this segment holds or, if better, the floor: the first key of the worst hit the hot index and the archives searched so far hold (`top_sorted_within`), and a record-time sort does not open an archive whose catalogue time range cannot reach it (1B records: Q73 840 → 52 ms, ascending 8 s → 77 ms). Test: `tests/cluster/e2e/search_sort.sh`.
- `match_all` ranks newest-first without reading every record: segments and archives are visited by the best rank they can hold (newest second, lowest partition, highest offset) and skipped once they cannot place a hit.
- `POST /admin/reindex` (admin key) rebuilds this node's archived search indexes from its raw tier in the background, one archive at a time: body `{"topic": "t"}` (all topics when absent). `GET /admin/reindex` reports progress (archives, rebuilt, incomplete, raced, failed). An archive whose records the raw tier does not all hold is left alone (`incomplete`). The rebuilt archive is swapped into the catalogue atomically; the old file goes after `CHRONIK_ARCHIVE_MERGE_GRACE_SECS`. Archives store each record once, their stored documents zstd in 64 KB blocks, records highest offset first (Tantivy index sorting on `_offset` descending, `tantivy_segment::archive_settings`; merges keep it). A ranked hit's second and offset come from the bounds where they settle them (a block within one second, a block of consecutive offsets), instead of a column read: in a cold remote archive each was a GET of its own. Equal scores rank newest first, so ranked searches and `match_all` stop reading once nothing later can place (per 1,024-document block, the newest second from there on: a few late-stamped records cost only their blocks) instead of reading every tie (10M records: match_all 27 → 0.26 ms, term 12 → 0.42 ms). Exact phrases (`match_phrase`, no slop) stop too: the Tantivy fork bounds a phrase's score per stretch from its words' skip entries (docs/TANTIVY_FORK.md). Per node: on a cluster, call each node.
- Damaged archives: every archive is checked against its Tantivy checksums when a search first opens it, when a merge reads it, and by a daily scrub of local archives. A damaged one is skipped by searches (answers say `gte` and `_shards.failed: 1`, incomplete; pages of hits said `eq` up to v2.22.x) and merges, rebuilt from the raw tier automatically (as a reindex does), and listed under `damaged` in `GET /admin/reindex` until then — for good when the raw tier no longer holds all its records. Metrics `chronik_archives_damaged`, `chronik_archives_repaired_total`. Test: `tests/cluster/e2e/archive_damage.sh`.
- Coverage check: every minute each node compares its led searchable partitions' offsets (log start to high watermark, records at least one check old) with what the archives and the hot index cover: `chronik_search_unsearchable_offsets` / `_partitions` (should be 0; with the hot index off, records awaiting their archive count), and a warning per gap. Test: `tests/cluster/e2e/search_coverage_metric.sh`.
- Count and aggregation results are cached per archive (archives never change; keyed by archive path, creation time and size, and the request's query and aggregations), so repeated dashboard queries recompute only the hot index.
- Archives on a remote store (S3, GCS, Azure) are read by byte range, not downloaded: each archive ends with a hotcache (a last tar entry: every file's offset in the tar and the bytes opening the index reads, recorded when it is written by opening it through a `RecordingDirectory`), found with one suffix GET; the other reads fetch the 64 KB blocks a query touches, runs of missing blocks at once (up to 8 MB per request), through a block cache. Not checksummed whole on first open (that reads every byte; Tantivy still checks file footers) and no term filter is built from them. Archives without a hotcache are downloaded whole as before. Metrics `chronik_search_remote_reads_total` (GETs), `_read_bytes_total`, `_read_file_bytes_total{kind}` (by archive file kind: `fast` columns, `idx` postings, `store` documents, ...). Term dictionaries are sstables (Tantivy feature `quickwit`): a lookup reads one block of a field's dictionary; the FST before it was read whole on a field's first use (34 MB of the JSON field per 1B-record archive). 100M records on SeaweedFS, cold queries after a restart: geomean 2.86 → 2.04 s; on local disk sstable is slower (cold 131 → 165 ms, hot 46 → 70 ms; many-word matches, phrases and regexps up to 6x). Before a query runs on such an archive, what it will read is fetched concurrently into the block cache (`warmup.rs`): its terms' postings (positions where needed) and the columns it reads (an exact `x.keyword` term's; for counts and aggregations also range filters' and the aggregations' fields; a single-term count fetches nothing, it is the document frequency); Tantivy reads synchronously, so each read had waited for its own GET. A page of hits then fetches its documents at once; a page sorted by a number fetches nothing ahead (it reads a few blocks); concurrent reads of one block fetch it once. A column (Tantivy fork, `reads_by_range`) fetches the 64 KB chunks its rows fall in and keeps them for the query, instead of all of it on open (up to v2.22.x a ranked search fetched every segment's timestamp and offset columns: 1B records, 77 queries cold 115.5 → 57.5 GB). 100M records, 16 merged archives: cold geomean 290–300 → 259 ms → 237 ms (156 unmerged: 2.04 s). Test: `tests/cluster/e2e/search_s3_ranges.sh`.

### Background Processing

**All columnar/vector processing happens AFTER produce in the WalIndexer background pipeline:**

```
Producer → WAL (fsync) → Response  (~2-10ms)
               │
               ▼ (background, async)
          WalIndexer
               │
    ┌──────────┼──────────┐
    ▼          ▼          ▼
 Tantivy    Parquet    Embeddings
 (search)   (SQL)      (vector)
```

**Query availability latency**:
- Kafka Fetch: Immediate
- Full-text search: < 500ms when hot text index enabled (HP Phase 1, default on; measured p50 18 ms / p95 86 ms for a single record, v2.23.1); falls back to 30–60s cold-only if `CHRONIK_HOT_TEXT_ENABLED=false`
- SQL queries: ~1s (HotDataBuffer) for recent data, 30-60s for cold Parquet-only topics
- Vector search: < 150ms with a local embedder, < 500ms with OpenAI (HP Phase 2, default on; measured p50 18 ms / p95 20 ms with a mock embedder, v2.23.1). Falls back to 30–90s if `CHRONIK_HOT_VECTOR_ENABLED=false`.

## Environment Variables

Key environment variables:
- `RUST_LOG` - Log level (debug, info, warn, error)
- `CHRONIK_KAFKA_PORT` / `--kafka-port` - Kafka listen port, single-node mode only (default: 9092). In cluster mode the port comes from `[node.addresses] kafka` in the config file and this is ignored.
- `CHRONIK_BIND_ADDR` - Bind address (default: 0.0.0.0)
- `CHRONIK_ADVERTISED_ADDR` - **CRITICAL** for Docker/remote access
- `CHRONIK_ADVERTISED_PORT` - Port advertised to clients
- `CHRONIK_DATA_DIR` - Data directory (default: ./data)
- `CHRONIK_PRODUCE_PROFILE` - ProduceHandler flush profile: `low-latency`, `balanced` (default), `high-throughput`
- `CHRONIK_WAL_PROFILE` - WAL commit profile: `low`, `medium`, `high`, `ultra` (auto-detected by default)
- `CHRONIK_WAL_ROTATION_SIZE` - Segment seal threshold: `100KB`, `250MB` (default), `1GB`, or raw bytes `268435456`
- `CHRONIK_WAL_TAIL_CACHE_BYTES` / `_MAX_BYTES` / `_TOTAL_BYTES` - Recent records each partition keeps in memory so followers and caught-up consumers read the log end without disk I/O. One node-wide budget (`_TOTAL_BYTES`, default `256MB`): a partition keeps at least `_BYTES` (default `2MB`; `0` turns the cache off), grows up to `_MAX_BYTES` (default `64MB`) while the node is within the total, and sheds back to the floor once it is not (idle partitions on their commit tick). A follower whose offset the cache no longer holds reads the file instead, ~100x slower. `KB`/`MB`/`GB` or bytes.
- `CHRONIK_CONNECTION_MAX_INFLIGHT_BYTES` - Requests one Kafka connection may have read and not yet handled (default `64MB`; `KB`/`MB`/`GB` or bytes). Past it the broker stops reading the connection and TCP holds the client back, so a client that does not wait for answers (`acks=0`) cannot fill the broker's memory. Per connection, never node-wide. An `acks=0` write also waits while its partition has ten WAL batches unwritten.
- `CHRONIK_PRODUCE_MEMORY_MAX_WAIT_MS` - How long a produce batch waits for room in the node's produce-memory budget (the flush profile's buffer memory: 16/32/128/512 MB) before it is refused with `KAFKA_STORAGE_ERROR` (default `10000`). Up to v2.22.2 it was refused at once (132,700 refusals logged at ERROR during a 1B-record load). A batch larger than the whole budget goes through alone. Metrics `chronik_produce_memory_wait_ms_total`, `chronik_produce_memory_rejections_total`.
- `CHRONIK_METRICS_PORT` - Prometheus `/metrics` port, single-node mode (default: 13092). Set it when running more than one broker on a host, or the second logs a bind failure for a listener it cannot move.
- `CHRONIK_REPLICA_LAG_TIME_MAX_MS` - How long a replica may stay measurably behind before leaving ISR (default: 10000). Kafka's `replica.lag.time.max.ms` equivalent; Kafka defaults to 30s, this is deliberately tighter so under-replication surfaces sooner. Cluster mode only.
- `CHRONIK_REPLICA_LAG_MAX_ENTRIES` - Optional record-count bound on follower lag. **Off unless set** (v2.17.0; it defaulted to 10000, which at high throughput ejected healthy followers and cut sustained acks=all throughput ~3.5x). Time (`CHRONIK_REPLICA_LAG_TIME_MAX_MS`) is the bound, as in Kafka since 0.9.
- `CHRONIK_REPLICA_REBUILD_CONCURRENCY` - Copies missing the start of their partition that a node rebuilds from the leader at once (default: 1). A rebuild re-reads the whole partition and the follower is out of ISR until it catches up, so it also waits until every replica is in sync, and the followers of a partition take turns (v2.20.7). Cluster mode only.
- `CHRONIK_FAILOVER_LIVENESS_SECS` - How long a partition's leader may be silent before the catalog leader moves leadership to an in-sync replica (default: 5; 30 up to v2.23.10, #260). Silence is measured by the catalog Raft's heartbeats (every 300 ms); checked every `CHRONIK_FAILOVER_TICK_SECS` (1). A new catalog leader watches for one whole window before it judges anyone. A record sent after a leader died is delivered 6–7 s later (31–34 s before). Cluster mode only. Test: `tests/cluster/e2e/leader_failover_time.sh`.
- `CHRONIK_AUTO_LEADER_REBALANCE` - Return partition leadership to the preferred replica (first in the replica list) once it is alive and in sync (default: `true`). Kafka's `auto.leader.rebalance.enable`. Before v2.16.2 failover was one-way. Cluster mode only.
- `CHRONIK_LEADER_REBALANCE_INTERVAL_SECS` - How often the preferred-leader check runs, and how long it waits after any leadership change (default: 300).
- `CHRONIK_LEADER_REBALANCE_MAX_PER_PASS` - Cap on preferred-leader moves per check (default: 50), so a skewed catalog is rebalanced in steps.
- `CHRONIK_WAL_INDEXER_SEGMENT_PAUSE_MS` - Pause between segments within one indexing run (default: 0). Runs are separated by a full indexing interval, except that a partition under pressure (its hot index more than half full of unarchived records, or a throttled produce waiting) wakes the indexer at once and has its active WAL segment sealed; this adds headroom inside a run on constrained disks.
- `CHRONIK_ARCHIVE_BUILD_CONCURRENCY` - Sealed segments prepared at once by the indexer (default: half the cores the process may use, at most 16, at least 1; up to v2.22.2 a quarter, at most 4). Each is read, its raw segment encoded and its Tantivy archive built (a writer of 2 threads sharing 256 MB) ahead of its turn; uploads, catalogue entries, hot-index eviction and WAL deletion still go segment by segment in offset order, and work prepared before a follower truncation is redone. Segments sealed while a run goes on join it (up to `max_segments_per_run`); partitions take turns in a run, the most behind first, each oldest first (up to v2.22.2 partition 0 archived its whole backlog before partition 15 began). 20M records into 16 partitions (32 cores, NVMe) were all searchable 46 s after the last was produced (478 s up to v2.22.2).
- `CHRONIK_SCRATCH_DIR` - Where archive builds, merges, reindexes and unpacks put temporary files (default: `{data_dir}/tmp`; up to v2.22.2 the system `/tmp`, which on a host whose root is a spinning disk made every build wait on it). Emptied at boot.
- `CHRONIK_INDEXER_MEMORY_BYTES` - Memory the WAL indexer may hold for sealed segments it is reading and preparing (default: a quarter of the memory the process may use, the cgroup limit of the process or a parent included; at least `256MB`; `KB`/`MB`/`GB` or bytes; `indexer_memory.rs`). A segment is prepared only once three times its expected decoded size fits (each topic's decoded/WAL ratio is measured as its segments are read, 16 until then); one larger than the whole budget goes alone. A WAL segment is also sealed once its records would decode to a twelfth of it (32 MB–1 GB), and sealing wakes the indexer at once, so a burst is archived while it arrives. Partitions are archived in parallel lanes (as many as `CHRONIK_ARCHIVE_BUILD_CONCURRENCY`), each in offset order. Above 70% of the memory limit (`memory_pressure.rs`, the process's anonymous memory sampled every 200 ms) no further segment is prepared, archive builds go to disk and the hot text index takes no new batches; from 60% the allocator returns freed memory at once (`purge_allocator` in `main.rs`). Producers are never slowed: the backlog stays in the WAL. Parquet of a segment is written in slices of at most 256 MB of record bytes (Arrow's 32-bit offsets; a segment over 2 GiB of values panicked the broker up to v2.23.11). Test: `tests/cluster/e2e/ingest_memory_limit.sh`.
- `CHRONIK_ARCHIVE_BUILD_MEMORY_BYTES` - Memory for archive builds (indexer, merges, reindex) that keep their Tantivy index in RAM, so only the finished tar is written to disk (default: an eighth of the memory the process may use, the cgroup limit included; `KB`/`MB`/`GB` or bytes; `0` builds everything on disk). A build reserves about twice its expected index (an indexer build: twice its records' bytes; a merge: its sources plus 10%) and is built in the scratch directory, as up to v2.22.2, when that does not fit. A 100M-record load: 109 → 33 GiB written, slowest build 183 → 76 s, peak memory +1.4 GiB. Committed archives log `in_memory`.
- `CHRONIK_BACKGROUND_THREADS` - Threads for background CPU work such as rebuilding HNSW vector indexes at boot (default: half the cores the process may use, at least 1). Those threads, and the WAL indexer's, run at nice 10 so request handling is scheduled first. Lower it if produce latency suffers right after a restart; raise it to finish rebuilds faster on an idle node.
- `CHRONIK_CLUSTER_JOIN` - `true` on a node added with `cluster add-node`: it starts with an empty catalog and is brought up to date by the leader instead of founding a cluster from its config. Leave unset on founding nodes.
- `CHRONIK_CATALOG_SNAPSHOT_EVERY` - Catalog Raft snapshot interval in applied entries (default 10000).
- `CHRONIK_METADATA_WAL_COMPACT_BYTES` - Compact the node-local metadata WAL once its segments reach this size (default `256MB`; `KB`/`MB`/`GB` or bytes). Checked every minute from 30 s after boot: writes pause while the state is copied, a checkpoint (`metadata_wal/checkpoint.img`, with the WAL offset it covers) is written and renamed into place, then the segments it covers are deleted. Boot loads the checkpoint and replays only later records.
- `CHRONIK_DR_RESTORE` - Restore a blank data directory from the object store: `auto` (default; single node only), `true` (also cluster nodes, for a whole lost cluster; fails if there is no image), `false`.
- `CHRONIK_DR_UPLOAD_INTERVAL_SECS` - How often changed disaster-recovery images are uploaded (default 60). Remote object stores only.
- `CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS` - How long a write waits for a higher offset reserve to be stored in the object store before it goes on without one (default `10000`; see Offsets across a lost disk). Remote object stores only.
- `CHRONIK_FAULT_FILE` - Test-only: fault injection on catalog Raft traffic (see Cluster Catalog on Raft). Never set in production.
- `CHRONIK_ADMIN_API_KEY` - API key for admin API authentication (Priority 2, **REQUIRED for production**)
- `CHRONIK_ADMIN_TLS_CERT` / `CHRONIK_ADMIN_TLS_KEY` - **NOT IMPLEMENTED.** Setting either logs a warning ("axum-server crate not available") and the admin API still serves plain **HTTP**. The whole Unified API (6092) is plaintext; there is no HTTPS anywhere yet. Tracked as Phase 4 in [docs/ROADMAP_SECURITY.md](docs/ROADMAP_SECURITY.md).
- `CHRONIK_SASL_ENABLED` - SASL authentication on the Kafka port (default: `false`). `true`/`required` refuses unauthenticated connections (they may send only ApiVersions/SaslHandshake/SaslAuthenticate; anything else closes the connection). `optional` verifies credentials when offered but still serves — and logs — unauthenticated clients: use it to stage a rollout, watch for "unauthenticated requests" warnings, then switch to `true`. Mechanisms offered: **SCRAM-SHA-512, SCRAM-SHA-256, PLAIN** (strongest first; PLAIN sends the password in the clear and is only safe under TLS).
- `CHRONIK_SASL_USERS` - `user1:pass1,user2:pass2`. There are **no default users**; with SASL enabled and this unset, every client is rejected. Names starting with `__chronik` are reserved and ignored.
- `CHRONIK_INTER_BROKER_SECRET` - Shared secret brokers use to authenticate to each other (replica fetches) as the reserved user `__chronik_broker`, SCRAM-SHA-512 (v2.16.6+). Same value on every broker, at least 16 characters. **Required in cluster mode when `CHRONIK_SASL_ENABLED=true`** — the node refuses to start without it, because followers would otherwise replicate nothing. The principal bypasses ACLs and cannot be created or deleted through `AlterUserScramCredentials`. The operator (chart 0.3.3+) generates it for SASL clusters as Secret `<cluster>-inter-broker`.
- `CHRONIK_ACL_ENABLED` - Require ACL authorization (default: `false`). Enforced on Produce (Write), Fetch (Read), consumer-group APIs (Read on group), and the ACL admin APIs (Alter on cluster).
- `CHRONIK_ACL_ALLOW_IF_NO_ACL` - Whether an operation with no matching rule is allowed (default: `true`). Set `false` to start closed.
- `CHRONIK_ACL_SUPER_USERS` - `User:admin,User:ops` — bypass all ACL checks. Keep one, or a mis-configured policy is unrecoverable.
- `CHRONIK_ACL_BINDINGS` - Bootstrap rules, `;`-separated: `User:alice,Topic,orders,Read,Allow;User:bob,Topic,app-*,Write,Allow`. Fields are `principal,resource_type,resource_name,operation,permission[,host]`. A trailing `*` on the name is a prefix pattern. Needed because the store starts empty: without it, enabling ACLs either permits everything or locks out the client that would write the first rule.
- `CHRONIK_API_KEY` - Require `X-API-Key` on the Unified API data plane (`/_sql`, `/_search`, `/_vector`, `/_query`). Unset = **open**, and these endpoints read topic data, so anyone reaching port 6092 bypasses Kafka-port SASL and ACLs entirely. `/health` stays open.
- `CHRONIK_TLS_CERT` / `CHRONIK_TLS_KEY` - TLS on the Kafka port. In cluster mode brokers then fetch from each other, forward produce requests and fan queries out over TLS, so `CHRONIK_TLS_CA_CERT` is required there (the node refuses to start without it). Operator: `spec.tls`.
- `CHRONIK_TLS_CA_CERT` - CA that signed the brokers' certificates: brokers verify each other against it, and a client certificate, when offered, is verified against it.
- `CHRONIK_TLS_REQUIRE_CLIENT_CERT` - `true`: clients must present a certificate signed by `CHRONIK_TLS_CA_CERT` (mTLS). Brokers present their own certificate to each other, so it must allow client authentication. Requires the CA.
- `CHRONIK_API_TLS_CERT` / `CHRONIK_API_TLS_KEY` - HTTPS for the Unified API. Falls back to `CHRONIK_TLS_CERT`/`_KEY`.
- `CHRONIK_S3_SSE` - Server-side encryption for objects written to S3-compatible storage: `AES256` (SSE-S3) or `aws:kms` (SSE-KMS). Unset = objects written unencrypted (the default). Applies to segments, Tantivy indexes, Parquet files and metadata DR uploads. GCS/Azure/local backends ignore it.
- `CHRONIK_S3_SSE_KMS_KEY_ID` - KMS key for `CHRONIK_S3_SSE=aws:kms`. Optional; without it S3 uses the bucket's default managed key.
- `CHRONIK_SCHEMA_REGISTRY_AUTH_ENABLED` - Enable HTTP Basic Auth for Schema Registry (default: `false`)
- `CHRONIK_SCHEMA_REGISTRY_USERS` - Comma-separated `user:pass` pairs for Schema Registry auth
- `CHRONIK_UNIFIED_API_PORT` - Unified API port (default: 6092)
- `CHRONIK_ONTOLOGY_ENABLED` - Enable the Ontology layer (`/ontology/v1/*` — typed objects, links, MCP tools for agents; v2.13.0+). Default `false`. Requires a `--features memory` build + the memory registry env (`CHRONIK_MEMORY_KAFKA`, `CHRONIK_MEMORY_API`) + an embedding provider (`CHRONIK_EMBEDDING_*`). Authored with the `chronik` CLI (`chronik ontology {validate,apply,ingest}`). See docs/ONTOLOGY_SDK.md. O-3 Actions are NOT included/wired.
- `OPENAI_API_KEY` - OpenAI API key for vector embeddings
- `CHRONIK_EMBEDDING_PROVIDER` - Default embedding provider: `openai`, `external`

- `/_sql` filters are applied while a Parquet file is decoded (`pushdown_filters`, set in `ColumnarQueryEngine::with_config`, `chronik-columnar/src/query_engine.rs`; #267): the filter's columns first, the others only for the rows it keeps, so a lookup of a few rows costs little whatever it selects. A row group's filter is evaluated once, before its other columns are read: the running top-n of `ORDER BY ... LIMIT n` therefore prunes nothing while every row group starts at once (#282). Test: `crates/chronik-columnar/tests/filters_while_decoding.rs`.
- `/_sql` `ORDER BY ... LIMIT n` with a wide column the sort does not read (text, binary, nested) over one topic is planned in two steps: the top `n` keys with `(_partition, _offset)`, then those rows by a semi join (analyzer rule `TopKKeysFirst`, `chronik-columnar/src/topk_keys_first.rs`; #282; `n` up to 10,000, no aggregate, join or volatile function). The second step leaves the filters out: a position names one record. Test: `crates/chronik-columnar/tests/topk_keys_first.rs`.
- `CHRONIK_QUERY_THREADS` - Threads that `/_sql`, `/_vector` and `/_query` requests run on (default: three quarters of the cores the process may use, at least 1), at nice 10 and apart from those serving Kafka clients (`query_runtime.rs`; #248). A query ends when its client disconnects.
- `CHRONIK_HOT_BUFFER_ENABLED` - Enable hot buffer for sub-second SQL query latency (default: `true`)
- `CHRONIK_HOT_BUFFER_MAX_BYTES` - Memory per node for the records `/_sql` serves before they are in Parquet (default: a sixteenth of what the process may use, between `128MB` and `512MB`; `KB`/`MB`/`GB` or bytes). A columnar topic serves every record waiting for Parquet, in offset order: if an offset is visible, so is every lower one of its partition (#247; up to v2.23.9 only the newest 100,000 were served and the ones before them were nowhere, silently). Refreshes read only what the log gained. A partition holding 64 MB, or its share once the buffer is 60% full, is written to Parquet ahead of the indexer (`early_parquet.rs`); at the limit its newest records wait for that. Rows no query read for a minute are dropped and read again when needed. Metrics `chronik_sql_hot_bytes`, `chronik_sql_early_parquet_files_total`, `chronik_sql_hot_held_back_total`, `chronik_sql_hot_waiting_records`. Test: `tests/cluster/e2e/sql_offsets_in_order.sh`.
- `CHRONIK_HOT_BUFFER_MAX_RECORDS` - Newest messages per partition `/_sql` serves of a topic without `columnar.enabled` (default: `100000`); `0` serves none of any topic.
- `CHRONIK_HOT_BUFFER_REFRESH_MS` - Hot buffer refresh interval in ms (default: `1000`)
- `CHRONIK_SQL_COLD_PROBE_MS` - How often `/_sql` re-checks whether a topic has gained its first Parquet segment, in ms (default: `1000`). Once the `{topic}_cold` table exists it refreshes itself on every scan, so this only bounds how long a brand-new topic stays hot-only.
- `CHRONIK_SQL_RESULT_CACHE_BYTES` - Memory for per-segment SQL aggregate results kept between queries (default: `64MB`; `0` turns the cache off). A repeated aggregate over one topic (`COUNT`, `SUM`, `MIN`, `MAX`, `AVG`, with or without `GROUP BY`/`HAVING`/`ORDER BY`/`LIMIT`; not distinct counts, quantiles, joins or subqueries) is answered from each Parquet segment's cached part plus the hot buffer, combined with the cluster merge (`sql_result_cache.rs`); segments never change, so a part stays valid while its file (path, size, mtime) does. The combined part of the whole reused segment set is cached too. Local segments only (remote object-store segments are scanned every time). Metrics `chronik_sql_result_cache_{hits,misses}_total`, `_bytes`, `_entries`. Test: `tests/cluster/e2e/sql_result_cache.sh`.
- `CHRONIK_SQL_RESULT_CACHE_TIME_WINDOWS` - Take `_timestamp <op> constant` and `BETWEEN` conditions out of the cache key (default: `true`): a segment wholly inside the window reuses the part computed without them, one wholly outside is skipped (by its Parquet footer time range), only a straddling segment is scanned; `now()` in them is fixed once per query. A sliding "last hour" dashboard hits the cache on every refresh.
- `CHRONIK_SQL_RESULT_CACHE_MIN_USES` - Uses of a query before its parts are cached (default: `2`), so one-off queries do not fill the cache. A request that finds more than 8 parts missing is answered by the engine and the parts are computed behind it (`fill_behind`; up to v2.23.10 that request computed them all itself and took 7–10 times a normal run, #256). Test: `tests/cluster/e2e/sql_cache_fill_off_request.sh`.
- `CHRONIK_SQL_RESULT_CACHE_MAX_ROWS` - Largest per-segment part kept (default: `10000` rows); a query whose part is larger runs uncached from then on.
- `CHRONIK_COLUMNAR_USE_OBJECT_STORE` - Enable S3/GCS/Azure for Parquet files (default: `false`, local-first). `/_sql` reads a file's local copy when there is one, else the store by range (`unified_api/parquet_bucket.rs`): an object's size comes from its metadata entry, not a HEAD (up to v2.23.10 every statement sent one HEAD per Parquet object of its table, ~1 ms each, #268), and the ranges read are kept in memory (`CHRONIK_SQL_REMOTE_CACHE_BYTES`, default `256MB`; `0` keeps none; a range over a quarter of it is not kept), so a repeated statement asks the store for nothing. Metrics `chronik_sql_remote_heads_total` (should stay 0), `_reads_total`, `_read_bytes_total`, `_cache_hits_total`, `_cache_bytes`. Test: `tests/cluster/e2e/sql_bucket_requests.sh` (needs docker). DataFusion reads all the files of a table through the first file's store and takes "not found" for "no such file", so a topic with files on disk and files only in the bucket (a merged file has no local copy) names them all through that one reader (`through_one_store`; up to v2.23.10 the rows of one kind were left out of every answer, silently). Test: `tests/cluster/e2e/sql_bucket_mixed_files.sh`
- `CHRONIK_COLUMNAR_S3_PREFIX` - Prefix for Parquet files in object storage (default: `columnar`)
- `CHRONIK_COLUMNAR_KEEP_LOCAL` - Keep local copy when uploading to object storage (default: `true`)
- `CHRONIK_HOT_TEXT_ENABLED` - Enable in-memory Tantivy hot text index for NRT search (default: `true`). Merged with cold Tantivy hits on `/_search`, query-cache bypassed while active. When a sealed WAL segment is archived and the hot index holds all of its offsets, the archive is merged from the hot index's segments instead of indexed again from the WAL (`chronik_archive_builds_total{source="hot"|"wal"}`; `hot_handoff.rs`); otherwise it is built from the WAL. The hot index uses the archive schema, so keys are not indexed, as in archives. A partition's batches are added in offset order: produce takes a `HotTicket` under the partition's append lock and hands the batch in after the WAL commit (up to v2.23.10 each batch went on a task of its own, and a search could find a batch while the one before it was still missing).
- `CHRONIK_HOT_TEXT_COMMIT_INTERVAL_MS` - In-memory buffer visibility flip interval (default: `100`). Purely a RAM-only Tantivy `commit` — no disk I/O.
- `CHRONIK_HOT_TEXT_BUSY_COMMIT_TICKS` / `CHRONIK_HOT_TEXT_BUSY_DOCS_PER_TICK` - A partition adding `BUSY_DOCS_PER_TICK` (default 500) records or more per commit tick commits every `BUSY_COMMIT_TICKS` ticks (default 5, i.e. 500 ms; 1 = every tick): each commit closes a segment whose merges cost as much CPU as indexing. Quiet partitions still commit every tick (single records searchable in ~20 ms). The commit timer skips a partition whose lock is busy, and a partition whose adds keep it busy commits from its add path once `BUSY_COMMIT_TICKS` intervals have passed (under a burst the timer queued behind every pending add, so nothing became visible until the backlog drained and the memory caps were not enforced).
- `CHRONIK_HOT_TEXT_MAX_DOCS` - Documents per (topic, partition) the hot index keeps once an archive covers the older ones (default: `100000`). Records no archive covers yet are never trimmed below this: they stay (up to `CHRONIK_HOT_TEXT_HARD_MAX_DOCS`) until archived, so every acknowledged record is searchable. Boot warm-up reloads this many plus everything after the last archive.
- `CHRONIK_HOT_TEXT_MAX_BYTES` - Memory for the whole hot text index of the node (default: an eighth of the memory the process may use). At it an add indexes nothing and leaves the batch to the archive, as at `CHRONIK_HOT_TEXT_HARD_MAX_DOCS`; batches waiting to be added may hold a quarter of it, more are left to the archive at once (`op="skipped_full"`) instead of queued without a bound (up to v2.23.11 the queue held ~4 GB of decoded batches at a full-speed load).
- `CHRONIK_HOT_TEXT_HARD_MAX_DOCS` - Memory bound per (topic, partition) in the hot index (default: 10x `CHRONIK_HOT_TEXT_MAX_DOCS`). At it, an add indexes only what fits (oldest first) and leaves the rest to the archive: counted in `chronik_hot_text_docs_total{op="skipped_full"}`, unsearchable until archived, and the partition asks the indexer to archive it now until the archive covers them; archived records are trimmed (also on idle commits) to make room again. Indexing them would only have the next commit evict them unarchived (`op="evicted_unarchived"`, still the fallback when a trim must cut past the archive). A burst faster than the partition archives (~230K records/s on 16 cores) reaches it, unless the topic sets `searchable.throttle.enabled`.
- `_all` matches a word in any text field and at any string path of a record's JSON (`json_any_path.rs`: paths from each segment's pattern list, else one dictionary lookup per path); a JSON record's `value` text is its values (strings decoded, keys left out), not its raw JSON. Term filters (`CTF2`) hold JSON words without their path too, so `_all` can skip archives; `CTF1` filters never rule such a word out (#297). Test: `tests/cluster/e2e/search_all_json.sh`.
- Per-topic `searchable.value.index` - `true`: index JSON-object records a second time as one text under `value` (their decoded values), besides by field (`Body`, `user.name`), in archives and the hot index. Default `false` (`true` up to v2.23.11; #274): that text is a fifth of every archive and 22% of the CPU of loading a searchable topic, and `_all` finds a word in any JSON field without it. Off, a query on `value` does not find the topic's JSON records (values that are not JSON objects are always indexed under `value`); `/_query` and hybrid search match on `_all`. Applies to records indexed after it is set.
- Per-topic `searchable.throttle.enabled=true` - Produce to a partition waits, before writing, until its hot index has room: pending records (held, queued, and admitted by other requests, reserved atomically) plus the batch within 80% of `CHRONIK_HOT_TEXT_HARD_MAX_DOCS`. Bursts then slow to the archive rate instead of leaving records unsearchable (10M records into one partition: 95 s instead of 22 s, none ever unsearchable). Off by default. A batch waits at most `CHRONIK_SEARCH_THROTTLE_MAX_WAIT_MS` (10000) and is then written anyway. Metrics `chronik_produce_search_throttle_ms_total`, `chronik_produce_search_throttle_timeouts_total`. Test: `tests/cluster/e2e/search_throttle.sh`.
- `CHRONIK_HOT_TEXT_WRITER_HEAP_BYTES` - Tantivy writer heap budget per partition in bytes (default: `15_000_000`, Tantivy minimum). In-memory only.
- `CHRONIK_HOT_TEXT_MERGE_MAX_DOCS` - Hot index segments merge only while under this many documents (default: `10000`; `0` never merges). Merging small ones keeps a quiet partition's 100 ms commits from piling up; large ones are left for trimming to delete whole. Up to v2.22.2 Tantivy's default policy merged up to millions of documents, rewriting records the hot index then trimmed: 28% of CPU while loading 100M records into a searchable topic (8,052 → 6,752 CPU-seconds, searchable 321 → 280 s, peak RSS 29.0 → 17.0 GiB).
- `CHRONIK_HOT_TEXT_BURST_WRITER_HEAP_BYTES` / `CHRONIK_HOT_TEXT_BURST_WRITER_THREADS` / `CHRONIK_HOT_TEXT_MAX_BURST_WRITERS` - A partition adding 2,000+ records between two hot commits gets a large writer (default 256MB, half the cores up to 8 indexing threads) after the commit, at most `MAX_BURST_WRITERS` at once across partitions (default: as many as fit in half the cores, at least 1; it was 4 regardless, and four 8-thread writers on 16 cores starved request handling; 0 = off); it goes back to small after ~5 s quiet. A partition that qualifies commits at once rather than being deferred (see `BUSY_COMMIT_TICKS`), so the swap is not delayed: a 1M-record burst on one partition is searchable ~5 s after it ends. Small stays the default because every active partition holds a writer.
- `CHRONIK_SEARCH_TIMEOUT_MS` - Time limit for a `/_search` or `/{topic}/_search` when the request sets no `timeout` (default: `10000`). At the limit the node answers with the hits found so far and `timed_out: true`; the merged answer is `timed_out` when any node's was. Keep it under the 30 s a node waits for its peers.
- `CHRONIK_SEARCH_CONCURRENCY` - Archived segments searched at once per request (default: cores the process may use, at most 8, on local disk; 32 on a remote store, where a search mostly waits on ranged reads).
- `CHRONIK_SEARCH_CACHE_BYTES` - Disk budget for unpacked archived segments kept between searches (default: `4GB`; accepts `KB`/`MB`/`GB` or raw bytes). Least recently used are deleted first. Only archives a remote store cannot serve by range (written before hotcaches) land here.
- `CHRONIK_SEARCH_RANGE_READS` - How archives on a remote store are read: `remote` (default) by byte range, through their hotcache (`remote_archive.rs`); `never` downloads each whole into the search cache, as up to v2.22.2; `always` also reads local archives by range (tests, measuring).
- `CHRONIK_SEARCH_REMOTE_CACHE_BYTES` - Memory for 64 KB blocks of remote archives read by range (default: `1GB`; `0` keeps none). Least recently used are dropped, except blocks a warm-up fetched for a query still running: warm-ups reserve room for them first (together at most three quarters of it; a warm-up waits while others hold it), so archives searched at once do not evict each other's. Metric `chronik_search_range_cache_bytes`.
- `CHRONIK_SEARCH_REMOTE_IO_THREADS` - Threads of the runtime ranged reads run on (default: `4`); searching threads wait on it.
- `CHRONIK_SEARCH_TERM_BLOCK_CACHE_BYTES` - Memory for decoded term dictionary blocks, for every index of the node (default: `256MB`; `0` keeps none). A term lookup decompresses its dictionary block and decodes it up to the term; a block read by a third lookup is kept decoded and later lookups binary-search it (a query reads its terms' blocks about twice, so one query alone never pays for decoding whole blocks). In the Tantivy fork (`tantivy_sstable::set_block_cache_bytes`). Metric `chronik_search_term_block_cache_bytes`.
- `CHRONIK_SEARCH_CACHE_OPEN_SEGMENTS` - Archived segments kept open at once (default: `4096`; `256` up to v2.20.3, when every search across many archives reopened most of them).
- `CHRONIK_SEARCH_CACHE_DIR` - Where unpacked segments go (default: `{data_dir}/search-cache`). Emptied at boot.
- `CHRONIK_SEARCH_MAX_RESULT_WINDOW` - Largest `from + size` a search accepts (default: `10000`, Elasticsearch's `index.max_result_window`). Every source on every node collects that many hits, so deeper pages are refused with 400 `illegal_argument_exception`.
- `CHRONIK_SEARCH_TERM_FILTERS` - Skip archived segments whose term filter (a Bloom filter of their words, `<archive>.terms`) proves a query cannot match them (default: `true`). `false` opens every archive. Never skips a real hit; skipped counts appear in the response's `_segments`.
- `CHRONIK_SEARCH_RESULT_CACHE_BYTES` - Memory for per-archive count and aggregation results kept between searches (default: `64MB`; `0` turns it off). Least recently used are dropped. Metrics `chronik_search_result_cache_{hits,misses}_total`, `_bytes`, `_entries`.
- `CHRONIK_FILE_CHECK_DELAY_SECS` - How long after boot the node looks for files of the local store a power cut or a disk left empty or short (default: `20`; `file_check.rs`). A damaged Parquet file is dropped and written again by the columnar catch-up; a damaged raw segment is logged at ERROR with its offsets and counted in `chronik_log_segments_damaged`, and a fetch of them gets `KAFKA_STORAGE_ERROR`. Files that replace the only other copy of some data are forced to disk first (`chronik_common::durable`; use it for any new one). Tests: `tests/cluster/e2e/power_loss.sh` (needs sudo), `damaged_files.sh`.
- `CHRONIK_ARCHIVE_SCRUB` - Verify the checksums of every local archive in the background (default: `true`): `CHRONIK_ARCHIVE_SCRUB_DELAY_SECS` (600) after boot, then every `CHRONIK_ARCHIVE_SCRUB_INTERVAL_SECS` (86400). Damaged archives (found by the scrub, a search or a merge) are rebuilt from the raw tier every `CHRONIK_ARCHIVE_REPAIR_INTERVAL_SECS` (60).
- `CHRONIK_SEARCH_COVERAGE_INTERVAL_SECS` - How often the coverage check runs (default: `60`; `0` turns it off).
- `CHRONIK_STORAGE_STATS_INTERVAL_SECS` - How often each node adds up what it stores per topic and partition, by layer (default: `60`; `0` turns it off): `wal` (WAL files on local disk), `segments` (raw segments), `parquet` (registered Parquet files), `index` (search archives); in-memory indexes are not counted. Published as `chronik_storage_usage_bytes` (the node's total; it read 0 up to v2.23.5, and the operator's disk-based scaling reads it) and `chronik_topic_stored_bytes{topic,layer}`, and served by `GET /_stats/topics` and `GET /_stats/topics/{topic}` on the Unified API (per partition too, with its log start, high watermark and records; behind `CHRONIK_API_KEY` like the data endpoints). DescribeLogDirs (`kafka-log-dirs.sh`, AdminClient `describeLogDirs`, v0-v4) answers from the same figures, read at the request: each partition the node holds a copy of with its total, the data directory as the log directory, and its filesystem's total and usable bytes (statvfs; up to v2.23.11 the directory was called `/data`, a partition's size was the raw segments the metadata recorded, and the space was made up and never sent, v0 only). This node's copies: on a cluster, call each node. Test: `tests/cluster/e2e/storage_stats.sh`.
- `chronik_memory_bytes{part}` - Heap memory by holder (`heap.rs` in chronik-monitoring; the counting allocator wraps mimalloc in `main.rs`): `heap` (allocated and not freed), `allocator` (what mimalloc holds from the system), `freed_not_returned`, then each holder's own count (`wal_tail_cache`, `produce_buffers`, `hot_text_index`, `hot_vector_index`, the SQL and search caches) and `other` (the rest: requests, queries, segments being archived). A new holder of much memory reports through `heap::Reported` or `heap::adjust`. Test: `tests/cluster/e2e/memory_gauges.sh`.
- `CHRONIK_SEARCH_TERM_FILTER_BYTES` - Memory for term filters kept between searches (default: `256MB`; `KB`/`MB`/`GB` or bytes). Least recently used are dropped and reloaded from the store on demand. Filters of a local store are mapped from their files instead and cost none of it.
- `CHRONIK_ARCHIVE_MERGE` - Merge runs of archived index segments of a partition (default: `true`). A pass runs `CHRONIK_ARCHIVE_MERGE_DELAY_SECS` (300) after boot, then every `CHRONIK_ARCHIVE_MERGE_INTERVAL_SECS` (900), or 30 s after an indexing run created archives if sooner. Only contiguous runs of at least 4 archives, together under `CHRONIK_ARCHIVE_MERGE_TARGET_BYTES` (1GB; up to v2.19.2: 64MB; `KB`/`MB`/`GB` or bytes, up to v2.22.2 bytes only, a unit ignored), none more than half the result (archives under `CHRONIK_ARCHIVE_MERGE_TIER_BASE_BYTES`, 16MB, count as 16MB), and of one schema; the longest such run from the left. Partitions merge concurrently (`CHRONIK_ARCHIVE_MERGE_CONCURRENCY`, default a quarter of the cores, 1 to 8; up to v2.22.2 one at a time). Up to v2.22.2 a run had to be of one fixed size tier (factors of 4 from 16MB), and a burst's archives of mixed sizes (96 of 36–452 MB at 100M records) never merged; aggregations over them took twice as long. A merged byte lands in an archive at least twice as large, so a record is rewritten a logarithmic number of times; archives per partition grow with the logarithm of its data. The catalogue swaps sources for the merge atomically, and only if every source is still registered; sources are deleted `CHRONIK_ARCHIVE_MERGE_GRACE_SECS` (60) later. While more sealed segments wait for the indexer than it prepares at once, a pass starts no further merge and resumes once it has caught up, deferring at most `CHRONIK_ARCHIVE_MERGE_MAX_DEFER_SECS` (1800). Merged and indexed archives are renamed into a local store, not copied. Each pass first sweeps archive files no catalogue entry references and older than `CHRONIK_ARCHIVE_ORPHAN_AGE_SECS` (3600) — what a crash mid-merge leaves. Metrics `chronik_archive_merge_passes_total` and `chronik_archive_merge_last_pass_runs` (runs the last pass merged, lost to a race, failed or deferred; 0 = it found nothing to merge, the archives have settled).
- `CHRONIK_TEST_ARCHIVE_MERGE_ABORT` - Test-only: `after-upload` or `after-swap` aborts the process at that point of a merge (see `tests/cluster/e2e/archive_merge_crash.sh`). Never set in production.
- `CHRONIK_HOT_VECTOR_ENABLED` - Enable in-memory hot vector index for NRT ANN search (default: `true`). Works with any configured embedding provider (OpenAI or external/local). Fire-and-forget from the produce path; embedder runs on a dedicated worker. A record is embedded exactly as the indexer embeds it: the topic's `vector.field` (`chronik_embeddings::text_to_embed`), its provider and model (topic config over `CHRONIK_EMBEDDING_*`, one provider per configuration: `shared_provider`), cut to the provider's input budget (`fit_input`); queries (`/_vector`, `/_query`) are embedded with the topic's provider too, and the query embedding cache is keyed by provider and model (up to v2.23.11 the hot path embedded the whole value with the server's provider, and the indexer took those vectors over). The hot index keeps a vector until the indexer's vector index holds its offset (evicted after the indexer's embedding step, never when a search archive commits). Test: `tests/cluster/e2e/vector_hot_settings.sh`.
- `CHRONIK_HOT_VECTOR_MAX_VECTORS` - Vectors per (topic, partition) the hot index holds that the indexer's vector index does not (default: `50000`): at it the partition asks the indexer to archive it now, as the hot text index does. Nothing is dropped below `CHRONIK_HOT_VECTOR_HARD_MAX_VECTORS` (default 10x, the memory bound): past it the oldest are dropped on the 250 ms trim timer, unsearchable until the indexer embeds them (`chronik_hot_vector_vectors_total{op="dropped_full"}`, and a warning). Up to v2.23.11 every partition was trimmed to this cap, so records past it dropped out of vector search until archived.
- `CHRONIK_HOT_VECTOR_BATCH_SIZE_LOCAL` - Batch size for the `external` embedding provider (default: `32`).
- `CHRONIK_HOT_VECTOR_BATCH_WINDOW_MS_LOCAL` - Flush window for `external` (default: `20`).
- `CHRONIK_HOT_VECTOR_BATCH_SIZE_OPENAI` - Batch size for OpenAI (default: `256`). Larger batch amortizes network round-trip.
- `CHRONIK_HOT_VECTOR_BATCH_WINDOW_MS_OPENAI` - Flush window for OpenAI (default: `200`). Larger window stays within tier-1 RPM for sustained high throughput.
- `CHRONIK_HOT_VECTOR_QUEUE_SIZE` - Bounded channel capacity between the produce path and the embedder worker (default: local 10K / OpenAI 20K). Overflow drops new entries — the cold path still embeds them from WAL, only freshness suffers.
- Per-topic `vector.hot.enabled=false` - Disable NRT enqueue for a specific topic while keeping cold-path embedding intact. Useful for cost-sensitive topics on OpenAI. Defaults to `true` for vector-enabled topics.
- `CHRONIK_VECTOR_CATCHUP` - Embed archived records a vector index is missing (default: `true`): records whose seal-time embed failed (provider down, out of credit) and partitions a node received by re-replication or repair. Reads them back from the node's own log; only offsets the indexer has archived; progress advances only on embeds with no failure. `CHRONIK_VECTOR_CATCHUP_DELAY_SECS` (180) after boot, then every `CHRONIK_VECTOR_CATCHUP_INTERVAL_SECS` (600), at most `CHRONIK_VECTOR_CATCHUP_MAX_RECORDS` (20000) per pass. Also removes the vector index of a topic absent from the catalog on two passes in a row.
- `CHRONIK_COLUMNAR_CATCHUP` - Write archived records Parquet is missing (default: `true`): history archived before `columnar.enabled` was set, and anything a seal-time write missed. Reads them back from the node's own log and writes them as Parquet files of about 200K records, skipping offsets a concurrent seal-time write covered (writes per partition are serialized). `CHRONIK_COLUMNAR_CATCHUP_DELAY_SECS` (120) after boot, then every `CHRONIK_COLUMNAR_CATCHUP_INTERVAL_SECS` (300), at most `CHRONIK_COLUMNAR_CATCHUP_MAX_RECORDS` (1000000) per pass.
- `CHRONIK_COLUMNAR_MERGE` - Merge each partition's small Parquet files (default: `true`; #190). Each flush writes one file (~300 an hour at 7K records an hour), and up to v2.23.4 none were merged, so a `/_sql` query over days ran out of file descriptors. A pass `CHRONIK_COLUMNAR_MERGE_DELAY_SECS` (120) after boot, then every `CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS` (300), skipped while the indexer is behind, rewrites runs of files consecutive and contiguous in offsets, in one time partition (`hour=`/`day=`), with the same columns, together under `CHRONIK_COLUMNAR_MERGE_TARGET_BYTES` (256MB; `KB`/`MB`/`GB` or bytes), into one, with the topic's writer settings. An older time partition is merged whole; the one holding the partition's newest file needs four files and none more than half the result (as archive merges), so the hour being written is not rewritten on every flush. The merged file replaces its sources in one metadata event (`ParquetSegmentsReplaced`; nothing changes if a source was removed meanwhile); sources are deleted `CHRONIK_COLUMNAR_MERGE_GRACE_SECS` (60) later, and unreferenced Parquet files a crash left are swept after `CHRONIK_COLUMNAR_MERGE_ORPHAN_AGE_SECS` (3600). Parquet segments are registered in the metadata store only: up to v2.23.4 the segment index kept a second copy, saved on every flush and never read back, so after a restart retention, follower truncation and topic deletion did not see Parquet written before it, and what they removed stayed listed for `/_sql`. Metrics `chronik_columnar_merges_total`, `_merge_files_total`, `_merge_bytes_total`. Test: `tests/cluster/e2e/columnar_merge.sh`. A merged file is written in the layout the topic's writer uses now (`chronik_columnar::merge::layout`), and each pass also writes again, alone, any file that lacks a column the topic projects now (`columnar.columns` set later, a field inferred later), newest first, up to `CHRONIK_COLUMNAR_BACKFILL_BYTES` of files a pass (default `1GB`; `0` none): up to v2.23.10 every query on such a column computed it from the old files' messages (#259). A file is checked by its footer, once per column set. Metrics `chronik_columnar_backfilled_files_total`, `chronik_sql_derived_file_rows_total` (rows queries still computed; stands still once the files are done). Test: `tests/cluster/e2e/columnar_backfill.sh`.
- `CHRONIK_DELETED_TOPIC_SWEEP` - Remove what topics absent from the catalog left on this node (default: `true`): their raw segments, search archives and catalogue entries, Parquet and vectors, as a deletion does (`deleted_topics.rs`); a node that installs a catalog snapshot taken after a delete never sees the delete itself. A topic is removed only when two passes in a row found it absent from the catalog, only while this node's catalog is caught up, never an internal `__` topic. `CHRONIK_DELETED_TOPIC_SWEEP_DELAY_SECS` (300) after boot, then every `CHRONIK_DELETED_TOPIC_SWEEP_INTERVAL_SECS` (1800). Searches never serve archives of topics the catalog does not know, swept or not. In a cluster it also removes this node's copy of a partition the catalog places only on other nodes (moved away by a reassignment or remove-node): WAL, archive, Parquet, vectors, hot indexes and local state, its recorded offsets reset to 0 so a copy placed here again copies the leader's log from the start; same two-pass and caught-up rules, checked once more under the partition's archive lock. Test: `tests/cluster/e2e/deleted_topic_archives.sh`. and `dropped_replica_cleanup.sh`.
- Deleting a topic purges its data on each node in the background (`TopicPurge::purge_topic`). A topic created again under the name waits for that on each node: the name is held from the moment the catalog applies the deletion (on the raft thread, before a later create can apply) until the node's purge ends (`topic_purges.rs`), and produce, DeleteRecords, fetch and the replica fetcher wait for it (at most 5 s, then answer the retriable `UNKNOWN_TOPIC_OR_PARTITION`). Up to v2.23.11 the new topic's first writes could be given offsets after the old topic's archive, which the purge then removed. Tests: `tests/cluster/e2e/topic_recreate.sh`, `topic_recreate_cluster.sh`.
- `CHRONIK_RETENTION` - Enforce topic `retention.ms` and `retention.bytes` on archived data, as Kafka does (default: `true`). Every `CHRONIK_RETENTION_CHECK_INTERVAL_SECS` (300; first `CHRONIK_RETENTION_DELAY_SECS`, 60, after boot) each node deletes whole raw segments, oldest first, older than `retention.ms` (by when archived, never before the records' own time) or beyond `retention.bytes` per partition; the newest segment always stays. The log start moves up (fetch, ListOffsets), then raw, Tantivy and Parquet files, vectors and hot-index entries wholly below it go; the same cleanup follows a DeleteRecords (which used to free WAL only), at once rather than on the next pass. A merged search archive or Parquet file holding records on both sides of the log start stays: searches and `/_sql` leave out its records below the log start, and the next merge pass rewrites it without them once half of it is below (up to v2.23.5 the cut was lowered to such a file's start, so on a node whose files had merged retention never deleted anything, and records below a DeleteRecords stayed searchable; #206). Internal `__` topics and compact-only topics are skipped; `-1` means no limit. New topics get Kafka's defaults (7 days, no size limit), including explicit CreateTopics without `retention.ms`. Test: `tests/cluster/e2e/retention_merged.sh`.
- Cold-path reuse - When the hot path is enabled, WalIndexer's cold embedding pipeline automatically reuses hot-cached vectors before calling the embedder, cutting embedding-API cost ~to zero for offsets that the hot path already embedded. A graceful stop runs the indexer once and then saves the vector indexes (between stops they are snapshotted every 5 minutes), so after a restart every record the hot index held is found at once; up to v2.23.11 they were missing until the vector catch-up.

## CRC and Checksum Architecture

**CRITICAL Understanding** (to prevent future debugging loops):

Chronik has **THREE SEPARATE CRC/CHECKSUM SYSTEMS** for different purposes:

### 1. Kafka RecordBatch CRC-32C (Wire Protocol)
**Location**: Inside each RecordBatch sent by producers
**Purpose**: Validate batch integrity from producer to consumer
**Algorithm**: CRC-32C (Castagnoli polynomial)
**Calculated Over**: partition_leader_epoch through end of batch (position 12+)
**Preservation Strategy**:
- `CanonicalRecord.compressed_records_wire_bytes` stores ORIGINAL compressed bytes
- Compression (gzip/snappy/zstd) is NON-DETERMINISTIC (timestamps, OS flags)
- Re-compressing produces DIFFERENT bytes → DIFFERENT CRC → Java clients reject
- **Solution**: Preserve original wire bytes, never re-compress (v1.3.18, v1.3.28-v1.3.59)

### 2. WalRecord V2 CRC32 (Internal WAL Integrity)
**Location**: WalRecord V2 header (offset 0x08-0x0B)
**Purpose**: Detect corruption in WAL files
**Algorithm**: CRC32 (IEEE 802.3)
**Problem**: Bincode serialization + preserved wire bytes = non-deterministic
**Solution (v1.3.63)**: **SKIP** checksum validation for V2 records entirely
- V2 records already have Kafka's CRC-32C for data integrity
- Adding second CRC on bincode-serialized data is redundant and error-prone
- `WalRecord::from_bytes` reads the CRC and does not check it (V2 is the only WAL record format)

**Why V2 Checksum Fails**:
```rust
// At write time:
let record = WalRecord::new_v2(...);  // Calculates CRC over struct fields
record.to_bytes();  // Serializes with that CRC

// At read time:
let record = WalRecord::from_bytes(data);  // Deserializes struct
record.verify_checksum();  // Recalculates CRC → DIFFERENT VALUE!
// Because: canonical_data contains compressed_records_wire_bytes which are
// non-deterministic, plus bincode serialization variations
```

### 3. Segment File Checksum (Chronik Segment Format)
**Location**: SegmentHeader.checksum (offset 0x22-0x25)
**Purpose**: Validate entire .segment file integrity
**Algorithm**: CRC32 (IEEE 802.3)
**Calculated Over**: Entire file from magic to end
**Used For**: Tier 2 raw segments uploaded to S3

**Historical CRC Issues** (Learn from these!):
- **v1.3.28**: Switched from CRC-32 to CRC-32C for Kafka protocol compatibility
- **v1.3.29**: Fixed CRC-32C endianness and byte range bugs
- **v1.3.30**: Removed incorrect 4-byte padding from RecordBatch
- **v1.3.31-v1.3.32**: Fixed CRC-32C bugs for Java client compatibility
- **v1.3.33**: Fixed CRC corruption by filtering batches in segment fetch
- **v1.3.59**: **MAJOR**: Preserve CRC when updating base_offset during produce
- **v1.3.63**: **MAJOR**: Skip WalRecord V2 checksum validation (redundant with Kafka CRC)

**Key Lesson**: Don't add redundant CRC layers! Each adds complexity and failure modes.

## Debugging Tips

### Protocol Debugging
```bash
# Enable debug logging for protocol
RUST_LOG=chronik_protocol=debug,chronik_server=debug cargo run --bin chronik-server
```

### WAL Debugging
```bash
# WAL-specific logging
RUST_LOG=chronik_wal=debug cargo run --bin chronik-server

# Check WAL recovery
RUST_LOG=chronik_wal::manager=trace cargo run --bin chronik-server
```

### Client Connection Issues
1. Check advertised address is set correctly
2. Verify client can resolve hostname
3. Check firewall/network rules
4. Enable protocol tracing: `RUST_LOG=chronik_protocol::frame=trace`

## CI/CD

GitHub Actions workflows (`.github/workflows/`):
- **CI** (`ci.yml`) - Check, test (lib/bins only), build on PRs
- **Release** (`release.yml`) - Multi-arch builds, Docker images, GitHub releases

Runs on self-hosted runner. Tests skip integration by default (`--lib --bins`).

## Project Structure Summary

```
chronik-stream/
├── crates/
│   ├── chronik-server/      # Main binary - integrated Kafka server + Unified API
│   ├── chronik-protocol/    # Kafka wire protocol (19 APIs)
│   ├── chronik-wal/         # WAL with recovery, compaction, checkpointing
│   ├── chronik-storage/     # Storage layer, segment I/O, object store, WalIndexer
│   ├── chronik-common/      # Shared types, metadata traits
│   ├── chronik-columnar/    # Arrow/Parquet columnar storage, SQL via DataFusion
│   ├── chronik-embeddings/  # Embedding providers (OpenAI, external)
│   ├── chronik-search/      # Tantivy full-text search integration
│   ├── chronik-query/       # Query processing
│   ├── chronik-monitoring/  # Prometheus metrics, tracing
│   ├── chronik-config/      # Configuration management
│   ├── chronik-cli/         # CLI tools
│   ├── chronik-raft/        # Raft consensus for clustering
│   ├── chronik-benchmarks/  # Performance benchmarks
│   ├── raft/                # Vendored TiKV raft (prost 0.12 compatible)
│   └── raft-proto/          # Vendored raft-proto (prost codegen)
├── tests/integration/       # Integration tests (WAL, Kafka clients, etc.)
├── tests/cluster/           # Local cluster test scripts
├── docs/                    # Documentation (guides, roadmaps)
└── .github/workflows/       # CI/CD pipelines
```

## Work Ethic and Quality Standards

**Core Principles:**
1. **NO SHORTCUTS** - Always implement proper, production-ready solutions
2. **CLEAN CODE** - Maintain clean codebase without experimental debris
3. **OPERATIONAL EXCELLENCE** - Focus on reliability, performance, maintainability
4. **COMPLETE SOLUTIONS** - Finish what you start, test thoroughly, document properly
5. **ARCHITECTURAL INTEGRITY** - One implementation, not multiple partial ones
6. **PROFESSIONAL STANDARDS** - Write code as if going to production tomorrow
7. **ABSOLUTE OWNERSHIP** - NEVER say "beyond scope", "not my responsibility", or "separate issue". If you discover a problem while working, YOU OWN IT. Fix it completely.
8. **END-TO-END VERIFICATION** - A fix is NOT complete until verified with real client testing (produce → crash → recover → consume). No excuses.
9. **NEVER RELEASE WITHOUT TESTING** - CRITICAL: Do NOT commit, tag, or push releases without actual testing
10. **NEVER CLAIM PRODUCTION-READY WITHOUT TESTING** - Do NOT claim anything is ready, fixed, or production-ready without verification
11. **FIX FORWARD, NEVER REVERT** - CRITICAL: In this house, we NEVER revert commits, delete tags, or rollback releases. We ALWAYS fix forward with the next version. Every bug is an opportunity to learn and improve. Reverting hides problems; fixing forward solves them permanently.

## CRITICAL RULE: NEVER USE GIT CHECKOUT/REVERT ON FILES

**ABSOLUTE PROHIBITION** - This rule was added 2025-11-28 after a catastrophic incident where `git checkout` destroyed 3 days of refactoring work (223 functions, ~3,570 complexity points eliminated).

**FORBIDDEN COMMANDS:**
- ❌ `git checkout <file>` - NEVER use this to revert files
- ❌ `git checkout -- <file>` - NEVER use this pattern
- ❌ `git restore <file>` - NEVER use this to discard changes
- ❌ `git reset --hard` - NEVER use this (destroys all uncommitted work)
- ❌ `git clean -fd` - NEVER use this (deletes untracked files)

**WHAT TO DO INSTEAD:**
1. **Manual Edit** - If you need to undo specific changes, manually edit the file to remove them
2. **Git Stash** - Use `git stash` to temporarily save changes (can be recovered)
3. **Copy First** - Create backups before any destructive operation: `cp file.rs file.rs.backup`
4. **Ask User** - If unsure, ALWAYS ask the user before any file reversion
5. **Edit Tool** - Use the Edit tool to surgically remove unwanted changes, NOT git commands

**TRIPLE CONFIRMATION PROTOCOL:**
IF the user explicitly asks to revert a file using git:
1. **FIRST CONFIRMATION**: "This will permanently destroy all uncommitted changes in <file>. Are you absolutely sure?"
2. **SECOND CONFIRMATION**: "This includes <list specific changes that will be lost>. Confirm you want to lose this work?"
3. **THIRD CONFIRMATION**: "Final warning: No undo possible. Type 'DESTROY CHANGES' to proceed."
ONLY after all 3 confirmations may you proceed.

**INCIDENT REPORT (2025-11-28):**
- **What Happened**: Used `git checkout` to revert 3 files, destroying 3 days of work
- **Files Affected**: produce_handler.rs, wal_replication.rs, metadata_wal_replication.rs
- **Work Lost**: Refactoring Phases 2.1-2.14 modifications to these files
- **Impact**: Had to reconstruct minimal stubs to get build working
- **Lesson**: Git checkout is IRREVERSIBLE for uncommitted changes. There is NO recovery.
- **Emotional Cost**: Developer worked 3 days with minimal sleep. Loss was devastating.

**REMEMBER**: Uncommitted changes destroyed by git are PERMANENTLY LOST. No .git history, no recovery, no undo. NEVER use git to revert files unless absolutely necessary AND triple-confirmed.

**Development Process:**
1. Understand existing code fully before changes
2. Plan properly - comprehensive plans, not quick fixes
3. Implement correctly - use the right approach even if it takes longer
4. **TEST FIRST, RELEASE SECOND** - ALWAYS test changes with real clients BEFORE committing/tagging
5. Clean as you go - no experimental files or dead code
6. Document decisions - explain architectural choices and trade-offs

**Quality Metrics:**
- Code should be production-ready on first implementation
- All features MUST be tested with real Kafka clients BEFORE release
- Error handling must be comprehensive
- Performance considered in every decision
- Security and reliability are non-negotiable

**Testing Requirements:**
- **CRITICAL**: On macOS development, NEVER use Docker for testing Chronik
- Docker builds take too long on macOS and Docker networking doesn't work well on macOS
- Always test Chronik natively with `cargo run --bin chronik-server`
- **CRITICAL**: Test with THE ACTUAL CLIENT that reported the bug
  - If Java clients report issues, test with Java clients (KSQLDB, kafka-console-consumer, Java producer/consumer)
  - If Python clients report issues, test with Python clients (kafka-python)
  - Testing with a different client than the one that failed is NOT testing
- **CRITICAL**: Test the EXACT failure scenario reported by the user
  - If user reports CRC errors, verify CRC validation passes
  - If user reports connection failures, verify connections succeed
  - Reproducing success with a different scenario is NOT testing the fix
- Java client testing location: `ksql/confluent-7.5.0/` contains KSQLDB and Java Kafka libraries
- Test BEFORE committing, tagging, or pushing any release
- **DO THINGS PROPERLY** - There is no point in doing things halfway or incorrectly. Properly is the normal, it's how you do things.
- **NEVER CHANGE WAL PROFILE WITHOUT ASKING** - The `CHRONIK_WAL_PROFILE` environment variable controls WAL batch intervals (low=2ms, medium=10ms, high=50ms, ultra=100ms). When comparing standalone vs cluster performance, ensure BOTH use the SAME profile. The cluster start script (`tests/cluster/start.sh`) sets `CHRONIK_WAL_PROFILE=high`. Do NOT change it without explicit user permission. If you need to test with a different profile, ASK FIRST.
