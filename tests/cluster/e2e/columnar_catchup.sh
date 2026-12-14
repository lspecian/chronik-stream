#!/bin/bash
# History archived before `columnar.enabled` was set reaches `{topic}_cold`.
#
# The columnar catch-up re-reads archived records Parquet is missing from the
# node's raw tier (the WAL segments are deleted after indexing, so the flush
# alone cannot bring them back).
#
# One node, catch-up delay shortened. A topic without columnar storage gets
# N records and they are archived; then columnar.enabled is set. Every record
# must reach the cold table exactly once (COUNT = COUNT DISTINCT = N, the
# projected column right), and a topic columnar from the start must reach it
# in full too.
#
# Usage: columnar_catchup.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/colcatch-$LABEL; LOG=tests/cluster/logs/colcatch-$LABEL
B=localhost:9092; N=1000000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { curl -s -m 120 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"$1\"}"; }
num() { grep -o "\"$1\":[0-9]*" | head -1 | cut -d: -f2; }
pid=
start() { # extra env...
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_WAL_ROTATION_SIZE=16MB "$@" "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 120); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return; sleep 1; done
  echo "FAIL: $BIN did not come up"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; pid=; }
trap 'stop' EXIT
columnar() { # topic
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" \
    --add-config 'columnar.enabled=true,columnar.projection=otlp-logs' >/dev/null 2>&1
}
produce() { # topic
  awk -v n="$N" 'BEGIN { for (o = 0; o < n; o++)
    printf "{\"severity\":\"%s\",\"resource\":{\"service.name\":\"svc%d\"},\"body\":\"record %d\"}\n", (o % 6 ? "INFO" : "ERROR"), o % 5, o }' |
    kcat -P -b $B -t "$1" -p 0 -X acks=1 -X linger.ms=20 -X batch.num.messages=10000 2>/dev/null
}
create() { $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 >/dev/null 2>&1; }
archived_to() { # topic: highest offset its raw segments hold (-1: none)
  find "$D" -path "*segments/segments/$1/0/*" -name '*.segment' 2>/dev/null \
    | sed -E 's|.*/[0-9]+-([0-9]+)\.segment$|\1|' | sort -n | tail -1 | grep . || echo -1
}
cold() { sql "SELECT COUNT(*) AS c FROM ${1//-/_}_cold" | num c; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"

start CHRONIK_COLUMNAR_CATCHUP_DELAY_SECS=5 CHRONIK_COLUMNAR_CATCHUP_INTERVAL_SECS=10
create cc-old
produce cc-old
for _ in $(seq 120); do [ "$(archived_to cc-old)" -ge $((N - 1)) ] && break; sleep 5; done
expect "history archived before columnar storage" "$(archived_to cc-old)" "$((N - 1))"
expect "no cold table yet" "$(cold cc-old)" ""
columnar cc-old
c=0
for _ in $(seq 120); do c=$(cold cc-old); [ "${c:-0}" = $N ] && break; sleep 5; done
expect "catch-up: every record in the cold table" "${c:-0}" "$N"
r=$(sql "SELECT COUNT(DISTINCT _offset) AS d, MIN(_offset) AS lo, MAX(_offset) AS hi FROM cc_old_cold")
expect "catch-up: each offset once" "$(num d <<<"$r")" "$N"
expect "catch-up: lowest offset" "$(num lo <<<"$r")" "0"
expect "catch-up: highest offset" "$(num hi <<<"$r")" "$((N - 1))"
expect "catch-up: projected ERROR count" \
  "$(sql "SELECT COUNT(*) AS c FROM cc_old_cold WHERE severity = 'ERROR'" | num c)" "$(( (N + 5) / 6 ))"
expect "catch-up logged its work" "$(grep -c 'columnar catch-up pass: wrote' "$LOG-server.log" | awk '{print ($1 > 0)}')" "1"

create cc-new
columnar cc-new
sleep 2
produce cc-new
c=0
for _ in $(seq 60); do c=$(cold cc-new); [ "${c:-0}" = $N ] && break; sleep 5; done
expect "columnar from the start: every record in the cold table" "${c:-0}" "$N"
expect "columnar from the start: each offset once" "$(sql "SELECT COUNT(DISTINCT _offset) AS d FROM cc_new_cold" | num d)" "$N"

expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
