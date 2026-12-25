#!/bin/bash
# Heap memory by holder: `chronik_memory_bytes{part}`.
#
# Up to v2.23.10 nothing said where a broker's memory went: a node at rest
# held 0.6–1.9 GB of heap after a few queries and no metric explained more
# than ~70 MB of it. Now the allocator counts every byte allocated and not
# freed (`heap`), mimalloc says what it holds from the system (`allocator`;
# `freed_not_returned` is the difference), and each holder reports its own
# size; `other` is the rest.
#
# One node, a searchable columnar topic. Before any record the parts are 0
# and the heap is small; after records the WAL tail cache, the hot text index
# and the SQL hot buffer hold some, the parts never add up to more than the
# heap, and `heap` agrees with what the process holds (at most its RSS). The
# topic deleted, the hot text index gives back what it reported.
#
# Usage: memory_gauges.sh <binary> <label>
# Needs: KAFKA_HOME, curl.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/memory-gauges-$LABEL; LOG=tests/cluster/logs/memory-gauges-$LABEL
B=localhost:9092; METRICS=13996; T=held
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
scrape() { SNAP=$(curl -s -m 10 "localhost:$METRICS/metrics"); }
# A part from the last scrape (one scrape per phase, so the parts agree).
part() { printf "%s\n" "$SNAP" | awk -v p="chronik_memory_bytes{part=\"$1\"}" '$1 == p { print $2; f = 1 } END { if (!f) print "absent" }'; }
check() { # name condition-description test-expression
  if eval "$3"; then ok "$1: $2"; else bad "$1: $2"; fi
}
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_METRICS_PORT=$METRICS \
    CHRONIK_ARCHIVE_MERGE=false CHRONIK_COLUMNAR_MERGE=false CHRONIK_COLUMNAR_CATCHUP=false RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT
sleep 3

scrape
heap=$(part heap)
if [ "$heap" = absent ]; then
  bad "chronik_memory_bytes is published"
  echo "FAILED"; exit 1
fi
ok "chronik_memory_bytes is published"
alloc=$(part allocator)
check "at rest" "heap $heap bytes, under 100 MB" '[ "$heap" -gt 0 ] && [ "$heap" -lt 100000000 ]'
check "at rest" "allocator $alloc holds at least the heap" '[ "$alloc" -ge "$heap" ]'
for p in wal_tail_cache hot_text_index hot_vector_index produce_buffers; do
  v=$(part $p); check "at rest" "$p is $v" '[ "$v" = 0 ]'
done

$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 2 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
for i in $(seq 40000); do
  echo "{\"level\":\"info\",\"msg\":\"request $i done in $((i % 97)) ms\",\"svc\":\"api-$((i % 7))\"}"
done | $K/kafka-console-producer.sh --bootstrap-server $B --topic $T >/dev/null 2>&1
# The SQL hot buffer fills when a query reads the topic.
curl -s -m 30 localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) FROM $T\"}" >/dev/null
sleep 3

scrape
heap=$(part heap); alloc=$(part allocator); freed=$(part freed_not_returned); other=$(part other)
check "loaded" "heap $heap grew" '[ "$heap" -gt 0 ]'
check "loaded" "freed_not_returned $freed = allocator $alloc - heap" '[ "$freed" -eq $(( alloc > heap ? alloc - heap : 0 )) ]'
known=0
for p in wal_tail_cache produce_buffers hot_text_index hot_vector_index sql_hot_buffer sql_result_cache \
  sql_remote_cache search_result_cache search_range_cache search_term_block_cache; do
  v=$(part $p); known=$((known + v))
done
for p in wal_tail_cache hot_text_index sql_hot_buffer; do
  v=$(part $p); check "loaded" "$p holds $v bytes" '[ "$v" -gt 0 ]'
done
check "loaded" "the parts ($known) and other ($other) add up to the heap ($heap)" '[ $((known + other)) -eq "$heap" ]'
check "loaded" "the parts ($known) are within the heap" '[ "$known" -le "$heap" ]'
rss=$(( $(awk '/^VmRSS/ { print $2 }' /proc/$pid/status) * 1024 ))
check "loaded" "heap $heap within the process's RSS $rss" '[ "$heap" -le "$rss" ]'

scrape; hot=$(part hot_text_index)
$K/kafka-topics.sh --bootstrap-server $B --delete --topic $T >/dev/null 2>&1
for _ in $(seq 30); do scrape; [ "$(part hot_text_index)" = 0 ] && break; sleep 1; done
v=$(part hot_text_index)
check "deleted" "hot_text_index gives back its $hot bytes (now $v)" '[ "$v" = 0 ]'

if [ $fail = 0 ]; then echo "PASSED"; else echo "FAILED"; fi
exit $fail
