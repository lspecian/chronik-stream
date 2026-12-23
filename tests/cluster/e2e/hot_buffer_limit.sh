#!/bin/bash
# What /_sql serves of records not in Parquet, against
# CHRONIK_HOT_BUFFER_MAX_RECORDS (10,000 here). Two topics on one node get
# 100,000 records each in batches of 100, queried before the first Parquet
# flush (segments are at least 10 s old when indexed):
#   - one without columnar.enabled: exactly the newest 10,000, counted as
#     messages (#68: up to v2.18.1 it was the oldest 10,000);
#   - one with it: every record, whatever the limit (#247: up to v2.23.9 it
#     was the newest 10,000 too, and the rest were nowhere until the flush),
#     and still every record once the flush runs.
#
# Usage: hot_buffer_limit.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/hotbuf-$LABEL; LOG=tests/cluster/logs/hotbuf-$LABEL
B=localhost:9092; T=hotbuf; P=hotbuf_plain
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { curl -s -m 30 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"$1\"}"; }
num() { grep -o "\"$1\":[0-9]*" | head -1 | cut -d: -f2; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_HOT_BUFFER_MAX_RECORDS=10000 \
  "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null' EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
for t in $T $P; do $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 1 --replication-factor 1 >/dev/null 2>&1; done
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 2
for t in $T $P; do
  seq 0 99999 | awk '{ printf "{\"n\":%d}\n", $1 }' \
    | kcat -P -b $B -t $t -p 0 -X acks=1 -X batch.num.messages=100 -X linger.ms=50 2>/dev/null
done
sleep 4 # the hot buffer refreshes every second

held() { local r; r=$(sql "SELECT COUNT(*) AS c, MIN(_offset) AS lo, MAX(_offset) AS hi FROM $1"); echo "$(num c <<<"$r") $(num lo <<<"$r") $(num hi <<<"$r")"; }
expect "without Parquet: the newest up to the limit" "$(held $P)" "10000 90000 99999"
expect "columnar: every record before the flush" "$(held $T)" "100000 0 99999"

for _ in $(seq 60); do
  r=$(sql "SELECT COUNT(*) AS c FROM $T"); [ "$(num c <<<"$r")" = 100000 ] && break; sleep 5
done
expect "every record once flushed to Parquet" "$(num c <<<"$r")" "100000"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
