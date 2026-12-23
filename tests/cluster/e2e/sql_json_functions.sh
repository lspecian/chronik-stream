#!/bin/bash
# /_sql reads fields inside a JSON text column (#244) and returns lists as
# JSON arrays (#240), from the hot buffer and from Parquet.
#
# One node, one topic whose `attributes` is an object, so it is projected as
# its JSON text. Up to v2.23.8 json_extract on it failed ("Expected binary
# array, got Utf8View"), and a list came back as the string "[502]".
#
# Usage: sql_json_functions.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sql-json.XXXXXX")
B=localhost:9092; T=metrics; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
rows() { sql "$1" | jq -c '.rows // (.message // .error | tostring | .[0:110])'; }

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 RUST_LOG=info \
  "$BIN" start > "$D/log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 2
seq 0 99 | awk '{printf "{\"body\":\"code=%d\",\"attributes\":{\"cpu\":\"c%d\",\"http.method\":\"%s\",\"load\":%d.5}}\n", 500 + $1 % 2, $1 % 4, ($1 % 2 ? "GET" : "PUT"), $1}' |
  kcat -P -b $B -t $T -X acks=all 2>/dev/null
check() {
  expect "$1: attributes is text" "$(rows "SELECT arrow_typeof(attributes) LIKE 'Utf8%' AS t FROM $T LIMIT 1")" '[{"t":true}]'
  expect "$1: json_extract" "$(rows "SELECT json_extract(attributes, '\$.cpu') AS x FROM $T WHERE _offset = 1")" '[{"x":"\"c1\""}]'
  expect "$1: filter on a nested field" "$(rows "SELECT COUNT(*) AS n FROM $T WHERE json_extract_string(attributes, '\$.cpu') = 'c3'")" '[{"n":25}]'
  expect "$1: group by a dotted key" \
    "$(rows "SELECT json_extract_string(attributes, '\$[\"http.method\"]') AS m, SUM(json_extract_float(attributes, '\$.load')) AS l FROM $T GROUP BY m ORDER BY m" | jq -c 'map([.m,.l])' 2>/dev/null)" \
    '[["GET",2525.0],["PUT",2475.0]]'
  expect "$1: regexp_match is a list" "$(rows "SELECT regexp_match(body, 'code=(\d+)') AS m FROM $T WHERE _offset = 1")" '[{"m":["501"]}]'
  expect "$1: regexp_matches" "$(rows "SELECT regexp_matches(body, '\d') AS m FROM $T WHERE _offset = 1")" '[{"m":["5","0","1"]}]'
}
for _ in $(seq 20); do [ "$(rows "SELECT COUNT(attributes) AS n FROM $T")" = '[{"n":100}]' ] && break; sleep 0.5; done
echo "--- hot"; check hot
for _ in $(seq 90); do [ "$(rows "SELECT COUNT(*) AS n FROM ${T}_cold")" = '[{"n":100}]' ] && break; sleep 2; done
echo "--- Parquet"
expect "records in Parquet" "$(rows "SELECT COUNT(*) AS n FROM ${T}_cold")" '[{"n":100}]'
check Parquet
expect "panics" "$(grep -c panicked "$D/log")" 0
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
