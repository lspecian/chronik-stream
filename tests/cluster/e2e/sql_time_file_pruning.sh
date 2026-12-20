#!/bin/bash
# /_sql reads only the Parquet files a query's _timestamp range covers (#191).
#
# A query bounded on _timestamp used to list every Parquet file of the topic
# and open each footer, so on a topic with tens of thousands of small files a
# one-hour window ran out of file descriptors. On a single node, a columnar
# topic gets a first wave of records; once it is in Parquet its files are
# overwritten with bytes that are not Parquet. A second wave follows. A query
# bounded to the second wave must answer its exact count (so it never opened a
# first-wave file), in TIMESTAMP, to_timestamp_micros and BETWEEN form, on the
# cold table and on the topic's view; an unbounded query must fail (so the
# damaged files really are in the listing).
#
# Usage: sql_time_file_pruning.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-time-pruning.XXXXXX")
B=localhost:9092; T=prune-test; V=prune_test; N1=20000; N2=7000
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
# `random() >= 0` keeps the SQL result cache out of it.
count() { sql "$1 AND random() >= 0" | jq -r '.rows[0].c // ("error: " + (.error // "none"))'; }
cold() { sql "SELECT COUNT(*) AS c FROM ${V}_cold" | jq -r '.rows[0].c // 0'; }
PID=
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; rm -rf "$SCRATCH"' EXIT
wave() { # from n
  awk -v from="$1" -v n="$2" 'BEGIN { for (o = from; o < from + n; o++)
    printf "k%d\t{\"n\":%d,\"pad\":\"%s\"}\n", o, o, "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
}
wait_cold() { for _ in $(seq 120); do [ "$(cold)" -ge "$1" ] && return 0; sleep 1; done; return 1; }

echo "=== $LABEL ($BIN)"
CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 \
CHRONIK_WAL_ROTATION_SIZE=100KB RUST_LOG=info "$BIN" start > "$SCRATCH/server.log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3

wave 0 $N1
wait_cold $N1 && ok "first wave in Parquet ($(cold))" || bad "first wave in Parquet ($(cold) of $N1)"
first=$(find "$SCRATCH/data" -name '*.parquet' | sort)
nfirst=$(echo "$first" | grep -c .)
sleep 3
MID_S=$(date -u +%s); MID=$(date -u -d "@$MID_S" +%Y-%m-%dT%H:%M:%SZ)
sleep 2
wave $N1 $N2
wait_cold $((N1 + N2)) && ok "second wave in Parquet" || bad "second wave in Parquet ($(cold))"
nall=$(find "$SCRATCH/data" -name '*.parquet' | grep -c .)
[ "$nall" -gt "$nfirst" ] && ok "$nfirst first-wave files, $((nall - nfirst)) second-wave" \
  || bad "second wave wrote no file of its own ($nfirst then $nall)"

# Damage every first-wave file: a scan that opens one fails.
for f in $first; do printf 'not a parquet file' > "$f"; done
sleep 2
END=$(date -u -d '+1 hour' +%Y-%m-%dT%H:%M:%SZ)

for q in \
  "SELECT COUNT(*) AS c FROM ${V}_cold WHERE _timestamp >= TIMESTAMP '$MID'" \
  "SELECT COUNT(*) AS c FROM ${V}_cold WHERE _timestamp >= to_timestamp_micros($((MID_S * 1000000)))" \
  "SELECT COUNT(*) AS c FROM ${V}_cold WHERE _timestamp BETWEEN TIMESTAMP '$MID' AND TIMESTAMP '$END'" \
  "SELECT COUNT(*) AS c FROM $V WHERE _timestamp >= TIMESTAMP '$MID'"; do
  got=$(count "$q")
  [ "$got" = $N2 ] && ok "$N2 = ${q#SELECT COUNT(*) AS c FROM }" || bad "got $got, want $N2: $q"
done
got=$(sql "SELECT COUNT(*) AS c FROM ${V}_cold WHERE random() >= 0" | jq -r '.rows[0].c // "error"')
[ "$got" = error ] && ok "an unbounded query reads the damaged files (fails)" \
  || bad "an unbounded query read no damaged file (got $got): the check proves nothing"

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
