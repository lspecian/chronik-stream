#!/bin/bash
# DEFINITIVE way to start a local 3-node Chronik cluster for testing
# This is THE ONLY script to use for local cluster testing

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
# Nodes run from the repo root: data_dir in the node configs is relative to it.
cd "$PROJECT_ROOT"
# Normally the release build from this tree. `CHRONIK_BIN` points it at another
# binary instead, which is how a fix gets compared against the released artifact
# that still has the bug: a pre/post run needs both, and overwriting
# target/release to get the old one loses the new one.
BINARY="${CHRONIK_BIN:-$PROJECT_ROOT/target/release/chronik-server}"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

echo -e "${GREEN}========================================${NC}"
echo -e "${GREEN}Chronik Local Test Cluster${NC}"
echo -e "${GREEN}========================================${NC}"
echo

# Check if binary exists
if [ ! -f "$BINARY" ]; then
    echo -e "${RED}ERROR: Binary not found at $BINARY${NC}"
    echo "Run: cargo build --release --bin chronik-server"
    exit 1
fi

# Check if cluster is already running
if pgrep -f "start --config $SCRIPT_DIR/node[123].toml" > /dev/null; then
    echo -e "${YELLOW}WARNING: Cluster appears to be already running${NC}"
    echo "Run ./tests/cluster/stop.sh first"
    exit 1
fi

# Nodes are found by their config path, never by binary name: a copy of the
# binary under another name (a build kept for comparison) used to escape both
# this check and stop.sh, so the old cluster kept its ports, the new nodes died
# on bind, and every check after that tested the old cluster.
. "$SCRIPT_DIR/ports_free.sh"

# Clean up old data
echo -e "${YELLOW}Cleaning up old data...${NC}"
rm -rf "$SCRIPT_DIR"/data/node{1,2,3}
mkdir -p "$SCRIPT_DIR"/data/node{1,2,3}
mkdir -p "$SCRIPT_DIR"/logs

# Start nodes
# CRITICAL: Use RUST_LOG=info (not debug) to prevent log bomb with many partitions
# CHRONIK_DEFAULT_SEARCHABLE=true enables real-time indexing for all auto-created topics
# CHRONIK_DEFAULT_COLUMNAR=true enables Parquet file creation for SQL analytics

echo -e "${GREEN}Starting Node 1...${NC}"
OPENAI_API_KEY="${OPENAI_API_KEY:-}" CHRONIK_EMBEDDING_PROVIDER="${CHRONIK_EMBEDDING_PROVIDER:-openai}" CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_DEFAULT_COLUMNAR=true RUST_LOG="${RUST_LOG:-info,chronik_server::integrated_server::server=warn,chronik_wal::group_commit=warn,tantivy=warn}" "$BINARY" start --config "$SCRIPT_DIR/node1.toml" \
    > "$SCRIPT_DIR/logs/node1.log" 2>&1 &
echo $! > "$SCRIPT_DIR/data/node1.pid"

sleep 2

echo -e "${GREEN}Starting Node 2...${NC}"
OPENAI_API_KEY="${OPENAI_API_KEY:-}" CHRONIK_EMBEDDING_PROVIDER="${CHRONIK_EMBEDDING_PROVIDER:-openai}" CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_DEFAULT_COLUMNAR=true RUST_LOG="${RUST_LOG:-info,chronik_server::integrated_server::server=warn,chronik_wal::group_commit=warn,tantivy=warn}" "$BINARY" start --config "$SCRIPT_DIR/node2.toml" \
    > "$SCRIPT_DIR/logs/node2.log" 2>&1 &
echo $! > "$SCRIPT_DIR/data/node2.pid"

sleep 2

echo -e "${GREEN}Starting Node 3...${NC}"
OPENAI_API_KEY="${OPENAI_API_KEY:-}" CHRONIK_EMBEDDING_PROVIDER="${CHRONIK_EMBEDDING_PROVIDER:-openai}" CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_DEFAULT_COLUMNAR=true RUST_LOG="${RUST_LOG:-info,chronik_server::integrated_server::server=warn,chronik_wal::group_commit=warn,tantivy=warn}" "$BINARY" start --config "$SCRIPT_DIR/node3.toml" \
    > "$SCRIPT_DIR/logs/node3.log" 2>&1 &
echo $! > "$SCRIPT_DIR/data/node3.pid"

sleep 3

# Check if all nodes are running
echo
echo -e "${GREEN}Checking node status...${NC}"
for i in 1 2 3; do
    if [ -f "$SCRIPT_DIR/data/node$i.pid" ]; then
        PID=$(cat "$SCRIPT_DIR/data/node$i.pid")
        if ps -p $PID > /dev/null 2>&1; then
            PORT=$((9091 + i))
            echo -e "${GREEN}✓ Node $i: Running (PID $PID, port $PORT)${NC}"
        else
            echo -e "${RED}✗ Node $i: Failed to start${NC}"
            cat "$SCRIPT_DIR/logs/node$i.log"
            start_failed=1
        fi
    fi
done
if [ "${start_failed:-0}" = 1 ]; then
    echo -e "${RED}Cluster did NOT start: see the node log(s) above${NC}"
    exit 1
fi

echo
echo -e "${GREEN}========================================${NC}"
echo -e "${GREEN}Cluster started successfully!${NC}"
echo -e "${GREEN}========================================${NC}"
echo
echo "Bootstrap servers: localhost:9092,localhost:9093,localhost:9094"
echo
echo "Logs:"
echo "  Node 1: $SCRIPT_DIR/logs/node1.log"
echo "  Node 2: $SCRIPT_DIR/logs/node2.log"
echo "  Node 3: $SCRIPT_DIR/logs/node3.log"
echo
echo "To stop: ./tests/cluster/stop.sh"
echo "To tail logs: tail -f $SCRIPT_DIR/logs/node*.log"
