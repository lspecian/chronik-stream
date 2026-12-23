#!/bin/bash
# #248: a heavy /_sql query does not hold up produce acknowledgements, and
# stops when its client goes away.
#
# Single node. A columnar topic of 6M JSON records already in Parquet gets ten
# declared columns, which those files lack: a query over them parses every
# message. While a producer sends 3,000 records a second (acks=all, 5 s
# delivery timeout), as a client would:
#   1. four such queries run at once: no record times out, and the slowest
#      acknowledgement stays under 1.5 s (on v2.23.9 none came for seconds);
#   2. a client gives up after 2 s: the broker is idle again within 5 s, not
#      when the query would have ended.
#
# Usage: sql_query_isolated.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/sql-isolated.XXXXXX")
B=localhost:9092; N=${RECORDS:-6000000}; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
sql() { curl -s -m "${2:-120}" -o "$D/answer.${3:-0}" -w '%{http_code} %{time_total}' -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
cpu() { awk '{print $14+$15}' "/proc/$PID/stat"; } # ticks, 100 a second
echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 RUST_LOG=info \
  "$BIN" start > "$D/log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }
for t in big live; do $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 3 >/dev/null 2>&1; done
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name big --add-config columnar.enabled=true,columnar.projection=none >/dev/null 2>&1
awk -v n="$N" 'BEGIN { for (i = 0; i < n; i++)
  printf "%d\t{\"id\":%d,\"r\":{\"svc\":\"s%d\",\"host\":\"h%d\",\"pod\":\"p%d\"},\"a\":{\"m\":\"GET\",\"code\":\"%d\",\"path\":\"/v1/items/%d\",\"region\":\"eu-%d\"},\"lvl\":\"info\",\"msg\":\"request handled in %d ms\",\"trace\":\"%032d\"}\n",
    i, i, i % 40, i % 300, i % 900, 200 + i % 5, i % 5000, i % 4, i % 777, i }' |
  kcat -P -b $B -t big -K '\t' -X acks=1 -X compression.codec=lz4 -X queue.buffering.max.messages=1000000 2>/dev/null
in_parquet=0
for _ in $(seq 150); do
  in_parquet=$(curl -s -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d '{"query":"SELECT COUNT(*) AS n FROM big_cold"}' | jq -r '.rows[0].n // 0')
  [ "$in_parquet" = "$N" ] && break; sleep 2
done
echo "  $in_parquet of $N records in Parquet"
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name big \
  --add-config 'columnar.columns=svc:string:/r/svc;host:string:/r/host;pod:string:/r/pod;m:string:/a/m;code:string:/a/code;path:string:/a/path;region:string:/a/region;lvl:string:/lvl;msg:string:/msg;trace:string:/trace' >/dev/null 2>&1
sleep 20 # the broker settles: indexing and merges of the load
Q="SELECT svc, host, pod, m, code, region, lvl, COUNT(DISTINCT path) AS p, MAX(msg) AS x, MIN(trace) AS t FROM big WHERE random() < 2 GROUP BY svc, host, pod, m, code, region, lvl ORDER BY 1, 2, 3, 4, 5, 6 LIMIT 5"

produce() { # <seconds> <out>
  $K/kafka-producer-perf-test.sh --topic live --num-records $(($1 * 3000)) --record-size 200 --throughput 3000 --producer-props \
    bootstrap.servers=$B acks=all linger.ms=5 retries=0 request.timeout.ms=4000 delivery.timeout.ms=5000 max.block.ms=5000 > "$2" 2>&1
}
result() { # sent, slowest ack in ms, timeouts
  awk '/99.9th/ {n=$1; for (i=1;i<=NF;i++) if ($i == "max") m=$(i-2)} /TimeoutException/ {t++} END {printf "%d %d %d", n, m, t+0}' "$1"
}
produce 15 "$D/idle"; read -r sent slow timeouts <<<"$(result "$D/idle")"
echo "  without queries: $sent records, slowest acknowledgement $slow ms, $timeouts timeouts"

produce 40 "$D/busy" & P=$!
sleep 4; q0=$(date +%s)
qs=(); for i in 1 2 3 4; do sql "$Q" 120 "$i" > "$D/q$i" & qs+=($!); done
wait "${qs[@]}"; q=$(($(date +%s) - q0)); wait $P
read -r sent slow timeouts <<<"$(result "$D/busy")"
echo "  with four queries ($(cat "$D"/q? | tr '\n' ' ')): $sent records, slowest acknowledgement $slow ms, $timeouts timeouts"
grep -q '^200' "$D/q1" && [ "$(jq -r '.rows | length' "$D/answer.1" 2>/dev/null)" = 5 ] && echo "  ok   the queries answered, in ${q}s" || { echo "  FAIL the query did not answer: $(head -c 200 "$D/answer.1")"; fail=1; }
[ "$q" -ge 4 ] || { echo "  FAIL the queries took only ${q}s: the check proves nothing"; fail=1; }
[ "$timeouts" = 0 ] && [ "$sent" = 120000 ] && echo "  ok   no record timed out" || { echo "  FAIL $timeouts records timed out, $sent of 120000 acknowledged"; fail=1; }
[ "$slow" -gt 0 ] && [ "$slow" -lt 1500 ] && echo "  ok   slowest acknowledgement $slow ms" || { echo "  FAIL slowest acknowledgement $slow ms"; fail=1; }

sleep 5
for i in 1 2 3 4; do sql "$Q" 2 "g$i" > /dev/null & done; sleep 7
c0=$(cpu); sleep 2; c1=$(cpu)
[ $((c1 - c0)) -lt 200 ] && echo "  ok   the broker is idle 5 s after the clients gave up" || { echo "  FAIL still $(((c1 - c0) / 2))% CPU 5 s after the clients gave up"; fail=1; }
[ "$(grep -c panicked "$D/log")" = 0 ] || { echo "  FAIL panics"; fail=1; }
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
