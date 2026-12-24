#!/bin/bash
# SQL result cache: repeated aggregates answered from per-segment parts must be
# exactly what the engine answers without the cache.
#
# On the 3-node local cluster (the coordinator merges peers, and each node
# answers from its own cache), a columnar topic gets two waves of records with a
# pause between them, small WAL segments so each wave becomes many Parquet
# segments. Each query shape is asked three times (the cache admits a query on
# its second use), then again until the cache serves it (with many parts
# missing they are computed behind the request, #256), and every answer is
# compared with the same query made volatile by `random() >= 0`, which the
# cache refuses, so the engine answers it
# directly. Shapes: COUNT, GROUP BY with SUM/MIN/MAX/AVG, HAVING + ORDER BY +
# LIMIT, scalar AVG over floats, the cold table with a filter, a sliding
# `now() - INTERVAL` window, a fixed window starting between the waves (first
# wave's segments outside, second's inside, the edge straddling), and BETWEEN.
# After the second wave every shape is compared again (cached parts of the old
# segments plus new segments and the hot buffer), and the cache must have
# served parts (`chronik_sql_result_cache_hits_total` rises).
#
# Usage: sql_result_cache.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092; T=cache-test; V=cache_test
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 120 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
# Rows, order-insensitive unless the query orders them, floats to 6 places.
canon() { jq -S -c 'if .rows then [.rows[] | with_entries(.value |= (if type == "number" then ((. * 1000000 | round) / 1000000) else . end))] else {error: .error} end'; }
canon_sorted() { canon | jq -c 'if type == "array" then sort_by(tostring) else . end'; }
hits() { local s=0 v; for p in 13001 13002 13003; do
  v=$(curl -s -m 5 localhost:$p/metrics 2>/dev/null | awk '$1 == "chronik_sql_result_cache_hits_total" { print $2 }')
  s=$((s + ${v:-0})); done; echo $s; }
records() { # from n
  awk -v from="$1" -v n="$2" 'BEGIN { split("info warn error debug", lv, " "); for (o = from; o < from + n; o++)
    printf "k%d\t{\"level\":\"%s\",\"service\":\"svc-%d\",\"latency\":%d,\"score\":%.3f}\n", o, lv[o % 4 + 1], o % 7, (o * 37) % 1000, (o % 113) / 7.0 }'
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
export CHRONIK_WAL_ROTATION_SIZE=100KB
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1' EXIT
sleep 5
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 --replication-factor 3 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3

wait_cold() { # expected
  for _ in $(seq 90); do
    c=$(sql "SELECT COUNT(*) AS c FROM ${V}_cold" | jq -r '.rows[0].c // 0')
    [ "$c" -ge "$1" ] && return 0; sleep 2
  done; return 1
}

records 0 30000 | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
wait_cold 25000 || bad "first wave reached Parquet (cold rows: $c)"
sleep 3
MID=$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)
sleep 3
END_WAVES=$(date -u -d '+1 hour' +%Y-%m-%dT%H:%M:%SZ)

# query | reference (the same, made volatile) | ordered?
shapes() {
cat <<EOF
SELECT COUNT(*) AS c FROM $V|SELECT COUNT(*) AS c FROM $V WHERE random() >= 0|n
SELECT level, COUNT(*) AS c FROM $V GROUP BY level|SELECT level, COUNT(*) AS c FROM $V WHERE random() >= 0 GROUP BY level|n
SELECT service, SUM(latency) AS s, MIN(latency) AS mn, MAX(latency) AS mx, AVG(latency) AS a FROM $V GROUP BY service ORDER BY service|SELECT service, SUM(latency) AS s, MIN(latency) AS mn, MAX(latency) AS mx, AVG(latency) AS a FROM $V WHERE random() >= 0 GROUP BY service ORDER BY service|y
SELECT level, COUNT(*) AS c FROM $V GROUP BY level HAVING COUNT(*) > 100 ORDER BY c DESC, level LIMIT 2|SELECT level, COUNT(*) AS c FROM $V WHERE random() >= 0 GROUP BY level HAVING COUNT(*) > 100 ORDER BY c DESC, level LIMIT 2|y
SELECT AVG(score) AS a, SUM(score) AS s, COUNT(*) AS c FROM $V|SELECT AVG(score) AS a, SUM(score) AS s, COUNT(*) AS c FROM $V WHERE random() >= 0|n
SELECT COUNT(*) AS c, MAX(latency) AS mx FROM ${V}_cold WHERE level = 'error'|SELECT COUNT(*) AS c, MAX(latency) AS mx FROM ${V}_cold WHERE level = 'error' AND random() >= 0|n
SELECT _partition, COUNT(*) AS c FROM $V GROUP BY _partition ORDER BY _partition|SELECT _partition, COUNT(*) AS c FROM $V WHERE random() >= 0 GROUP BY _partition ORDER BY _partition|y
SELECT level, COUNT(*) AS c FROM $V WHERE _timestamp >= now() - INTERVAL '1 hour' GROUP BY level|SELECT level, COUNT(*) AS c FROM $V WHERE _timestamp >= now() - INTERVAL '1 hour' AND random() >= 0 GROUP BY level|n
SELECT level, COUNT(*) AS c, SUM(latency) AS s FROM $V WHERE _timestamp >= TIMESTAMP '$MID' GROUP BY level|SELECT level, COUNT(*) AS c, SUM(latency) AS s FROM $V WHERE _timestamp >= TIMESTAMP '$MID' AND random() >= 0 GROUP BY level|n
SELECT COUNT(*) AS c FROM $V WHERE _timestamp BETWEEN TIMESTAMP '$MID' AND TIMESTAMP '$END_WAVES' AND level <> 'debug'|SELECT COUNT(*) AS c FROM $V WHERE _timestamp BETWEEN TIMESTAMP '$MID' AND TIMESTAMP '$END_WAVES' AND level <> 'debug' AND random() >= 0|n
EOF
}

compare_all() { # phase
  local q r o got want n=0 h i
  while IFS='|' read -r q r o; do
    n=$((n + 1))
    want=$(sql "$r")
    h=$(hits)
    # Three asks, then until one is served from the cache (5 s at most: a
    # shape whose window holds no whole segment never is).
    for i in $(seq 13); do
      [ "$i" -gt 3 ] && { [ "$(hits)" -gt "$h" ] && break; sleep 0.5; }
      got=$(sql "$q")
      if [ "$o" = y ]; then a=$(canon <<<"$got"); b=$(canon <<<"$want")
      else a=$(canon_sorted <<<"$got"); b=$(canon_sorted <<<"$want"); fi
      if [ "$a" != "$b" ] || grep -q '^{"error"' <<<"$a"; then
        bad "$1 shape $n ask $i: got $a want $b ($q)"; break
      fi
    done
    [ "$a" = "$b" ] && ok "$1 shape $n x$i = engine, $([ "$(hits)" -gt "$h" ] && echo "served from the cache" || echo "not from the cache") ($(head -c 80 <<<"$a"))"
  done < <(shapes)
}

h0=$(hits)
compare_all "wave 1"
h1=$(hits)
[ "$h1" -gt "$h0" ] && ok "cache served parts after wave 1 (hits $h0 -> $h1)" || bad "cache served nothing after wave 1 (hits $h0 -> $h1)"

records 30000 30000 | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
wait_cold 55000 || bad "second wave reached Parquet (cold rows: $c)"
sleep 3
compare_all "wave 2"
h2=$(hits)
[ "$h2" -gt "$h1" ] && ok "cache served parts after wave 2 (hits $h1 -> $h2)" || bad "cache served nothing after wave 2 (hits $h1 -> $h2)"

total=$(sql "SELECT COUNT(*) AS c FROM $V" | jq -r '.rows[0].c')
[ "$total" = 60000 ] && ok "every record counted once: $total" || bad "total $total, want 60000"

[ $fail = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
