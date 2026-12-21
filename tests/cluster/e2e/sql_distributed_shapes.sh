#!/bin/bash
# Distributed /_sql shapes reported by chronik-signal (#209–#212).
#
# On a cluster each node runs the query over the partitions it leads and the
# coordinator combines what the outermost query projects. Up to v2.23.5:
#   #209 a window function inside a subquery was computed per node: LAG
#        restarted every series once per node (3x the first points, no error);
#   #210 a topic joined to itself paired only rows on the same node;
#   #211 `SELECT name, SUM(v) / COUNT(v) ...` (the computed column not first)
#        failed to plan: "No field named __chronik_inner_1_1_0";
#   #212 a computed aggregate over no matching rows failed: "the merged result
#        has no columns to finish over".
# Now #209 and #210 are refused (DistributedQueryUnsupported) rather than
# answered wrong, #211 and #212 answer as a single node does.
#
# 3-node cluster, two 3-partition topics:
#   m:  30 series s00..s29 of 6 points (v = 0..5), point j of series i on
#       partition (i + j) % 3, so every series has points on every partition;
#   tr: 30 traces, the root span on partition i % 3, its child on (i + 1) % 3.
#
# Usage: sql_distributed_shapes.sh <binary> <label>
# Needs: kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092,localhost:9093,localhost:9094
M=shp_m_$$; TR=shp_tr_$$
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { # node query -> response
  curl -s -m 60 -X POST localhost:$((6091 + $1))/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$2" '{query:$q}')"
}
first() { jq -r 'if .rows then (.rows[0] // {} | to_entries[0].value // "no rows" | tostring) else "error: \(.error_type // "?"): \(.error // "none")" end'; }
kind() { jq -r 'if .rows then "rows" else (.error_type // "error") end'; }

echo "=== $LABEL ($BIN)"
CHRONIK_BIN=$BIN ./tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: start.sh failed"; exit 1; }
for _ in $(seq 90); do kcat -L -b $B >/dev/null 2>&1 && break; sleep 2; done
sleep 10
for t in $M $TR; do echo '{"warmup":1}' | timeout 30 kcat -P -b $B -t $t -p 0 2>/dev/null; done # auto-creates 3 partitions
sleep 5
for p in 0 1 2; do
  for i in $(seq 0 29); do for j in $(seq 0 5); do
    [ $(((i + j) % 3)) = $p ] && printf '{"name":"s%02d","v":%d,"ts":%d}\n' $i $j $((1000 + j))
  done; done | timeout 60 kcat -P -b $B -t $M -p $p -X acks=all 2>/dev/null
  for i in $(seq 0 29); do
    [ $((i % 3)) = $p ] && printf '{"trace_id":"t%02d","span_id":"r%02d","parent_span_id":"","name":"root"}\n' $i $i
    [ $(((i + 1) % 3)) = $p ] && printf '{"trace_id":"t%02d","span_id":"c%02d","parent_span_id":"r%02d","name":"child"}\n' $i $i $i
  done | timeout 60 kcat -P -b $B -t $TR -p $p -X acks=all 2>/dev/null
done
leaders=$(kcat -L -b $B -t $M 2>/dev/null | grep -o 'leader [0-9]*' | sort -u | wc -l)
expect "$M partitions lead on three nodes" "$leaders" "3"
# Wait until every record is queryable.
for _ in $(seq 60); do
  [ "$(sql 1 "SELECT COUNT(*) AS c FROM $M WHERE name IS NOT NULL" | first)" = 180 ] \
    && [ "$(sql 1 "SELECT COUNT(*) AS c FROM $TR WHERE span_id IS NOT NULL" | first)" = 60 ] && break
  sleep 2
done
expect "all records queryable" "$(sql 1 "SELECT COUNT(*) AS c FROM $M WHERE name IS NOT NULL" | first)/$(sql 1 "SELECT COUNT(*) AS c FROM $TR WHERE span_id IS NOT NULL" | first)" "180/60"

for n in 1 2 3; do
  echo "--- through node $n"
  # #209: 30 first points, or a refusal; never a per-node count.
  r=$(sql $n "SELECT COUNT(*) AS first_points FROM (SELECT LAG(v) OVER (PARTITION BY name ORDER BY ts) AS prev FROM $M WHERE name IS NOT NULL) t WHERE prev IS NULL")
  expect "#209 LAG in a subquery" "$(echo "$r" | kind)" "DistributedQueryUnsupported"
  # #210: 30 pairs, or a refusal.
  r=$(sql $n "SELECT COUNT(*) AS pairs FROM $TR c JOIN $TR p ON c.trace_id = p.trace_id AND c.parent_span_id = p.span_id")
  expect "#210 self-join" "$(echo "$r" | kind)" "DistributedQueryUnsupported"
  # #211: the mean of 0..5 by integer division, per series.
  r=$(sql $n "SELECT name, SUM(v) / COUNT(v) AS a FROM $M WHERE name IS NOT NULL GROUP BY name ORDER BY name")
  expect "#211 computed column second: rows" "$(echo "$r" | jq -r 'if .rows then (.rows | length) else .error end' 2>/dev/null)" "30"
  expect "#211 computed column second: s00" "$(echo "$r" | jq -r '.rows[0].a // .error' 2>/dev/null)" "2"
  r=$(sql $n "SELECT SUM(v) / COUNT(v) AS a, name FROM $M WHERE name IS NOT NULL GROUP BY name ORDER BY name")
  expect "#211 computed column first: s00" "$(echo "$r" | jq -r '.rows[0].a // .error' 2>/dev/null)" "2"
  # #212: no matching rows.
  r=$(sql $n "SELECT SUM(v) / COUNT(v) AS a FROM $M WHERE name = 'does-not-exist'")
  expect "#212 no rows, ungrouped: one null row" "$(echo "$r" | jq -c 'if .rows then [(.rows | length), .rows[0].a] else .error end' 2>/dev/null)" "[1,null]"
  r=$(sql $n "SELECT name, SUM(v) / COUNT(v) AS a FROM $M WHERE name = 'does-not-exist' GROUP BY name")
  expect "#212 no rows, grouped: no rows" "$(echo "$r" | jq -c 'if .rows then (.rows | length) else .error end' 2>/dev/null)" "0"
  # What still merges: a mergeable aggregate over a plain subquery.
  r=$(sql $n "SELECT COUNT(*) AS c FROM (SELECT v FROM $M WHERE v >= 3) s")
  expect "plain subquery merges" "$(echo "$r" | first)" "90"
done

panics=$(cat tests/cluster/logs/node*.log | grep -c panicked)
expect "panics" "$panics" "0"
./tests/cluster/stop.sh >/dev/null 2>&1
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
