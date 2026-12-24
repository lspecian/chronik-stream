#!/bin/bash
# /_sql over Parquet kept in a bucket asks the bucket only for data it has
# not read yet (#268).
#
# With CHRONIK_COLUMNAR_USE_OBJECT_STORE and no local copies, every statement
# sent one HEAD per Parquet object of its table before it read anything
# (DataFusion asks each file's size; about 1 ms each, 75 ms for 73 files, even
# when every file was then skipped by its time range), and read the same
# column chunks from the bucket again on every repeat.
#
# One node, a 3-partition columnar topic of 4 waves of JSON records, each wave
# in Parquet before the next: 12 objects in a SeaweedFS bucket, no local
# copies, merges off. The requests are counted by SeaweedFS itself (its
# metrics: a HEAD shows as a GET answered 200, a ranged read as one answered
# 206), so the same check holds for any binary. After a restart:
#   - a statement whose time range no object can match sends no request;
#   - an aggregate over a column sends no HEAD, and none of anything when
#     it is repeated: its ranges are kept (CHRONIK_SQL_REMOTE_CACHE_BYTES);
#   - a lookup that selects every column: the same;
#   - records produced afterwards are in the answers, and the repeat of
#     those is free again;
#   - with the read cache off (restart with CHRONIK_SQL_REMOTE_CACHE_BYTES=0)
#     a repeat reads its ranges again and still sends no HEAD;
#   - with the SQL result cache on (every check above runs with it off, so
#     each statement reaches the engine) the same holds.
#
# Usage: sql_bucket_requests.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat docker; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-bucket-requests.XXXXXX")
B=localhost:9092; T=bucket-requests; V=bucket_requests; P=3; WAVES=4; PER=30000; N=$((WAVES * PER)); LATE=9000
METRICS=13994
S3=http://127.0.0.1:8333; SWM=http://127.0.0.1:9327; BUCKET=chronik-sqlreq; PREFIX="run-$LABEL-$(date +%s)"; SW=chronik-sqlreq-seaweedfs
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
cold() { sql "SELECT COUNT(*) AS c FROM ${V}_cold" | jq -r '.rows[0].c // 0' 2>/dev/null | grep -E '^[0-9]+$' || echo 0; }
metric() { curl -s -m 5 localhost:$METRICS/metrics | awk -v m="$1" '$1 == m {print $2; f = 1} END {if (!f) print "none"}' | head -1; }
# "heads reads" SeaweedFS has counted for the bucket so far.
requests() {
  curl -s -m 5 $SWM/metrics | awk -v b="bucket=\"$BUCKET\"" '
    /^SeaweedFS_s3_request_total/ && index($0, b) && /type="GET"/ { if (/code="200"/) h += $NF; else if (/code="206"/) r += $NF }
    END { printf "%d %d\n", h, r }'
}
# Runs a statement; sets ANSWER (its first row, compact) and SENT ("heads reads" it cost the bucket).
run() {
  local before after
  before=$(requests)
  ANSWER=$(sql "$1" | jq -cS 'if .rows then .rows[0] else {error: (.error // "none")} end')
  sleep 0.3
  after=$(requests)
  SENT="$(( ${after% *} - ${before% *} )) $(( ${after#* } - ${before#* } ))"
}
PID=
start() { # extra env...
  env CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS \
    CHRONIK_COLUMNAR_USE_OBJECT_STORE=true CHRONIK_COLUMNAR_KEEP_LOCAL=false CHRONIK_COLUMNAR_MERGE=false \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX S3_REGION=us-east-1 \
    S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true \
    CHRONIK_SQL_RESULT_CACHE_BYTES=0 RUST_LOG=${RUST_LOG:-info} "$@" "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=; }
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; [ -n "${KEEP_LOG:-}" ] && cp "$SCRATCH/server.log" "$KEEP_LOG"; rm -rf "$SCRATCH"; docker rm -f $SW >/dev/null 2>&1' EXIT
wave() { # from n
  awk -v from="$1" -v n="$2" 'BEGIN { split("info warn error debug", lv, " "); for (o = from; o < from + n; o++)
    printf "k%d\t{\"n\":%d,\"level\":\"%s\",\"id\":\"id-%07d\",\"body\":\"request %d answered in %d ms\"}\n", o, o, lv[o % 4 + 1], o, o, o % 900 }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
}
# The statement must cost the bucket exactly "$2"; "$3" (optional) is the answer wanted.
costs() {
  local what=$1 want=$2
  [ "$SENT" = "$want" ] && ok "$what: ${SENT% *} HEADs, ${SENT#* } reads" || bad "$what: sent ${SENT% *} HEADs and ${SENT#* } reads, want ${want% *} and ${want#* }"
}

echo "=== $LABEL ($BIN)"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$REPO"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
docker rm -f $SW >/dev/null 2>&1
docker run -d --rm --name $SW -p 8333:8333 -p 9327:9327 chrislusf/seaweedfs server -s3 -metricsPort=9327 >/dev/null \
  || { echo "FAIL: could not start SeaweedFS"; exit 1; }
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null
start || { bad "server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions $P >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true,columnar.partitioning=none >/dev/null 2>&1
sleep 3
for w in $(seq 0 $((WAVES - 1))); do
  wave $((w * PER)) $PER
  for _ in $(seq 120); do [ "$(cold)" -ge $(((w + 1) * PER)) ] && break; sleep 1; done
done
[ "$(cold)" -eq $N ] && ok "all $N records in Parquet" || bad "Parquet holds $(cold) of $N"
objects=$(curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/" | grep -o '<Key>[^<]*</Key>' | grep -c "/$T/.*\.parquet<")
locals=$(find "$SCRATCH/data/columnar" -name '*.parquet' 2>/dev/null | wc -l)
[ "$objects" -ge $((P * 2)) ] && [ "$locals" -eq 0 ] && ok "$objects Parquet objects in the bucket, no local copy" \
  || bad "$objects Parquet objects in the bucket and $locals local copies (want at least $((P * 2)) and 0)"

stop; start || { bad "server did not restart"; exit 1; }
SUM=$(awk -v n=$N 'BEGIN { s = 0; for (o = 0; o < n; o++) s += o; printf "%d", s }')
FUTURE="SELECT COUNT(*) AS c FROM $V WHERE _timestamp > to_timestamp_millis(4102444800000)"
AGG="SELECT COUNT(*) AS c, SUM(n) AS s, COUNT(DISTINCT level) AS k FROM $V"
ROW="SELECT * FROM $V WHERE id = 'id-0045678'"
run "SELECT COUNT(*) AS c FROM $V"; [ "$ANSWER" = "{\"c\":$N}" ] && ok "first statement after the restart: $ANSWER" || bad "first statement answers $ANSWER"
# Nothing else asks the bucket while the node is idle, or the counts below mean nothing.
before=$(requests); sleep 4; [ "$(requests)" = "$before" ] && ok "an idle node sends the bucket no GET or HEAD" || bad "requests moved while idle: $before -> $(requests)"

echo "-- a statement no object's time range can match"
for i in 1 2 3; do run "$FUTURE"; [ "$ANSWER" = '{"c":0}' ] || bad "run $i answers $ANSWER"; costs "run $i" "0 0"; done

echo "-- an aggregate over two columns"
run "$AGG"; want="{\"c\":$N,\"k\":4,\"s\":$SUM}"
[ "$ANSWER" = "$want" ] && ok "answers $ANSWER" || bad "answers $ANSWER, want $want"
[ "${SENT% *}" -eq 0 ] && [ "${SENT#* }" -gt 0 ] && ok "first run: 0 HEADs, ${SENT#* } reads" || bad "first run sent ${SENT% *} HEADs and ${SENT#* } reads (want 0 HEADs, some reads)"
for i in 2 3; do run "$AGG"; [ "$ANSWER" = "$want" ] || bad "run $i answers $ANSWER"; costs "run $i" "0 0"; done

echo "-- a lookup that selects every column"
run "$ROW"; [ "$(jq -r '.n' <<< "$ANSWER")" = 45678 ] && ok "finds its row" || bad "answers $ANSWER"
[ "${SENT% *}" -eq 0 ] && ok "first run: 0 HEADs, ${SENT#* } reads" || bad "first run sent ${SENT% *} HEADs"
run "$ROW"; [ "$(jq -r '.n' <<< "$ANSWER")" = 45678 ] || bad "the repeat answers $ANSWER"; costs "the repeat" "0 0"

echo "-- records produced afterwards"
wave $N $LATE
for _ in $(seq 120); do [ "$(cold)" -ge $((N + LATE)) ] && break; sleep 1; done
SUM2=$(awk -v n=$((N + LATE)) 'BEGIN { s = 0; for (o = 0; o < n; o++) s += o; printf "%d", s }')
want="{\"c\":$((N + LATE)),\"k\":4,\"s\":$SUM2}"
run "$AGG"; [ "$ANSWER" = "$want" ] && ok "are in the answer: $ANSWER" || bad "answer $ANSWER, want $want"
[ "${SENT% *}" -eq 0 ] && ok "the new objects cost no HEAD (${SENT#* } reads)" || bad "sent ${SENT% *} HEADs for the new objects"
run "$AGG"; [ "$ANSWER" = "$want" ] || bad "the repeat answers $ANSWER"; costs "the repeat" "0 0"
heads=$(metric chronik_sql_remote_heads_total); hits=$(metric chronik_sql_remote_cache_hits_total)
[ "$heads" = 0 ] && [ "$hits" != none ] && [ "$hits" -gt 0 ] && ok "chronik counts the same: $heads HEADs, $hits ranges from its read cache" \
  || bad "chronik_sql_remote_heads_total $heads, chronik_sql_remote_cache_hits_total $hits"

echo "-- with the read cache off"
stop; start CHRONIK_SQL_REMOTE_CACHE_BYTES=0 || { bad "server did not restart"; exit 1; }
run "$AGG"; [ "$ANSWER" = "$want" ] && ok "answers $ANSWER" || bad "answers $ANSWER, want $want"
first=${SENT#* }
run "$AGG"; [ "$ANSWER" = "$want" ] || bad "the repeat answers $ANSWER"
[ "${SENT% *}" -eq 0 ] && [ "${SENT#* }" -gt 0 ] && ok "a repeat reads its ranges again (${SENT#* } reads, $first the first time) and sends no HEAD" \
  || bad "a repeat sent ${SENT% *} HEADs and ${SENT#* } reads (want 0 HEADs, some reads)"

echo "-- with the SQL result cache on, as it is by default"
stop; start CHRONIK_SQL_RESULT_CACHE_BYTES=67108864 || { bad "server did not restart"; exit 1; }
run "SELECT COUNT(*) AS c FROM $V"; [ "$ANSWER" = "{\"c\":$((N + LATE))}" ] || bad "first statement answers $ANSWER"
for i in 1 2 3 4; do
  run "$FUTURE"; [ "$ANSWER" = '{"c":0}' ] || bad "no-match run $i answers $ANSWER"
  [ "${SENT% *}" -eq 0 ] && ok "no-match run $i: 0 HEADs, ${SENT#* } reads" || bad "no-match run $i sent ${SENT% *} HEADs and ${SENT#* } reads"
done
costs "no-match run 4" "0 0"
for i in 1 2 3 4; do
  run "$AGG"; [ "$ANSWER" = "$want" ] || bad "aggregate run $i answers $ANSWER"
  [ "${SENT% *}" -eq 0 ] && ok "aggregate run $i: 0 HEADs, ${SENT#* } reads" || bad "aggregate run $i sent ${SENT% *} HEADs and ${SENT#* } reads"
done
costs "aggregate run 4" "0 0"

stop
grep -c " ERROR " "$SCRATCH/server.log" | { read -r e; echo "  ..   $e ERROR lines in the server log"; }
[ $fail -eq 0 ] && echo "PASS: $LABEL" || echo "FAIL: $LABEL"
exit $fail
