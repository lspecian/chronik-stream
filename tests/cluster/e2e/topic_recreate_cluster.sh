#!/bin/bash
# On a cluster, a topic deleted and created again at once keeps every record
# of the new one, on every replica.
#
# Every node purges a deleted topic's data on its own when the catalog applies
# the deletion, and the topic created again under the name is served on every
# node as soon as its creation is applied: leaders write it, followers copy
# it. Rounds of (RecreateTool.java, one JVM): delete + create (replication
# factor 3) + produce N records into each of P partitions, then wait for them
# to be archived, so the next deletion has archives to purge. After each round:
#   - Kafka reads exactly the round's records, from offset 0 in each partition,
#     none of an earlier round's;
#   - every node's copy of every partition starts at 0 and ends at N
#     (`/_stats/topics/<topic>` on each node).
#
# Usage: topic_recreate_cluster.sh <binary> <label> [rounds]
# Needs: KAFKA_HOME, a JDK (java runs the single-file RecreateTool), kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}; ROUNDS=${3:-3}
: "${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
for tool in jq kcat java; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
B=localhost:9092; T=recreated; P=${PARTITIONS:-120}; N=${RECORDS:-2000}
LOG=tests/cluster/logs/recreate-cluster-$LABEL
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
cleanup() { ./tests/cluster/stop.sh >/dev/null 2>&1; }
trap cleanup EXIT
recreate() { # marker
  java -cp "$KAFKA_HOME/libs/*" "$REPO/tests/cluster/e2e/RecreateTool.java" $B $T $P $N "$1" "" 3 2>>"$LOG-tool.log"
}
read_all() { timeout 180 kcat -C -b $B -t $T -o beginning -e -q -f '%p %o %s\n' 2>/dev/null; }
# Partitions node $1 holds from offset 0 to N, by its own account.
whole_copies() {
  curl -s -m 30 localhost:$((6091 + $1))/_stats/topics/$T \
    | jq --argjson n "$N" '[.topic.partitions[]? | select(.log_start_offset == 0 and .high_watermark == $n)] | length' 2>/dev/null
}
archived() { # node: catalogue entries of the topic
  grep -o "\"topic\": \"$T\"" tests/cluster/data/node$1/segment_index.json 2>/dev/null | wc -l
}
check() { # marker, when
  local m=$1 when=$2 all
  all=$(read_all)
  expect "$when: Kafka serves every record of the new topic" "$(grep -c "$m record " <<<"$all")" "$((P * N))"
  expect "$when: and nothing else" "$(grep -vc "$m record " <<<"$all")" "0"
  expect "$when: each partition from offset 0 to $((N - 1))" \
    "$(awk '{ if (!($1 in lo) || $2 < lo[$1]) lo[$1] = $2; if ($2 > hi[$1]) hi[$1] = $2 }
            END { for (p in lo) if (lo[p] == 0 && hi[p] == '$((N - 1))') ok++; print ok + 0 }' <<<"$all")" "$P"
  for node in 1 2 3; do
    local w=0
    for _ in $(seq 30); do w=$(whole_copies $node); [ "${w:-0}" = "$P" ] && break; sleep 3; done
    expect "$when: node $node holds every partition from 0 to $N" "${w:-0}" "$P"
  done
}

echo "=== $LABEL ($BIN)"
mkdir -p "$(dirname "$LOG")"; : > "$LOG-tool.log"
CHRONIK_BIN=$BIN CHRONIK_WAL_ROTATION_SIZE=64KB CHRONIK_STORAGE_STATS_INTERVAL_SECS=3 \
  ./tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: start.sh failed"; exit 1; }
for _ in $(seq 90); do kcat -L -b $B >/dev/null 2>&1 && break; sleep 2; done
sleep 10

for r in $(seq "$ROUNDS"); do
  m="zzround${r}zz"
  echo "--- round $r: delete, create, produce $((P * N)) records"
  out=$(recreate "$m")
  expect "round $r: created" "$(grep -o 'created=.*' <<<"$out")" "created=NONE"
  expect "round $r: acknowledged" "$(grep -o 'acked=.*' <<<"$out")" "acked=$((P * N))"
  check "$m" "round $r"
  # Archived on every node before the next deletion, so each has archives to purge.
  for node in 1 2 3; do
    for _ in $(seq 60); do [ "$(archived $node)" -ge $P ] && break; sleep 2; done
  done
done

[ $fail = 0 ] && echo "RESULT $LABEL: PASS" || { echo "RESULT $LABEL: FAIL"; exit 1; }
