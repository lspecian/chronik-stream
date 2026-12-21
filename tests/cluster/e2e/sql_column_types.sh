#!/bin/bash
# Issue #218: a columnar topic's inferred column types do not depend on which
# records arrive first, and a new topic's fields are queryable before its
# first Parquet file.
#
# One node, two columnar topics of metrics-shaped records: `value` is a number
# for gauges and an object for histograms (every fourth record).
#   1. `mixed` gets all 400 at once, a histogram first. Within 10 s, while the
#      records are only in the hot buffer: COUNT(name) = 400 and SUM(value) is
#      the sum of the numbers (up to v2.23.6 neither column existed until the
#      first flush, 30-60 s later).
#   2. `numfirst` gets the 300 numbers, is flushed to Parquet, then gets the
#      100 histograms.
#   3. Once both are in Parquet: `value` is Float64 in both and SUM(value) is
#      the same (up to v2.23.6 `mixed` stored it as text and SUM failed to plan).
#
# Usage: sql_column_types.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/sqltypes-$LABEL; LOG=tests/cluster/logs/sqltypes-$LABEL
B=localhost:9092
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"$1\"}"; }
num() { grep -o "\"$1\":[0-9]*" | head -1 | cut -d: -f2; }
# Records with offsets [from, to) whose offset modulo 4 is in the set "$3":
# 0 is a histogram, the others a gauge whose value is offset + 0.5.
records() {
  awk -v from="$1" -v to="$2" -v keep="$3" 'BEGIN { for (o = from; o < to; o++) {
    if (index(keep, o % 4) == 0) continue
    if (o % 4 == 0) printf "{\"name\":\"lat\",\"value\":{\"count\":3,\"sum\":1.5,\"buckets\":[1,2,0]},\"seq\":%d}\n", o
    else printf "{\"name\":\"cpu\",\"value\":%d.5,\"seq\":%d}\n", o, o
  } }'
}
# Twice the sum of the gauges' values, an integer.
want2=$(awk 'BEGIN { for (o = 0; o < 400; o++) if (o % 4) s += 2 * o + 1; print s }')
create() {
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" --add-config columnar.enabled=true >/dev/null 2>&1
}
sum2() { num s <<<"$(sql "SELECT CAST(ROUND(SUM(value) * 2) AS BIGINT) AS s FROM $1")"; }
value_type() { curl -s -m 10 localhost:6092/_sql/describe/$1 | grep -o '"name":"value","data_type":"[A-Za-z0-9]*"' | sed 's/.*"data_type":"//; s/"//'; }
cold_has_value() {
  for _ in $(seq 72); do
    curl -s -m 10 localhost:6092/_sql/describe/${1}_cold | grep -q '"name":"value"' && return 0; sleep 5
  done
  return 1
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_WAL_ROTATION_SIZE=64KB \
  "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null' EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
create mixed; create numfirst
sleep 2

echo "--- a histogram first, everything in one go (hot buffer only)"
records 0 400 0123 | kcat -P -b $B -t mixed -p 0 -X acks=1 2>/dev/null
n=""; s=""
for _ in $(seq 20); do
  n=$(num c <<<"$(sql "SELECT COUNT(name) AS c FROM mixed")"); s=$(sum2 mixed)
  [ "$n" = 400 ] && [ "$s" = "$want2" ] && break; sleep 0.5
done
expect "mixed: COUNT(name) before the first flush" "$n" "400"
expect "mixed: SUM(value) before the first flush (x2)" "$s" "$want2"

echo "--- numbers first, flushed, then the histograms"
records 0 400 123 | kcat -P -b $B -t numfirst -p 0 -X acks=1 2>/dev/null
cold_has_value numfirst || echo "  (numfirst: no Parquet with value after 6 min)"
records 0 400 0 | kcat -P -b $B -t numfirst -p 0 -X acks=1 2>/dev/null

echo "--- both in Parquet"
cold_has_value mixed || echo "  (mixed: no Parquet with value after 6 min)"
for t in mixed numfirst; do
  for _ in $(seq 72); do
    [ "$(num c <<<"$(sql "SELECT COUNT(*) AS c FROM ${t}_cold")")" = 400 ] && break; sleep 5
  done
  expect "$t: all records in Parquet" "$(num c <<<"$(sql "SELECT COUNT(*) AS c FROM ${t}_cold")")" "400"
  expect "$t: value column type" "$(value_type ${t}_cold)" "Float64"
  expect "$t: SUM(value) (x2)" "$(sum2 $t)" "$want2"
  expect "$t: histograms read as NULL" "$(num c <<<"$(sql "SELECT COUNT(*) AS c FROM $t WHERE value IS NULL")")" "100"
done

panics=$(grep -c panicked "$LOG-server.log")
expect "panics" "$panics" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
