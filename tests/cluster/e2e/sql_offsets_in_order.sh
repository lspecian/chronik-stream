#!/bin/bash
# #247: under a steady load, every offset below a partition's MAX(_offset) is
# visible to /_sql too: a reader that follows the offsets misses nothing.
#
# Single node, one columnar topic of one partition, ~15,000 records a second
# for 90 s, more than the indexer moves to Parquet between two of its runs.
# In a loop: MAX(_offset), then the count of offsets up to it, which must be
# MAX + 1. `random() < 2` keeps the counts out of the result cache.
#
# Usage: sql_offsets_in_order.sh <binary> <label>
# Needs: KAFKA_HOME, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sql-order.XXXXXX")
B=localhost:9092; T=inorder; RATE=15000; N=$((RATE * 90)); fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')" | jq -r '.rows[0].r // "err"'; }
echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 RUST_LOG=info \
  "$BIN" start > "$D/log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 2
$K/kafka-producer-perf-test.sh --topic $T --num-records $N --record-size 200 --throughput $RATE \
  --producer-props bootstrap.servers=$B acks=all > "$D/load" 2>&1 &
P=$!
polls=0; short=0; worst=0; fell=0; last=-1; stale=0
while kill -0 $P 2>/dev/null; do
  hi=$(sql "SELECT MAX(_offset) AS r FROM $T WHERE random() < 2"); [ "$hi" = err ] && { sleep 0.2; continue; }
  n=$(sql "SELECT COUNT(*) AS r FROM $T WHERE _offset <= $hi AND random() < 2"); [ "$n" = err ] && continue
  polls=$((polls + 1)); gap=$((hi + 1 - n))
  [ $gap -ne 0 ] && short=$((short + 1)); [ $gap -gt $worst ] && worst=$gap
  [ "$hi" -lt $last ] && fell=$((fell + 1)); last=$hi
  end=$($K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | cut -d: -f3); lag=$((end - hi)); [ $lag -gt $stale ] && stale=$lag
done
wait $P
echo "  $polls polls; newest visible record at most $stale records behind the log end"
[ $polls -ge 20 ] && echo "  ok   $polls polls" || { echo "  FAIL only $polls polls"; fail=1; }
[ $short -eq 0 ] && echo "  ok   every offset below the maximum was visible" || { echo "  FAIL $short of $polls polls missed offsets below the maximum, up to $worst"; fail=1; }
[ $fell -eq 0 ] && echo "  ok   the maximum never went down" || { echo "  FAIL the maximum went down $fell times"; fail=1; }
for _ in $(seq 60); do n=$(sql "SELECT COUNT(*) AS r FROM $T WHERE random() < 2"); [ "$n" = $N ] && break; sleep 1; done
[ "$n" = $N ] && echo "  ok   all $N records counted once" || { echo "  FAIL counted $n of $N"; fail=1; }
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
