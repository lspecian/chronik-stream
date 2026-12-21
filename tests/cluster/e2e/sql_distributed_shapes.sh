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
# #211 and #212 now answer as a single node does. A query whose per-node
# results cannot be combined (#209, #210, a query over two topics) is answered
# by one node holding an in-sync copy of every partition it reads: this one,
# or a peer the query is forwarded to; refused only when no node holds them
# all. Up to v2.23.5 after #215 such queries were all refused.
#
# 3-node cluster:
#   m:  30 series s00..s29 of 6 points (v = 0..5), point j of series i on
#       partition (i + j) % 3, so every series has points on every partition;
#   tr: 30 traces, the root span on partition i % 3, its child on (i + 1) % 3;
#   f:  one partition on nodes 2 and 3 only (queried through node 1, which
#       holds none of it, so the query is forwarded);
#   r:  3 partitions at replication factor 2, so no node holds them all.
#
# Usage: sql_distributed_shapes.sh <binary> <label>
# Needs: kcat, jq, KAFKA_HOME (kafka-topics.sh).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
KAFKA_HOME=${KAFKA_HOME:?set KAFKA_HOME}
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092,localhost:9093,localhost:9094
M=shp_m_$$; TR=shp_tr_$$; FW=shp_f_$$; R=shp_r_$$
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
KT="$KAFKA_HOME/bin/kafka-topics.sh --bootstrap-server localhost:9092"
$KT --create --topic $FW --replica-assignment 2:3 >/dev/null 2>&1
$KT --create --topic $R --partitions 3 --replication-factor 2 >/dev/null 2>&1
sleep 3
for i in $(seq 0 9); do printf '{"name":"f","v":%d,"ts":%d}\n' $i $((1000 + i)); done \
  | timeout 60 kcat -P -b $B -t $FW -p 0 -X acks=all 2>/dev/null
for p in 0 1 2; do printf '{"name":"r","v":%d,"ts":1000}\n' $p | timeout 60 kcat -P -b $B -t $R -p $p -X acks=all 2>/dev/null; done
leaders=$(kcat -L -b $B -t $M 2>/dev/null | grep -o 'leader [0-9]*' | sort -u | wc -l)
expect "$M partitions lead on three nodes" "$leaders" "3"
expect "$FW lives on nodes 2 and 3" "$(kcat -L -b $B -t $FW 2>/dev/null | grep -o 'replicas: [0-9,]*' | tr -d ' ' | sed 's/,$//')" "replicas:2,3"
# Wait until every record is queryable.
for _ in $(seq 60); do
  [ "$(sql 1 "SELECT COUNT(*) AS c FROM $M WHERE name IS NOT NULL" | first)" = 180 ] \
    && [ "$(sql 1 "SELECT COUNT(*) AS c FROM $TR WHERE span_id IS NOT NULL" | first)" = 60 ] \
    && [ "$(sql 1 "SELECT COUNT(*) AS c FROM $FW WHERE name IS NOT NULL" | first)" = 10 ] && break
  sleep 2
done
# Followers read their copies of the newest records a refresh later.
sleep 3
expect "all records queryable" "$(sql 1 "SELECT COUNT(*) AS c FROM $M WHERE name IS NOT NULL" | first)/$(sql 1 "SELECT COUNT(*) AS c FROM $TR WHERE span_id IS NOT NULL" | first)" "180/60"

for n in 1 2 3; do
  echo "--- through node $n"
  # #209: one first point per series, never one per node.
  r=$(sql $n "SELECT COUNT(*) AS first_points FROM (SELECT LAG(v) OVER (PARTITION BY name ORDER BY ts) AS prev FROM $M WHERE name IS NOT NULL) t WHERE prev IS NULL")
  expect "#209 LAG in a subquery" "$(echo "$r" | first)" "30"
  r=$(sql $n "SELECT name, SUM(v - prev) AS rise FROM (SELECT name, v, LAG(v) OVER (PARTITION BY name ORDER BY ts) AS prev FROM $M WHERE name IS NOT NULL) t GROUP BY name ORDER BY name LIMIT 1")
  expect "#209 rate per series: s00 rises 5" "$(echo "$r" | jq -r '.rows[0].rise // .error' 2>/dev/null)" "5"
  # #210: every child paired with its root.
  r=$(sql $n "SELECT COUNT(*) AS pairs FROM $TR c JOIN $TR p ON c.trace_id = p.trace_id AND c.parent_span_id = p.span_id")
  expect "#210 self-join" "$(echo "$r" | first)" "30"
  # Two topics in one query.
  r=$(sql $n "SELECT (SELECT COUNT(*) FROM $M WHERE name IS NOT NULL) + (SELECT COUNT(*) FROM $TR WHERE span_id IS NOT NULL) AS total")
  expect "two topics" "$(echo "$r" | first)" "240"
  # A window over a topic only nodes 2 and 3 hold: node 1 forwards it.
  r=$(sql $n "SELECT COUNT(*) AS c FROM (SELECT LAG(v) OVER (ORDER BY ts) AS prev FROM $FW WHERE name IS NOT NULL) t WHERE prev IS NOT NULL")
  expect "window over a topic on nodes 2 and 3" "$(echo "$r" | first)" "9"
  # The holder's own refusal reaches the caller, not "no node answered".
  r=$(sql $n "SELECT COUNT(*) AS c FROM (SELECT LAG(no_such_column) OVER (ORDER BY ts) AS prev FROM $FW) t")
  expect "a forwarded query's error is the holder's" "$(echo "$r" | kind)" "QueryError"
  # No node holds every partition: refused, not answered from part of them.
  r=$(sql $n "SELECT COUNT(*) AS c FROM (SELECT LAG(v) OVER (ORDER BY ts) AS prev FROM $R WHERE name IS NOT NULL) t")
  expect "no node holds every partition" "$(echo "$r" | kind)" "DistributedQueryUnsupported"
  # ...but what merges is still answered there, from every partition's leader.
  r=$(sql $n "SELECT approx_distinct(v) AS d, last_value(v ORDER BY v) AS l FROM $R WHERE name IS NOT NULL")
  expect "#213 approx_distinct where no node holds everything" "$(echo "$r" | jq -c 'if .rows then [.rows[0].d, .rows[0].l] else .error end' 2>/dev/null)" "[3,2]"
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
  # #213: approximate aggregates and first/last values merge their states.
  r=$(sql $n "SELECT approx_distinct(name) AS d FROM $M WHERE name IS NOT NULL")
  expect "#213 approx_distinct" "$(echo "$r" | first)" "30"
  r=$(sql $n "SELECT approx_median(v) AS m, approx_percentile_cont(0.9) WITHIN GROUP (ORDER BY v) AS p FROM $M WHERE name IS NOT NULL")
  expect "#213 approx median and p90 in range" "$(echo "$r" | jq -r 'if .rows then ((.rows[0].m >= 2 and .rows[0].m <= 3) and (.rows[0].p >= 4 and .rows[0].p <= 5)) else .error end' 2>/dev/null)" "true"
  r=$(sql $n "SELECT name, last_value(v ORDER BY ts) AS l, first_value(v ORDER BY ts) AS f, COUNT(*) AS c FROM $M WHERE name IS NOT NULL GROUP BY name ORDER BY name")
  expect "#213 last/first value per series" "$(echo "$r" | jq -c 'if .rows then [(.rows | length), .rows[0].l, .rows[0].f, .rows[0].c] else .error end' 2>/dev/null)" "[30,5,0,6]"
done

panics=$(cat tests/cluster/logs/node*.log | grep -c panicked)
expect "panics" "$panics" "0"
./tests/cluster/stop.sh >/dev/null 2>&1
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
