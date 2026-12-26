#!/bin/bash
# A topic deleted and created again at once keeps every record of the new one.
#
# Deleting a topic purges what the node holds for it (WAL, archives, Parquet,
# hot indexes, offsets). A client that deletes a topic and creates it again
# straight away (one JVM, RecreateTool.java) writes to the new topic a few
# milliseconds after the deletion was answered. Rounds of: delete + create +
# produce N records into each of P partitions (searchable, columnar), then
# wait for them to be archived, so the next deletion has archives to purge.
# After each round, and after a restart at the end:
#   - Kafka reads exactly the round's records, from offset 0 in each partition,
#     none of an earlier round's;
#   - search and SQL count exactly the round's records, none of earlier ones.
#
# Usage: topic_recreate.sh <binary> <label> [rounds]
# Needs: KAFKA_HOME, a JDK (java runs the single-file RecreateTool), kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}; ROUNDS=${3:-3}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
for tool in jq kcat java; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
D=tests/cluster/data/recreate-$LABEL; LOG=tests/cluster/logs/recreate-$LABEL
B=localhost:9092; T=recreated; P=${PARTITIONS:-200}; N=${RECORDS:-2000}
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
pid=
start() {
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_WAL_ROTATION_SIZE=64KB \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 120); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { [ -n "$pid" ] && kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; pid=; }
trap stop EXIT
recreate() { # marker
  java -cp "$KAFKA_HOME/libs/*" "$REPO/tests/cluster/e2e/RecreateTool.java" $B $T $P $N "$1" "columnar.enabled=true" 2>>"$LOG-tool.log"
}
# Every record Kafka serves now: "<partition> <offset> <value>".
read_all() { timeout 120 kcat -C -b $B -t $T -o beginning -e -q -f '%p %o %s\n' 2>/dev/null; }
hits() { # word
  curl -s -m 30 -X POST localhost:6092/$T/_search -H 'Content-Type: application/json' \
    -d "{\"query\":{\"match\":{\"message\":\"$1\"}},\"size\":0,\"track_total_hits\":true}" | jq -r '.hits.total.value // 0'
}
sql() { # marker -> rows of the topic whose message holds it
  curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' \
    -d "{\"query\":\"SELECT COUNT(*) AS c FROM $T WHERE CAST(_value AS VARCHAR) LIKE '%$1%'\"}" \
    | grep -o '"c":[0-9]*' | head -1 | cut -d: -f2
}
archived() { grep -o "\"topic\": \"$T\"" "$D/segment_index.json" 2>/dev/null | wc -l; }
check() { # round marker, previous marker, when
  local m=$1 prev=$2 when=$3 all
  all=$(read_all)
  expect "$when: Kafka serves every record of the new topic" "$(grep -c "$m record " <<<"$all")" "$((P * N))"
  expect "$when: and nothing else" "$(grep -vc "$m record " <<<"$all")" "0"
  expect "$when: each partition from offset 0 to $((N - 1))" \
    "$(awk '{ if (!($1 in lo) || $2 < lo[$1]) lo[$1] = $2; if ($2 > hi[$1]) hi[$1] = $2 }
            END { for (p in lo) if (lo[p] == 0 && hi[p] == '$((N - 1))') ok++; print ok + 0 }' <<<"$all")" "$P"
  local h=0
  for _ in $(seq 40); do h=$(hits "$m"); [ "$h" = $((P * N)) ] && break; sleep 3; done
  expect "$when: search finds every record of the new topic" "$h" "$((P * N))"
  [ -n "$prev" ] && expect "$when: and none of the deleted one" "$(hits "$prev")" "0"
  local s=0
  for _ in $(seq 40); do s=$(sql "$m"); [ "${s:-0}" = $((P * N)) ] && break; sleep 3; done
  expect "$when: SQL counts every record of the new topic" "${s:-0}" "$((P * N))"
  [ -n "$prev" ] && expect "$when: and none of the deleted one" "$(sql "$prev")" "0"
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"; : > "$LOG-tool.log"
start

prev=
for r in $(seq "$ROUNDS"); do
  m="zzround${r}zz"
  echo "--- round $r: delete, create, produce $((P * N)) records"
  out=$(recreate "$m")
  expect "round $r: created" "$(grep -o 'created=.*' <<<"$out")" "created=NONE"
  expect "round $r: acknowledged" "$(grep -o 'acked=.*' <<<"$out")" "acked=$((P * N))"
  check "$m" "$prev" "round $r"
  # Archived before the next deletion, so that one has archives to purge.
  for _ in $(seq 60); do [ "$(archived)" -ge $P ] && break; sleep 2; done
  prev=$m
done

echo "--- restart"
stop; start
check "$m" "" "after a restart"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
