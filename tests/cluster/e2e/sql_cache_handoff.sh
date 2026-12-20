#!/bin/bash
# SQL result cache across the WAL -> Parquet handoff and a restart (#193).
#
# A cached aggregate part must never outlive the data it was computed
# without. On a single node with small WAL segments (so records move from the
# hot buffer to Parquet in many steps), a time-filtered COUNT(*) and its
# GROUP BY are asked over and over while records arrive and convert, and while
# the node restarts and reloads. Once everything has reached Parquet, every
# answer (asked three times, the cache admits a query on its second use) must
# equal the number of records produced and the engine's own answer to the same
# query made volatile (`random() >= 0`, which the cache refuses).
#
# Usage: sql_cache_handoff.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-cache-handoff.XXXXXX")
B=localhost:9092; T=handoff-test; V=handoff_test; N=60000
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
hits() { curl -s -m 5 localhost:13990/metrics 2>/dev/null | awk '$1 == "chronik_sql_result_cache_hits_total" { print $2 }'; }
count() { sql "$1" | jq -r '.rows[0].c // "err"'; }
PID=
start() {
  CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13990 \
  CHRONIK_WAL_ROTATION_SIZE=100KB CHRONIK_HOT_BUFFER_REFRESH_MS=200 RUST_LOG=info \
    "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { [ -n "$PID" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null; PID=; }
trap 'stop; rm -rf "$SCRATCH"' EXIT

echo "=== $LABEL ($BIN)"
start || { echo "FAIL: server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3
T0=$(date -u -d '-1 minute' +%Y-%m-%dT%H:%M:%SZ)
Q="SELECT COUNT(*) AS c FROM $V WHERE _timestamp >= TIMESTAMP '$T0'"
REF="SELECT COUNT(*) AS c FROM $V WHERE _timestamp >= TIMESTAMP '$T0' AND random() >= 0"
G="SELECT level, COUNT(*) AS c FROM $V WHERE _timestamp >= TIMESTAMP '$T0' GROUP BY level ORDER BY level"
GREF="SELECT level, COUNT(*) AS c FROM $V WHERE _timestamp >= TIMESTAMP '$T0' AND random() >= 0 GROUP BY level ORDER BY level"

# Asked before any record exists, then all through the load and conversion.
hammer() { while :; do sql "$Q" >/dev/null; sql "$G" >/dev/null; sleep 0.2; done; }
hammer & H=$!
awk -v n=$N 'BEGIN { split("info warn error debug", lv, " "); for (o = 0; o < n; o++)
  printf "k%d\t{\"level\":\"%s\",\"n\":%d}\n", o, lv[o % 4 + 1], o }' \
  | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
for _ in $(seq 120); do
  c=$(count "SELECT COUNT(*) AS c FROM ${V}_cold"); [ "$c" != err ] && [ "$c" -ge $N ] && break; sleep 1
done
kill $H 2>/dev/null; wait $H 2>/dev/null
[ "$c" = $N ] && ok "all $N records reached Parquet" || bad "records in Parquet: $c, want $N"
sleep 2

check() { # phase
  local i got want
  want=$(count "$REF")
  [ "$want" = $N ] && ok "$1: engine counts $N" || bad "$1: engine counts $want, want $N"
  for i in 1 2 3; do
    got=$(count "$Q")
    [ "$got" = "$want" ] || { bad "$1: cached COUNT ask $i = $got, engine $want"; return; }
  done
  ok "$1: COUNT x3 = $got"
  want=$(sql "$GREF" | jq -S -c .rows)
  for i in 1 2 3; do
    got=$(sql "$G" | jq -S -c .rows)
    [ "$got" = "$want" ] || { bad "$1: cached GROUP BY ask $i = $got, engine $want"; return; }
  done
  ok "$1: GROUP BY x3 = engine"
}
h0=$(hits)
check "after the handoff"
h1=$(hits)
[ "${h1:-0}" -gt "${h0:-0}" ] && ok "the cache served parts (hits ${h0:-0} -> $h1)" || bad "the cache served nothing (hits ${h0:-0} -> ${h1:-0})"

# Restart and ask through the reload.
stop
start || { echo "FAIL: server did not restart"; exit 1; }
hammer & H=$!
sleep 15
kill $H 2>/dev/null; wait $H 2>/dev/null
h0=$(hits)
check "after a restart"
h1=$(hits)
[ "${h1:-0}" -gt "${h0:-0}" ] && ok "the cache served parts after the restart (hits ${h0:-0} -> $h1)" || bad "the cache served nothing after the restart (hits ${h0:-0} -> ${h1:-0})"

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
