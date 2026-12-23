#!/bin/bash
# #237: a columnar topic's column types follow all of its records, not the
# first Parquet write of one partition, and a field first seen after that
# write can be queried from the hot buffer.
#
# One node, a topic of 3 partitions, each step waiting for the one before to
# be in Parquet:
#   1. partition 1 gets objects for `value`, integers for `n`, null for `flag`.
#      `flag = TRUE` plans (the field has no type yet) and matches nothing.
#   2. partition 2 gets numbers for `value`, floats for `n`. SUM and the types
#      are numeric, hot and in Parquet, over both files.
#   3. partition 0 gets `flag` = true and a new field `is_monotonic`. Both
#      answer within 10 s, before any Parquet write, and after it.
#   4. one record with text for `value` leaves it numeric.
# And three partitions whose first writes land in one indexing run keep the
# types all three need.
#
# Usage: sql_column_widening.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sql-widening.XXXXXX")
B=localhost:9092; T=widen; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
one() { sql "$1" | jq -r 'if .rows then .rows[0].r else (.message // .error | tostring | .[0:110]) end'; }
soon() { # <what> <sql> <want>: within 10 s
  local got; for _ in $(seq 20); do got=$(one "$2"); [ "$got" = "$3" ] && break; sleep 0.5; done; expect "$1" "$got" "$3"
}
type_of() { curl -s -m 10 "localhost:6092/_sql/describe/$1" | jq -r --arg c "$2" '.columns[]? | select(.name == $c) | .data_type'; }
in_parquet() { # <table> <records>
  local got; for _ in $(seq 90); do got=$(one "SELECT COUNT(*) AS r FROM ${1}_cold"); [ "$got" = "$2" ] && return 0; sleep 2; done
  expect "$1: records in Parquet" "$got" "$2"
}
put() { kcat -P -b $B -t "$1" -p "$2" -X acks=all 2>/dev/null; }
create() {
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 3 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" --add-config columnar.enabled=true >/dev/null 2>&1
}

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 CHRONIK_WAL_ROTATION_SIZE=20KB RUST_LOG=info \
  "$BIN" start > "$D/log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }
create $T; create together; sleep 2

echo "--- objects, integers and nulls first"
seq 100 | awk '{printf "{\"name\":\"lat\",\"value\":{\"count\":%d},\"n\":%d,\"flag\":null}\n", $1, $1}' | put $T 1
soon "hot: records" "SELECT COUNT(name) AS r FROM $T" 100
soon "hot: flag = TRUE on nulls" "SELECT COUNT(*) AS r FROM $T WHERE flag = TRUE" 0
in_parquet $T 100
soon "Parquet: flag = TRUE on nulls" "SELECT COUNT(*) AS r FROM $T WHERE flag = TRUE" 0
expect "Parquet: flag IS NULL" "$(one "SELECT COUNT(*) AS r FROM $T WHERE flag IS NULL")" 100

echo "--- numbers in another partition"
seq 100 | awk '{printf "{\"name\":\"cpu\",\"value\":%d.5,\"n\":%d.25,\"flag\":null}\n", $1, $1}' | put $T 2
soon "hot: SUM(value)" "SELECT SUM(value) AS r FROM $T" 5100.0
in_parquet $T 200
soon "Parquet: SUM(value)" "SELECT SUM(value) AS r FROM $T" 5100.0
expect "Parquet: SUM(n) over integers and floats" "$(one "SELECT SUM(n) AS r FROM $T")" 10125.0
expect "Parquet: a filter on value" "$(one "SELECT COUNT(*) AS r FROM $T WHERE value > 50")" 51
expect "Parquet: value type" "$(type_of $T value)" Float64
expect "Parquet: value type in the cold table" "$(type_of ${T}_cold value)" Float64
expect "Parquet: objects read as NULL" "$(one "SELECT COUNT(*) AS r FROM $T WHERE value IS NULL")" 100

echo "--- a type for flag, and a new field"
seq 50 | awk '{printf "{\"name\":\"up\",\"value\":1.0,\"flag\":true,\"is_monotonic\":true}\n"}' | put $T 0
soon "hot: flag = TRUE" "SELECT COUNT(*) AS r FROM $T WHERE flag = TRUE" 50
soon "hot: new field" "SELECT COUNT(*) AS r FROM $T WHERE is_monotonic = TRUE" 50
in_parquet $T 250
soon "Parquet: flag = TRUE" "SELECT COUNT(*) AS r FROM $T WHERE flag = TRUE" 50
expect "Parquet: new field" "$(one "SELECT COUNT(*) AS r FROM $T WHERE is_monotonic = TRUE")" 50
expect "Parquet: flag type" "$(type_of $T flag)" Boolean

echo "--- one odd record"
echo '{"name":"odd","value":"n/a"}' | put $T 0
in_parquet $T 251
soon "value stays numeric" "SELECT SUM(value) AS r FROM $T" 5150.0

echo "--- three partitions' first writes together"
seq 100 | awk '{printf "{\"v\":{\"a\":1},\"only0\":%d}\n", $1}' | put together 0
seq 100 | awk '{printf "{\"v\":%d.5,\"only1\":%d}\n", $1, $1}' | put together 1
seq 100 | awk '{printf "{\"v\":null,\"only2\":%d}\n", $1}' | put together 2
in_parquet together 300
schema=$($K/kafka-configs.sh --bootstrap-server $B --describe --entity-type topics --entity-name together 2>/dev/null | grep -o 'columnar.json_schema=[^ ]*' | head -1)
expect "stored columns" "$(cut -d= -f2 <<<"$schema" | tr ',' '\n' | tr -d '?' | sort | paste -sd,)" "only0:int64,only1:int64,only2:int64,v:float64"
expect "SUM(v)" "$(one "SELECT SUM(v) AS r FROM together")" 5100.0

expect "panics" "$(grep -c panicked "$D/log")" 0
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
