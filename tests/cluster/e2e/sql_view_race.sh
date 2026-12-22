#!/bin/bash
# Concurrent first queries leave every topic's SQL view whole (#236, #239).
#
# A topic's tables are registered by the queries that find them missing: the
# hot table and a view when the topic is new, the Parquet table and a new view
# at its first Parquet write. Two queries doing it at once dropped and created
# the same view under each other: the loser failed with "already exists" and
# bound the topic's name to the raw hot buffer instead, for good. From then on
# `SELECT COUNT(*)` was 0 and the topic's fields unknown; only a repeated
# aggregate was right, answered by the result cache without the view.
#
# Single node. 8 clients query 6 topics from before they exist until after
# their first Parquet write. Pass: then, for every topic, the first run of a
# query never asked before counts every record and reads its fields; no query
# failed on a table or field once the topic answered; and no count of a topic
# whose records were all written came back short.
#
# Usage: sql_view_race.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-view-race.XXXXXX")
B=localhost:9092; TOPICS=6; N=2000
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')"; }
PID=
stop() { touch "$SCRATCH/stop"; [ -n "$PID" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null; PID=; }
trap 'stop; rm -rf "$SCRATCH"' EXIT

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 \
CHRONIK_WAL_ROTATION_SIZE=100KB RUST_LOG=warn \
  "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; exit 1; }

# 8 clients, each going round the topics. `random() < 2` keeps the counts out
# of the result cache.
client() {
  local c=$1 i=0 t
  while [ ! -e "$SCRATCH/stop" ]; do
    i=$((i + 1)); t=$(((i + c) % TOPICS + 1))
    # Read before the query: only a count begun after the last write must be full.
    local full=; [ -e "$SCRATCH/written" ] && full=1
    r=$(sql "SELECT COUNT(*) AS c, COUNT(name) AS n FROM race_$t WHERE random() < 2")
    printf '%s\t%s\t%s\n' "$t" "${full:-0}" "$(jq -r 'if .rows then "\(.rows[0].c) \(.rows[0].n)" else "err \(.message // .error | tostring | .[0:150])" end' <<<"$r" 2>/dev/null)" >> "$SCRATCH/client-$c"
    sleep 0.05
  done
}
CL=(); for c in $(seq 8); do client "$c" & CL+=($!); done

for t in $(seq $TOPICS); do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic race-$t --partitions 2 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name race-$t \
    --add-config columnar.enabled=true >/dev/null 2>&1
  seq $N | awk '{printf "%d\t{\"name\":\"n%d\",\"value\":%d.5,\"pad\":\"%0200d\"}\n", $1, $1 % 7, $1, 0}' |
    kcat -P -b $B -t race-$t -K '\t' -X acks=all 2>/dev/null
done
sleep 3; touch "$SCRATCH/written"

# Through every topic's first Parquet write, and one more indexer run.
cold=0
for _ in $(seq 150); do
  cold=$(curl -s localhost:6092/_sql/tables | jq -r '.. | strings' | grep -cE '^race_[0-9]+_cold$')
  [ "$cold" -ge $TOPICS ] && break; sleep 1
done
[ "$cold" -ge $TOPICS ] && ok "all $TOPICS topics have Parquet" || bad "only $cold of $TOPICS topics have Parquet"
sleep 35
touch "$SCRATCH/stop"; wait "${CL[@]}"

polls=$(cat "$SCRATCH"/client-* | wc -l)
[ "$polls" -ge 500 ] && ok "$polls concurrent queries" || bad "only $polls concurrent queries"
short=$(cat "$SCRATCH"/client-* | awk -F'\t' -v w="$N $N" '$2 == 1 && $3 != w' | sort | uniq -c | sort -rn)
[ -z "$short" ] && ok "every count after the last write was full" ||
  { bad "$(awk '{s += $1} END {print s}' <<<"$short") answers after the last write were wrong"; head -5 <<<"$short"; }

for t in $(seq $TOPICS); do
  c=$(sql "SELECT COUNT(*) AS first_$t FROM race_$t" | jq -r ".rows[0].first_$t // .message // .error" | cut -c1-120)
  f=$(sql "SELECT SUM(value) AS sum_$t FROM race_$t WHERE name IS NOT NULL" | jq -r ".rows[0].sum_$t // .message // .error" | cut -c1-120)
  want=$((N * (N + 1) / 2 + N / 2))
  [ "$c" = $N ] && [ "${f%.0}" = $want ] && ok "race_$t: first run of a new query is right" ||
    bad "race_$t: count $c (want $N), sum $f (want $want)"
done

# A name that starts with a digit is a table like any other.
$K/kafka-topics.sh --bootstrap-server $B --create --topic 2abc-Logs --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name 2abc-Logs \
  --add-config columnar.enabled=true >/dev/null 2>&1
echo '{"name":"x"}' | kcat -P -b $B -t 2abc-Logs 2>/dev/null; sleep 3
c=$(sql 'SELECT COUNT(name) AS c FROM "2abc_logs"' | jq -r '.rows[0].c // .message // .error' | cut -c1-120)
[ "$c" = 1 ] && ok "a topic whose name starts with a digit answers" || bad "\"2abc_logs\": $c (want 1)"

w=$(grep -acE "Failed to register|falling back" "$SCRATCH/server.log")
[ "$w" -eq 0 ] && ok "no failed registration" || { bad "$w failed registrations"; grep -aE "Failed to register|falling back" "$SCRATCH/server.log" | cut -c1-200 | head -3; }

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
