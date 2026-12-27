#!/bin/bash
# The second run of an aggregate is no slower than the first: the SQL result
# cache is filled off the request path (#256).
#
# The cache admits a query on its second use and keeps one part per Parquet
# segment. It computed those parts while answering that second request: one
# small query per segment, several times the cost of the one scan the first
# request ran. A dashboard's second refresh, or the second visitor after a
# restart, got the slowest answer (0.39 s, 2.85 s, 0.20 s).
#
# One node, no Parquet merging, a columnar topic of 48 partitions filled in
# three waves: each indexing run writes one Parquet file per partition, so the
# topic is 144 files or more. Three aggregate shapes (one of them the report's
# sliding 24 h window), each
# asked three times in a row and timed: the second asks together may take at
# most three times the first asks together. Every answer must be the engine's
# (the same query made volatile, which the cache refuses), and within 60 s a
# repeat must be served from the cache and be fast.
#
# Mode "few" (#298): the same with a topic of a few large Parquet files (six
# partitions, files merged), so a request has at most a handful of parts to
# compute; up to v2.23.11 a request computed up to eight itself, and a
# regexp count's second ask took 10 times its first. Its shapes add that
# regexp count.
#
# Usage: sql_cache_fill_off_request.sh <binary> <label> [few]
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}; MODE=${3:-many}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
for tool in jq kcat; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
D=tests/cluster/data/cache-fill-$LABEL; LOG=tests/cluster/logs/cache-fill-$LABEL
B=localhost:9092; T=fill-test; V=fill_test; PARTS=48; WAVE=100000; WAVES=3
MERGE="CHRONIK_COLUMNAR_MERGE=false"
if [ "$MODE" = few ]; then
  PARTS=6; WAVE=600000; WAVES=4
  MERGE="CHRONIK_COLUMNAR_MERGE=true CHRONIK_COLUMNAR_MERGE_DELAY_SECS=5 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=10 CHRONIK_COLUMNAR_MERGE_GRACE_SECS=1"
fi
N=$((WAVE * WAVES))
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
echo "=== $LABEL ($BIN) mode $MODE"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_WAL_ROTATION_SIZE=100KB $MERGE \
  "$BIN" start --data-dir "$D/data" > "$LOG-server.log" 2>&1 &
pid=$!
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
trap stop EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions $PARTS --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3

# "<seconds> <canonical rows>" of one ask.
ask() {
  local t
  t=$(curl -s -m 120 -o "$D/answer.json" -w '%{time_total}' -X POST localhost:6092/_sql -H 'Content-Type: application/json' \
    -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')")
  # Keys sorted first (-S), rows sorted after: a row's text depends on its key order.
  echo "$t $(jq -S -c 'if .rows then [.rows[] | with_entries(.value |= (if type == "number" then ((. * 1000000 | round) / 1000000) else . end))] else {error: .error} end' "$D/answer.json" \
    | jq -c 'if type == "array" then sort_by(tostring) else . end')"
}
metric() { curl -s -m 5 localhost:13092/metrics 2>/dev/null | awk -v m="$1" '$1 == m { print $2 + 0; f = 1 } END { if (!f) print 0 }'; }

# Each wave is in Parquet before the next starts: one file per partition and wave.
for w in $(seq $WAVES); do
  awk -v from=$(((w - 1) * WAVE)) -v n=$WAVE 'BEGIN { split("info warn error debug", lv, " "); for (o = from; o < from + n; o++)
    printf "k%d\t{\"level\":\"%s\",\"service\":\"svc-%d\",\"latency\":%d,\"msg\":\"request %d from host-%d took %d ms with status %s\"}\n", o, lv[o % 4 + 1], o % 7, (o * 37) % 1000, o, o % 97, (o * 37) % 1000, (o % 13 == 0 ? "timeout" : "ok") }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
  for _ in $(seq 120); do
    c=$(ask "SELECT COUNT(*) AS c FROM ${V}_cold WHERE random() >= 0" | jq -R -r 'split(" ")[1] | fromjson | .[0].c // 0' 2>/dev/null)
    [ "${c:-0}" -ge $((w * WAVE)) ] && break; sleep 2
  done
done
[ "${c:-0}" = $N ] && ok "all $N records are in Parquet" || bad "$c of $N records are in Parquet"
files=$(find "$D/data" -name '*.parquet' | wc -l)
if [ "$MODE" = few ]; then
  for _ in $(seq 90); do files=$(find "$D/data" -name '*.parquet' | wc -l); [ "$files" -le 8 ] && break; sleep 2; done
  echo "  $c of $N records in $files Parquet files"
  [ "$files" -le 8 ] && ok "few Parquet files ($files)" || bad "$files Parquet files, want at most 8"
else
  echo "  $c of $N records in $files Parquet files"
  [ "$files" -ge 100 ] && ok "enough Parquet files to mean something" || bad "only $files Parquet files"
fi
sleep 5

shapes() {
cat <<EOF
SELECT service, COUNT(*) AS n, AVG(latency) AS a FROM ${V}_cold WHERE _timestamp > now() - INTERVAL '24 hours' GROUP BY service|SELECT service, COUNT(*) AS n, AVG(latency) AS a FROM ${V}_cold WHERE _timestamp > now() - INTERVAL '24 hours' AND random() >= 0 GROUP BY service
SELECT level, COUNT(*) AS n FROM ${V}_cold GROUP BY level|SELECT level, COUNT(*) AS n FROM ${V}_cold WHERE random() >= 0 GROUP BY level
SELECT COUNT(*) AS c, MAX(latency) AS mx FROM ${V}_cold|SELECT COUNT(*) AS c, MAX(latency) AS mx FROM ${V}_cold WHERE random() >= 0
EOF
[ "$MODE" = few ] && cat <<EOF
SELECT COUNT(*) AS c FROM ${V}_cold WHERE regexp_like(CAST(msg AS VARCHAR), '(?i)\\btimeout\\b')|SELECT COUNT(*) AS c FROM ${V}_cold WHERE regexp_like(CAST(msg AS VARCHAR), '(?i)\\btimeout\\b') AND random() >= 0
EOF
}

first=0; second=0; n=0
while IFS='|' read -r q r; do
  n=$((n + 1))
  read -r _ want <<< "$(ask "$r")"
  times=""
  for i in 1 2 3; do
    read -r t got <<< "$(ask "$q")"
    times="$times $t"
    [ "$got" = "$want" ] || bad "shape $n ask $i: got $(head -c 120 <<< "$got"), want $(head -c 120 <<< "$want")"
    case "$got" in \{*) bad "shape $n ask $i failed: $(head -c 160 <<< "$got")";; esac
    ms=$(awk -v t="$t" 'BEGIN { printf "%d", t * 1000 }')
    [ $i = 1 ] && first=$((first + ms)); [ $i = 2 ] && second=$((second + ms))
  done
  echo "  shape $n: asks took$times s"
done < <(shapes)
echo "  first asks $first ms, second asks $second ms"
[ "$second" -le $((first * 3)) ] && ok "second asks within 3x the first" || bad "second asks $second ms, first asks $first ms"

# The cache fills behind the requests: a repeat is then served from it.
q=$(shapes | head -1 | cut -d'|' -f1); r=$(shapes | head -1 | cut -d'|' -f2)
h0=$(metric chronik_sql_result_cache_hits_total); served=no
for _ in $(seq 60); do
  read -r t got <<< "$(ask "$q")"
  [ "$(metric chronik_sql_result_cache_hits_total)" -gt "$h0" ] && { served=yes; break; }
  sleep 1
done
[ $served = yes ] && ok "a repeat is served from the cache" || bad "no repeat was served from the cache within 60 s"
read -r t got <<< "$(ask "$q")"; read -r _ want <<< "$(ask "$r")"
[ "$got" = "$want" ] && ok "the cached answer is the engine's" || bad "cached answer $(head -c 120 <<< "$got"), engine $(head -c 120 <<< "$want")"
ms=$(awk -v t="$t" 'BEGIN { printf "%d", t * 1000 }')
[ "$ms" -le $((first + 100)) ] && ok "the cached repeat is fast ($ms ms)" || bad "the cached repeat took $ms ms (first asks of three shapes: $first ms)"
[ "$(grep -c panicked "$LOG-server.log")" = 0 ] && ok "no panics" || bad "panics in the server log"

[ $fail = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
