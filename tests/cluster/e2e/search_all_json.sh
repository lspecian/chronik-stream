#!/bin/bash
# `match` on `_all` finds a word in any field of a JSON record, decoded, and
# not in its keys; `value` reads the same decoded text (#297).
#
# Up to v2.23.11 `_all` searched the JSON field at its empty path, where
# nothing is indexed, so it found a JSON record only through the `value` text
# field. That field held the raw JSON text: a word right after an escape was
# missed (`"one\nquokkafin"` is the token `nquokkafin`; every line start of a
# stack trace), and a key matched. With `searchable.value.index=false` `_all`
# found nothing at all.
#
# The value text is off unless a topic sets it (#274; on up to v2.23.11):
# a topic that sets nothing finds JSON records by field and `_all`, not by
# `value`.
#
# One node, three searchable topics of one partition, value index on, off and
# not set, the issue's three records each. Every query is counted (size 0, exact
# total) and paged (size 10), while the records are in the hot index, once
# they are archived, and after a restart with the hot index off.
#
# Usage: search_all_json.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
command -v kcat >/dev/null || { echo "SKIP: kcat not installed"; exit 77; }
D=tests/cluster/data/all-json-$LABEL; LOG=tests/cluster/logs/all-json-$LABEL
B=localhost:9092; ON=alljson-on; OFF=alljson-off; DEF=alljson-default
fail=0
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
pid=
start() {
  env CHRONIK_ADVERTISED_ADDR=localhost "$@" "$BIN" start --data-dir "$D/data" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  return 1
}
stop() { [ -n "$pid" ] && { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }; pid=; }
trap stop EXIT
start || { echo "FAIL: server did not start"; exit 1; }

for t in $ON $OFF $DEF; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 1 --replication-factor 1 >/dev/null 2>&1
done
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $ON --add-config searchable=true,searchable.value.index=true >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $OFF --add-config searchable=true,searchable.value.index=false >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $DEF --add-config searchable=true >/dev/null 2>&1
sleep 3
for t in $ON $OFF $DEF; do
  printf '%s\n' \
    '{"msg": "plain words here", "attrs": {"note": "zebracorn seen"}}' \
    '{"msg": "line one\nquokkafin second line", "attrs": {}}' \
    '{"msg": "nothing", "attrs": {"narwhalex": 1}}' \
    | kcat -P -b $B -t $t -X acks=all 2>/dev/null
done

count() { curl -s -m 30 -X POST "localhost:6092/$1/_search" -H 'Content-Type: application/json' \
  -d "{\"query\":$2,\"size\":0,\"track_total_hits\":true}" | grep -o '"total":{"value":[0-9]*' | grep -o '[0-9]*$'; }
page() { curl -s -m 30 -X POST "localhost:6092/$1/_search" -H 'Content-Type: application/json' \
  -d "{\"query\":$2,\"size\":10}" | grep -o '"_id":' | wc -l; }

# topic | query | expected
cases() {
cat <<EOF
$ON|{"match":{"attrs.note":"zebracorn"}}|1
$ON|{"match":{"_all":"zebracorn"}}|1
$ON|{"bool":{"filter":[{"match":{"_all":"zebracorn"}}]}}|1
$ON|{"match":{"msg":"quokkafin"}}|1
$ON|{"match":{"_all":"quokkafin"}}|1
$ON|{"match":{"value":"quokkafin"}}|1
$ON|{"match":{"_all":"narwhalex"}}|0
$ON|{"match":{"value":"narwhalex"}}|0
$ON|{"match":{"_all":{"query":"zebracorn quokkafin","operator":"and"}}}|0
$ON|{"match":{"_all":"zebracorn quokkafin"}}|2
$OFF|{"match":{"attrs.note":"zebracorn"}}|1
$OFF|{"match":{"_all":"zebracorn"}}|1
$OFF|{"bool":{"filter":[{"match":{"_all":"zebracorn"}}]}}|1
$OFF|{"match":{"msg":"quokkafin"}}|1
$OFF|{"match":{"_all":"quokkafin"}}|1
$OFF|{"match":{"_all":"narwhalex"}}|0
$OFF|{"match":{"_all":{"query":"line plain","operator":"and"}}}|0
$OFF|{"match":{"_all":"plain nothing"}}|2
$DEF|{"match":{"msg":"quokkafin"}}|1
$DEF|{"match":{"_all":"quokkafin"}}|1
$DEF|{"match":{"value":"quokkafin"}}|0
$DEF|{"match":{"_all":"zebracorn"}}|1
EOF
}
round() {
  echo "--- $1"
  while IFS='|' read -r t q want; do
    expect "$1: $t $q count" "$(count "$t" "$q")" "$want"
    expect "$1: $t $q page" "$(page "$t" "$q")" "$want"
  done < <(cases)
}

for _ in $(seq 30); do [ "$(count $OFF '{"match_all":{}}')" = 3 ] && [ "$(count $ON '{"match_all":{}}')" = 3 ] && [ "$(count $DEF '{"match_all":{}}')" = 3 ] && break; sleep 1; done
round "hot"

archives() { find "$D/data" -path "*alljson*" \( -name '*.tar' -o -name '*.tar.gz' \) 2>/dev/null | wc -l; }
for _ in $(seq 90); do [ "$(archives)" -ge 3 ] && break; sleep 2; done
expect "all three topics archived" "$([ "$(archives)" -ge 3 ] && echo yes || echo no)" yes
sleep 5
round "archived, hot index on"

stop
start CHRONIK_HOT_TEXT_ENABLED=false || { echo "FAIL: server did not restart"; exit 1; }
for _ in $(seq 30); do [ "$(count $ON '{"match_all":{}}')" = 3 ] && break; sleep 1; done
round "restarted, hot index off"
expect "no panics" "$(grep -c panicked "$LOG-server.log")" 0

[ $fail = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
