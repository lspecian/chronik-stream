#!/bin/bash
# No record is in neither the hot buffer nor Parquet while it moves (#201).
#
# A flush registers a Parquet file, then moves the hot buffer's flushed
# offset past it. A query that listed the topic's files before a flush and
# read the hot buffer after it counted that flush's records nowhere: the
# Parquet listing was cached for a second, and DataFusion plans a union's
# inputs concurrently. On a topic being written to, a COUNT(*) over one
# partition (a range that only grows) went from 1,825 to 933 and back.
#
# Single node, small WAL segments so records move to Parquet in many steps,
# a steady produce for ~100 s (three indexer runs), and the partition's
# COUNT(*) asked every 100 ms both uncached (`random() < 2`) and through the
# result cache. Pass: no answer is ever below an earlier one, and at the end
# every record is counted once.
#
# Usage: sql_handoff_no_gap.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-handoff-gap.XXXXXX")
B=localhost:9092; T=gap-test; V=gap_test
ROUNDS=1000; PER=20; N=$((ROUNDS * PER))
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
count() { sql "$1" | jq -r '.rows[0].c // "err"'; }
PID=
stop() { [ -n "$PID" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null; PID=; }
trap 'stop; rm -rf "$SCRATCH"' EXIT

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 \
CHRONIK_WAL_ROTATION_SIZE=100KB RUST_LOG=warn \
  "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }

# The topic, columnar on.
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3

# A steady trickle: $PER records of ~1 KB every 100 ms, keyed over partitions.
PAD=$(head -c 900 /dev/zero | tr '\0' x)
( for r in $(seq $ROUNDS); do
    for i in $(seq $PER); do printf 'k%d\t{"r":%d,"i":%d,"pad":"%s"}\n' $((r * PER + i)) $r $i "$PAD"; done
    sleep 0.1
  done ) | kcat -P -b $B -t $T -K '\t' -X acks=all -X linger.ms=5 2>/dev/null &
P=$!

UNCACHED="SELECT COUNT(*) AS c FROM $V WHERE _partition = 0 AND random() < 2"
CACHED="SELECT COUNT(*) AS c FROM $V WHERE _partition = 0"
best_u=0; best_c=0; drops_u=0; drops_c=0; polls=0
while kill -0 $P 2>/dev/null; do
  u=$(count "$UNCACHED"); c=$(count "$CACHED"); polls=$((polls + 1))
  if [ "$u" != err ]; then
    [ "$u" -lt "$best_u" ] && { drops_u=$((drops_u + 1)); echo "  drop (uncached): saw $best_u, now $u"; }
    [ "$u" -gt "$best_u" ] && best_u=$u
  fi
  if [ "$c" != err ]; then
    [ "$c" -lt "$best_c" ] && { drops_c=$((drops_c + 1)); echo "  drop (cached): saw $best_c, now $c"; }
    [ "$c" -gt "$best_c" ] && best_c=$c
  fi
  sleep 0.1
done
wait $P
echo "  $polls polls, partition 0 reached $best_u"
[ "$polls" -ge 200 ] && ok "$polls polls during the load" || bad "only $polls polls"
[ "$drops_u" -eq 0 ] && ok "uncached COUNT never went down" || bad "uncached COUNT went down $drops_u times"
[ "$drops_c" -eq 0 ] && ok "cached COUNT never went down" || bad "cached COUNT went down $drops_c times"

# Every record counted once, hot and Parquet together (the hot buffer is
# refreshed every second, so the last ones may take that long to show).
total=$N
for _ in $(seq 15); do
  got=$(count "SELECT COUNT(*) AS c FROM $V WHERE random() < 2"); [ "$got" = $total ] && break; sleep 1
done
[ "$got" = $total ] && ok "all $total records counted once" || bad "counted $got, want $total"

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
