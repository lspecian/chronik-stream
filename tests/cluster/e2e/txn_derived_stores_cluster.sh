#!/bin/bash
# /_sql and /_search show what a read_committed consumer is given, on a
# cluster, through every node, across a partition leader failover.
#
# Every replica feeds its own hot indexes (a follower from what it replicates)
# and archives its own copy, each through the same gate as the leader: a
# marker or an aborted record never goes in, a record above the last stable
# offset waits for its transaction to end.
#
#   1. Three nodes; one partition, replication 3, searchable and columnar.
#   2. A committed and an aborted transaction and plain records; a third
#      transaction left open, plain records after it: every node answers with
#      the consumer's records (the open one's and the plain ones after it not
#      yet).
#   3. The partition leader is killed; a follower takes over; the open
#      transaction commits through it: every live node answers with it.
#   4. The killed node returns and catches up; every node is stopped cleanly
#      (archiving its copy) and started again: every node still answers with
#      the consumer's records, now from the archives.
#
# Usage: txn_derived_stores_cluster.sh <binary> <label>
# Needs: KAFKA_HOME (and its JDK), kcat, jq.
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
# Small WAL segments, so the clean stop archives several.
export EXTRA_ENV="CHRONIK_WAL_ROTATION_SIZE=100KB"
source "$(dirname "$0")/../catalog/lib.sh"
VIEW_TOOL="$ROOT/tests/cluster/e2e/TxnViewTool.java"
T=txnview-cluster
# Its SQL table: `-` in a topic name is `_` (`SqlHandler::sanitize_table_name`).
TS=txnview_cluster
OUT="$DIR/data/txnview-cluster-$LABEL"
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
same() {
  local n; n=$(tr ',' '\n' <<<"$3" | grep -c .)
  if [ "$2" = "$3" ]; then echo "  ok   $1: the consumer's $n offsets"
  else
    local got extra missing
    got=$(tr ',' '\n' <<<"$2" | grep -c .)
    extra=$(comm -23 <(tr ',' '\n' <<<"$2" | sort) <(tr ',' '\n' <<<"$3" | sort) | sort -n | head -5 | paste -sd, -)
    missing=$(comm -13 <(tr ',' '\n' <<<"$2" | sort) <(tr ',' '\n' <<<"$3" | sort) | sort -n | head -5 | paste -sd, -)
    echo "  FAIL $1: $got offsets, the consumer reads $n (not the consumer's: ${extra:-none}; missing: ${missing:-none})"; fail=1
  fi
}
val() { grep "^$1=" <<<"$2" | head -1 | cut -d= -f2-; }
view_tool() { timeout 300 java -cp "$KAFKA_HOME/libs/*" "$VIEW_TOOL" "$1" "$BOOTS" "${@:2}" 2>>"$OUT/tool.err"; }
plain() {
  for i in $(seq 0 $(($2 - 1))); do printf '%s%d\t{"k":"%s%d"}\n' "$1" $i "$1" $i; done \
    | kcat -P -b "$BOOTS" -t $T -p 0 -K '\t' -X acks=all 2>>"$OUT/tool.err"
}
GATES=$(mktemp -d)
declare -A HELD
ended() { touch "$GATES/$1"; view_tool held $T "$1" "$2" "$3" "$4" "$GATES/$1" >/dev/null; rm -f "$GATES/$1" "$GATES/$1.sent"; }
open() {
  rm -f "$GATES/$1" "$GATES/$1.sent"
  view_tool held $T "$1" "$2" "$3" "$4" "$GATES/$1" >/dev/null &
  HELD[$1]=$!
  for _ in $(seq 120); do [ -e "$GATES/$1.sent" ] && return 0; sleep 0.5; done
  echo "  FAIL transaction $1 did not write its records"; fail=1
}
finish_txn() { touch "$GATES/$1"; wait "${HELD[$1]}"; rm -f "$GATES/$1" "$GATES/$1.sent"; }

api() { echo $((6091 + $1)); }
sql() { curl -s -m 60 -X POST "localhost:$(api "$1")/_sql" -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$2" '{query:$q, limit:100000}')"; }
sql_offsets() { sql "$1" "SELECT _offset FROM $TS ORDER BY _offset" | jq -r '[.rows[]?._offset] | join(",")'; }
sql_count() { sql "$1" "SELECT COUNT(*) AS c FROM $TS" | jq -r '.rows[0].c // "err"'; }
search() { curl -s -m 60 -X POST "localhost:$(api "$1")/$T/_search" -H 'Content-Type: application/json' -d "$2"; }
search_offsets() { search "$1" '{"query":{"match_all":{}},"size":10000,"sort":[{"offset":"asc"}]}' | jq -r '[.hits.hits[]?._source.offset] | join(",")'; }
search_total() { search "$1" '{"query":{"match_all":{}},"size":0,"track_total_hits":true}' | jq -r '.hits.total.value // "err"'; }
leader_of() {
  "$K/kafka-topics.sh" --bootstrap-server "$BOOTS" --describe --topic $T 2>/dev/null \
    | awk '/Partition: 0/ {for (i=1;i<=NF;i++) if ($i=="Leader:") print $(i+1)}'
}
isr_size() {
  "$K/kafka-topics.sh" --bootstrap-server "$BOOTS" --describe --topic $T 2>/dev/null \
    | awk '/Partition: 0/ {for (i=1;i<=NF;i++) if ($i=="Isr:") print split($(i+1), a, ",")}'
}

# view <what> <the consumer's records by prefix> <nodes...>: /_sql and
# /_search through each node against a read_committed consumer.
SETTLE=30; QUIET=4
view() {
  local what=$1 prefixes=$2 out want n node; shift 2
  out=$(view_tool offsets $T committed); want=$(val offsets "$out"); n=$(val count "$out")
  expect "$what: a read_committed consumer reads" "$(val read "$out")" "$prefixes"
  sleep $QUIET
  for node in "$@"; do
    for _ in $(seq $SETTLE); do
      [ "$(sql_count "$node")" = "$n" ] && [ "$(search_total "$node")" = "$n" ] && break
      sleep 1
    done
    same "$what: node $node /_sql rows" "$(sql_offsets "$node")" "$want"
    expect "$what: node $node /_sql COUNT(*)" "$(sql_count "$node")" "$n"
    same "$what: node $node /_search hits" "$(search_offsets "$node")" "$want"
    expect "$what: node $node /_search total" "$(search_total "$node")" "$n"
  done
}

echo "=== $LABEL ($CHRONIK_BIN)"
cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
trap 'for p in "${HELD[@]}"; do kill $p 2>/dev/null; done; cluster_stop; rm -rf "$GATES"' EXIT
rm -rf "$OUT"; mkdir -p "$OUT"; : > "$OUT/tool.err"
"$K/kafka-topics.sh" --bootstrap-server "$BOOTS" --create --topic $T --partitions 1 --replication-factor 3 >/dev/null 2>&1
"$K/kafka-configs.sh" --bootstrap-server "$BOOTS" --alter --entity-type topics --entity-name $T \
  --add-config searchable=true,columnar.enabled=true >/dev/null 2>&1
for _ in $(seq 30); do [ "$(isr_size)" = 3 ] && break; sleep 1; done
expect "replicas in sync" "$(isr_size)" "3"

echo "-- 2. committed, aborted and open transactions"
plain p 1
ended tx-c 10 c commit
ended tx-a 10 a abort
plain p 1
open tx-o 10 o commit
plain q 2
view "open" "c10 p2" 1 2 3

echo "-- 3. the partition leader fails; the open transaction commits through the new one"
old=$(leader_of)
echo "  partition leader: node $old; killing it"
node_kill "$old"
new=
for _ in $(seq 60); do new=$(leader_of); [ -n "$new" ] && [ "$new" != "$old" ] && [ "$new" != "-1" ] && break; sleep 1; done
[ -n "$new" ] && [ "$new" != "$old" ] && echo "  ok   new partition leader: node $new" || { echo "  FAIL no new partition leader (got '$new')"; fail=1; }
live=$(for n in 1 2 3; do [ "$n" != "$old" ] && echo $n; done | paste -sd' ')
finish_txn tx-o
plain r 2
# shellcheck disable=SC2086
view "committed after the failover" "c10 o10 p2 q2 r2" $live

echo "-- 4. the killed node returns; every node stops cleanly and starts again"
node_start "$old" >/dev/null || { echo "  FAIL node $old did not restart"; fail=1; }
for _ in $(seq 60); do [ "$(isr_size)" = 3 ] && break; sleep 1; done
expect "replicas in sync again" "$(isr_size)" "3"
view "caught up" "c10 o10 p2 q2 r2" 1 2 3
for n in 1 2 3; do p=$(node_pid $n); [ -n "$p" ] && kill -TERM "$p" 2>/dev/null; done
for n in 1 2 3; do p=$(node_pid $n); for _ in $(seq 60); do kill -0 "$p" 2>/dev/null || break; sleep 1; done; done
for n in 1 2 3; do node_start $n >/dev/null || { echo "  FAIL node $n did not start"; fail=1; }; done
wait_leader 30 >/dev/null
for _ in $(seq 60); do [ "$(isr_size)" = 3 ] && break; sleep 1; done
for n in 1 2 3; do
  a=$(find "$DIR/data/node$n" -path "*$T*" \( -name '*.tar' -o -name '*.tar.gz' \) 2>/dev/null | wc -l)
  [ "$a" -ge 1 ] && echo "  ok   node $n wrote search archives: $a" || { echo "  FAIL node $n wrote no search archive"; fail=1; }
done
view "archived, after a restart" "c10 o10 p2 q2 r2" 1 2 3

expect "panics" "$(panics)" "0"
errors=$(grep -ac " ERROR " "$DIR"/logs/node*.log | awk -F: '{s += $2} END {print s+0}')
expect "ERROR lines in the node logs" "$errors" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
