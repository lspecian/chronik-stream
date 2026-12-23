#!/bin/bash
# Oldest-first over the newest records costs about what newest-first does
# (#252), and a range on a JSON array of numbers matches any of its values.
#
# One node, 3,000,000 records in one partition, then a window over the newest
# few thousand, sorted by timestamp both ways, while hot and once archived.
# Up to v2.23.9 the ascending search opened its query on every block older
# than the window and searched from there to the segment's end: seconds.
#
# Usage: search_sort_recent.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sort-recent.XXXXXX")
B=localhost:9092; T=logs; N=3000000; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
search() { curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' -d "$1"; }
start() {
  CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 RUST_LOG=info "$@" \
    "$BIN" start >> "$D/log" 2>&1 &
  PID=$!
  for _ in $(seq 90); do curl -sf -m 2 localhost:6092/health >/dev/null && return; sleep 1; done
  echo "FAIL: server did not start"; exit 1
}

echo "=== $LABEL ($BIN)"
start env
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --config retention.ms=-1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config searchable=true >/dev/null 2>&1
sleep 2
seq 0 $((N - 1)) | awk '{printf "{\"n\":%d,\"codes\":[200,%d]}\n", $1, ($1 % 1000000 ? 204 : 503)}' |
  kcat -P -b $B -t $T -p 0 -X acks=all 2>/dev/null

# The newest record's time, and a window ending there that starts at record N-2000.
stamp() { search "{\"query\":{\"range\":{\"offset\":{\"gte\":$1,\"lte\":$1}}},\"size\":1,\"sort\":[{\"timestamp\":\"asc\"}]}" | jq -r '.hits.hits[0].sort[0] // empty'; }
# Best of 5, in ms: the test is of the work done, not of the machine's noise.
best() { for _ in 1 2 3 4 5; do curl -s -m 60 -o /dev/null -w '%{time_total}\n' -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' -d "$1"; done | sort -n | head -1 | awk '{printf "%d", $1 * 1000}'; }
check() {
  local lo hi q asc desc first
  hi=$(stamp $((N - 1))); lo=$(stamp $((N - 2000)))
  q="\"query\":{\"bool\":{\"filter\":[{\"range\":{\"timestamp\":{\"gte\":${lo:-0},\"lte\":${hi:-0}}}}]}},\"size\":101"
  # (several records share a millisecond: the window opens at the first of them)
  first=$(search "{$q,\"sort\":[{\"timestamp\":\"asc\"},{\"offset\":\"asc\"}]}" | jq -c '[.hits.hits[].sort] | [length, (.[0][0]), (. == sort), (.[0][1] <= '$((N - 2000))')]')
  expect "$1: the window's oldest 101, in order" "$first" "[101,${lo:-0},true,true]"
  asc=$(best "{$q,\"sort\":[{\"timestamp\":\"asc\"}]}"); desc=$(best "{$q,\"sort\":[{\"timestamp\":\"desc\"}]}")
  echo "  $1: oldest first ${asc} ms, newest first ${desc} ms"
  expect "$1: oldest first within 15 ms of newest first" "$([ "$asc" -le $((desc + 15)) ] && echo yes || echo no)" yes
}
for _ in $(seq 120); do [ -n "$(stamp $((N - 1)))" ] && break; sleep 1; done
echo "--- newest records hot"; check hot
# Archived: nothing left that the hot index alone holds; then without it.
echo "--- archives alone"
sleep 45
kill $PID; wait $PID 2>/dev/null
start env CHRONIK_HOT_TEXT_ENABLED=false CHRONIK_SEARCH_COVERAGE_INTERVAL_SECS=5
for _ in $(seq 60); do [ -n "$(stamp $((N - 1)))" ] && break; sleep 3; done
expect "newest record archived" "$([ -n "$(stamp $((N - 1)))" ] && echo yes || echo no)" yes
check archived
expect "array range matches a later value" "$(search '{"query":{"range":{"codes":{"gte":500,"lte":599}}},"size":10,"track_total_hits":true}' | jq -c '[.hits.hits[]._id] | sort')" '["0-0","0-1000000","0-2000000"]'
expect "panics" "$(grep -c panicked "$D/log")" 0
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
