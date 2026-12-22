#!/bin/bash
# Partition reassignment (#221): raise a topic's replication factor in place
# with the stock kafka-reassign-partitions.sh.
#
# Up to v2.23.6 AlterPartitionReassignments and ListPartitionReassignments were
# not advertised, so a topic created at RF=1 on a 3-node cluster stayed there:
# no node held all its partitions, so a query needing every row at once (here
# LAG inside a subquery) was refused with DistributedQueryUnsupported forever.
#
# 3-node cluster:
#   ra: 3 partitions at RF=1, 30 series of 6 points spread over them. Raised
#       to RF=3; the new replicas copy the history from the leaders, the LAG
#       query then answers on every node, and records produced afterwards
#       reach all three copies. Then partition 0 is moved to one replica that
#       did not lead it (lowering RF and moving leadership).
#   rc: 1 partition on node 1; node 3 is stopped and the partition is moved to
#       node 3, so the move stays in progress: --list shows node 3 adding and
#       node 1 leaving, --cancel returns the partition to node 1 alone. (The
#       3.7 tool cancels only moves with a replica leaving.)
#
# Usage: partition_reassignment.sh <binary> <label>
# Needs: kcat, jq, KAFKA_HOME (kafka-topics.sh, kafka-reassign-partitions.sh).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
KAFKA_HOME=${KAFKA_HOME:?set KAFKA_HOME}
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092,localhost:9093,localhost:9094
RA=ra_$$; RC=rc_$$
WORK=$(mktemp -d)
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { # node query -> response
  curl -s -m 60 -X POST localhost:$((6091 + $1))/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$2" '{query:$q}')"
}
first() { jq -r 'if .rows then (.rows[0] // {} | to_entries[0].value // "no rows" | tostring) else "error: \(.error_type // "?")" end'; }
KT="$KAFKA_HOME/bin/kafka-topics.sh --bootstrap-server localhost:9092"
KR="$KAFKA_HOME/bin/kafka-reassign-partitions.sh --bootstrap-server localhost:9092"
# replicas and ISR of one partition, as "replicas=1,2,3 isr=1,2,3"
placement() {
  $KT --describe --topic $1 2>/dev/null | awk -v p=$2 '$0 ~ "Partition: "p"\t" {
    for (i = 1; i <= NF; i++) { if ($i == "Replicas:" && r == "") r = $(i+1); if ($i == "Isr:") s = $(i+1) }
    print "replicas=" r " isr=" s }'
}
leader_of() { $KT --describe --topic $1 2>/dev/null | awk -v p=$2 '$0 ~ "Partition: "p"\t" { for (i = 1; i <= NF; i++) if ($i == "Leader:") print $(i+1) }'; }
LAG="SELECT COUNT(*) AS c FROM (SELECT name, LAG(v) OVER (PARTITION BY name ORDER BY ts) AS prev FROM $RA WHERE name IS NOT NULL) WHERE prev IS NULL"
cleanup() { ./tests/cluster/stop.sh >/dev/null 2>&1; rm -rf "$WORK"; }
trap cleanup EXIT

echo "=== $LABEL ($BIN)"
CHRONIK_BIN=$BIN ./tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: start.sh failed"; exit 1; }
for _ in $(seq 90); do kcat -L -b $B >/dev/null 2>&1 && break; sleep 2; done
sleep 10
$KT --create --topic $RA --partitions 3 --replication-factor 1 >/dev/null 2>&1
$KT --create --topic $RC --replica-assignment 1 >/dev/null 2>&1
sleep 3
for p in 0 1 2; do
  for i in $(seq 0 29); do for j in $(seq 0 5); do
    [ $(((i + j) % 3)) = $p ] && printf '{"name":"s%02d","v":%d,"ts":%d}\n' $i $j $((1000 + j))
  done; done | timeout 60 kcat -P -b $B -t $RA -p $p -X acks=all 2>/dev/null
done
for i in $(seq 0 9); do echo "{\"n\":$i}"; done | timeout 60 kcat -P -b $B -t $RC -p 0 -X acks=all 2>/dev/null
for _ in $(seq 60); do
  [ "$(sql 1 "SELECT COUNT(*) AS c FROM $RA WHERE name IS NOT NULL" | first)" = 180 ] && break
  sleep 2
done
expect "$RA starts at RF=1" "$(for p in 0 1 2; do placement $RA $p | cut -d' ' -f1 | tr -cd ',' | wc -c; done | sort -u)" "0"
expect "LAG over the RF=1 topic is refused" "$(sql 1 "$LAG" | first)" "error: DistributedQueryUnsupported"

# --- raise RF 1 -> 3 with kafka-reassign-partitions.sh ---------------------
plan='{"version":1,"partitions":['
for p in 0 1 2; do
  l=$(leader_of $RA $p); others=$(for n in 1 2 3; do [ $n != $l ] && printf ',%s' $n; done)
  plan="$plan$([ $p -gt 0 ] && echo ,){\"topic\":\"$RA\",\"partition\":$p,\"replicas\":[$l$others]}"
done
echo "$plan]}" > $WORK/raise.json
out=$($KR --execute --reassignment-json-file $WORK/raise.json 2>&1)
expect "--execute starts the moves" "$(echo "$out" | grep -c 'Successfully started partition reassignments')" "1"
done_all=0
for _ in $(seq 90); do
  v=$($KR --verify --preserve-throttles --reassignment-json-file $WORK/raise.json 2>&1)
  [ "$(echo "$v" | grep -c 'is completed')" = 3 ] && { done_all=1; break; }
  sleep 2
done
expect "--verify reports all three moves complete" "$done_all" "1"
[ $done_all = 1 ] || echo "$v" | sed 's/^/    /'
for p in 0 1 2; do
  expect "$RA-$p is on three in-sync replicas" "$(placement $RA $p | sed 's/,/\n/g' | wc -l)" "5"
done
# The new copies hold the history: every node answers the LAG query itself.
for n in 1 2 3; do
  got=""
  for _ in $(seq 60); do got=$(sql $n "$LAG" | first); [ "$got" = 30 ] && break; sleep 2; done
  expect "LAG answers through node $n after the raise" "$got" "30"
done
for n in 1 2 3; do
  expect "node $n counts the history" "$(sql $n "SELECT COUNT(*) AS c FROM $RA WHERE name IS NOT NULL" | first)" "180"
done
# Records produced afterwards are replicated to the new copies too.
printf '{"name":"s99","v":0,"ts":1000}\n' | timeout 30 kcat -P -b $B -t $RA -p 0 -X acks=all 2>/dev/null
expect "acks=all write after the raise" "$?" "0"
for n in 1 2 3; do
  got=""
  for _ in $(seq 30); do got=$(sql $n "$LAG" | first); [ "$got" = 31 ] && break; sleep 2; done
  expect "node $n sees the new series" "$got" "31"
done

# --- move partition 0 to one node that does not lead it -------------------
l0=$(leader_of $RA 0); to=$(( l0 % 3 + 1 ))
echo "{\"version\":1,\"partitions\":[{\"topic\":\"$RA\",\"partition\":0,\"replicas\":[$to]}]}" > $WORK/shrink.json
$KR --execute --reassignment-json-file $WORK/shrink.json >/dev/null 2>&1
for _ in $(seq 30); do [ "$(placement $RA 0)" = "replicas=$to isr=$to" ] && break; sleep 1; done
expect "$RA-0 now lives on node $to alone" "$(placement $RA 0)" "replicas=$to isr=$to"
expect "$RA-0 is led by node $to" "$(leader_of $RA 0)" "$to"
want0=$(( 60 + 1 ))
got0=$(timeout 30 kcat -C -b $B -t $RA -p 0 -o beginning -e -q 2>/dev/null | wc -l)
expect "every record of $RA-0 is read from its new leader" "$got0" "$want0"

# --- an unfinished move: listed, then cancelled ----------------------------
pkill -f "start --config $REPO/tests/cluster/node3.toml"
sleep 5
echo "{\"version\":1,\"partitions\":[{\"topic\":\"$RC\",\"partition\":0,\"replicas\":[3]}]}" > $WORK/stuck.json
$KR --execute --reassignment-json-file $WORK/stuck.json >/dev/null 2>&1
sleep 3
list=$($KR --list 2>&1)
expect "--list shows the move with node 3 adding and node 1 leaving" "$(echo "$list" | grep -c "^$RC-0: replicas: 3,1. adding: 3. removing: 1.$")" "1"
[ "$(echo "$list" | grep -c "^$RC-0: replicas: 3,1. adding: 3. removing: 1.$")" = 1 ] || echo "$list" | sed "s/^/    /"
expect "$RC-0 replicates on 3 and 1 while it lasts, led by 1" "$(placement $RC 0) leader=$(leader_of $RC 0)" "replicas=3,1 isr=1 leader=1"
[ "$(placement $RC 0)" = "replicas=3,1 isr=1" ] || $KT --describe --topic $RC 2>&1 | sed "s/^/    /"
cancel=$($KR --cancel --reassignment-json-file $WORK/stuck.json 2>&1)
sleep 2
expect "--cancel returns $RC-0 to node 1" "$(placement $RC 0)" "replicas=1 isr=1"
[ "$(placement $RC 0)" = "replicas=1 isr=1" ] || echo "$cancel" | grep -v WARN | sed "s/^/    /"
expect "nothing is moving after the cancel" "$($KR --list 2>&1 | grep -c "$RC-0")" "0"
expect "$RC keeps its records" "$(timeout 30 kcat -C -b localhost:9092 -t $RC -p 0 -o beginning -e -q 2>/dev/null | wc -l)" "10"

[ $fail = 0 ] && echo "PASS: $LABEL" || echo "FAIL: $LABEL"
exit $fail
