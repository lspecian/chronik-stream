#!/bin/bash
# /_sql ORDER BY (#253): keys after an all-NULL one still count, and computed
# keys (log2, comparisons) or a key the WHERE makes constant can be sorted by.
#
# One node, one topic over 3 partitions, checked from the hot buffer, from
# Parquet, and with rows in both. Up to v2.23.9 the first query came back in
# the wrong order and the others were refused ("SanityCheckPlan").
#
# Usage: sql_order_by.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sql-order.XXXXXX")
B=localhost:9092; T=logs; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
# The rows as arrays of their values, or the error.
rows() { sql "$1" | jq -c 'if .rows then [.rows[] | del(.p1) | [.[]]] else (.message // .error | tostring | .[0:110]) end'; }

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 RUST_LOG=info \
  "$BIN" start > "$D/log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 2
# span s00..s29 over 3 partitions; body is '' for every third one; d is 1..30.
produce() {
  for p in 0 1 2; do
    seq "$1" "$2" | awk -v p=$p '$1 % 3 == p {printf "{\"body\":\"%s\",\"span\":\"s%02d\",\"d\":%d.5,\"status\":\"%s\"}\n", ($1 % 2 ? "" : "b" $1), $1, $1, ($1 % 5 ? "OK" : "ERROR")}' |
      kcat -P -b $B -t $T -p $p -X acks=all 2>/dev/null
  done
}
count() { for _ in $(seq "$3"); do [ "$(rows "SELECT COUNT(*) AS n FROM $1")" = "[[$2]]" ] && break; sleep 1; done; expect "records in $1" "$(rows "SELECT COUNT(*) AS n FROM $1")" "[[$2]]"; }
check() {
  expect "$1: key after an all-NULL one" "$(rows "SELECT r FROM (VALUES ('/a'),('/b'),('/c')) t(r) GROUP BY r ORDER BY TRY_CAST(r AS DOUBLE) DESC, r DESC")" '[["/c"],["/b"],["/a"]]'
  expect "$1: the same over the topic" "$(rows "SELECT span FROM $T WHERE d < 5 GROUP BY span ORDER BY TRY_CAST(span AS DOUBLE), span DESC")" '[["s04"],["s03"],["s02"],["s01"],["s00"]]'
  expect "$1: log2" "$(rows "SELECT span FROM $T ORDER BY log2(greatest(d, 1)), span LIMIT 3")" '[["s00"],["s01"],["s02"]]'
  expect "$1: ln, descending" "$(rows "SELECT span FROM $T WHERE d < 30 ORDER BY ln(d) DESC, span LIMIT 3")" '[["s29"],["s28"],["s27"]]'
  expect "$1: sqrt" "$(rows "SELECT span FROM $T ORDER BY sqrt(d), span LIMIT 2")" '[["s00"],["s01"]]'
  expect "$1: comparison in a CASE" "$(rows "SELECT span FROM $T WHERE d < 30 ORDER BY CASE WHEN length(body) > 2 THEN 'a' ELSE 'b' END, span LIMIT 3")" '[["s10"],["s12"],["s14"]]'
  expect "$1: comparison alone" "$(rows "SELECT status FROM $T ORDER BY strpos(status,'ERROR') > 0 DESC LIMIT 2")" '[["ERROR"],["ERROR"]]'
  expect "$1: key the WHERE makes constant" "$(rows "SELECT body AS p1, span FROM $T WHERE body = '' AND _timestamp >= to_timestamp_micros(0) ORDER BY p1, span LIMIT 3")" '[["s01"],["s03"],["s05"]]'
  expect "$1: the same, descending" "$(rows "SELECT body AS p1, span FROM $T WHERE body = '' AND d < 30 ORDER BY p1, span DESC LIMIT 3")" '[["s29"],["s27"],["s25"]]'
}
produce 0 29; count $T 30 20
echo "--- hot"; check hot
count ${T}_cold 30 180
echo "--- Parquet"; check Parquet
produce 30 59; count $T 60 20
echo "--- both"; check both
expect "panics" "$(grep -c panicked "$D/log")" 0
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
