#!/bin/bash
# Recent archived files kept on local disk as well as in the bucket
# (`local.retention.ms`, `local.retention.bytes`; #261).
#
# With a remote store every archived file lived in the bucket only, so a
# fetch, a search or a SQL query of anything past the WAL read the bucket,
# and the two configs were refused (#262).
#
# One node on a SeaweedFS bucket, small WAL segments, the hot text index off
# (searches read the archives), Parquet to the bucket with local copies kept
# (the default). Topic `near` has `local.retention.ms=-1`, topic `far` none.
#   - both topics' raw segments, search archives and Parquet files are in the
#     bucket; only `near`'s are also on local disk, and its Parquet files have
#     one local copy, not two;
#   - after a restart, reading `near` from offset 0 with a Kafka consumer, a
#     search of it and a SQL count send the bucket no GET; the same of `far`
#     does (the check can see one);
#   - the window cut to 1 byte: the next pass removes `near`'s local copies,
#     the bucket keeps every file, and the reads answer the same from it;
#   - a value below -2 is refused.
#
# Usage: local_window.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat docker; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/local-window.XXXXXX")
B=localhost:9092; N=20000; METRICS=13993
S3=http://127.0.0.1:8333; SWM=http://127.0.0.1:9327; BUCKET=chronik-window; PREFIX="run-$LABEL-$(date +%s)"; SW=chronik-window-seaweedfs
W=$SCRATCH/data/local-window
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
# GETs (whole and ranged) SeaweedFS has answered for the bucket so far.
gets() {
  curl -s -m 5 $SWM/metrics | awk -v b="bucket=\"$BUCKET\"" '
    /^SeaweedFS_s3_request_total/ && index($0, b) && /type="GET"/ { g += $NF } END { printf "%d\n", g }'
}
objects() { # topic kind -> objects of that kind in the bucket
  curl -s "$S3/$BUCKET?list-type=2&max-keys=10000&prefix=$PREFIX/$2/$1/" | grep -o '<Key>[^<]*</Key>' | grep -c .
}
locals() { find "$W/$2/$1" -type f 2>/dev/null | grep -vc '\.partial$'; }
consumed() { kcat -C -b $B -t "$1" -o beginning -e -q 2>/dev/null | wc -l; }
searched() {
  curl -s -m 60 "localhost:6092/$1/_search" -H 'Content-Type: application/json' \
    -d '{"query":{"match_all":{}},"size":0,"track_total_hits":true}' | jq -r '.hits.total.value // "error"'
}
counted() {
  curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' \
    -d "{\"query\":\"SELECT COUNT(*) AS c FROM $1\"}" | jq -r '.rows[0].c // "error"'
}
PID=
start() {
  env CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS \
    CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_HOT_TEXT_ENABLED=false CHRONIK_WAL_ROTATION_SIZE=100KB \
    CHRONIK_COLUMNAR_USE_OBJECT_STORE=true CHRONIK_COLUMNAR_MERGE=false CHRONIK_ARCHIVE_MERGE=false \
    CHRONIK_LOCAL_WINDOW_INTERVAL_SECS=2 \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX S3_REGION=us-east-1 \
    S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true \
    RUST_LOG=${RUST_LOG:-info} "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=; }
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; [ -n "${KEEP_LOG:-}" ] && cp "$SCRATCH/server.log" "$KEEP_LOG"; rm -rf "$SCRATCH"; docker rm -f $SW >/dev/null 2>&1' EXIT
produce() { # topic
  awk -v n=$N 'BEGIN { split("info warn error debug", lv, " "); for (o = 0; o < n; o++)
    printf "k%d\t{\"n\":%d,\"level\":\"%s\",\"body\":\"request %d answered in %d ms\"}\n", o, o, lv[o % 4 + 1], o, o % 900 }' \
    | kcat -P -b $B -t "$1" -K '\t' -X acks=all 2>/dev/null
}
# Reads $1 three ways; sets READ ("consumed searched counted") and GOT (GETs it cost the bucket).
reads() {
  local before
  before=$(gets)
  READ="$(consumed "$1") $(searched "$1") $(counted "$1")"
  sleep 0.5
  GOT=$(( $(gets) - before ))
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

for t in near far; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 2 >/dev/null 2>&1
done
out=$($K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name near \
  --add-config local.retention.ms=-1 2>&1)
grep -q "Completed" <<< "$out" && ok "local.retention.ms=-1 accepted" || bad "local.retention.ms refused: $(tail -1 <<< "$out")"
for t in near far; do
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $t \
    --add-config columnar.enabled=true,columnar.partitioning=none >/dev/null 2>&1
done
out=$($K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name far \
  --add-config local.retention.bytes=-3 2>&1)
grep -q "INVALID_CONFIG\|InvalidConfigurationException\|-2 or more" <<< "$out" && ok "local.retention.bytes=-3 refused" || bad "local.retention.bytes=-3: $(tail -1 <<< "$out")"
sleep 4 # the window pass reads the configs
for t in near far; do produce $t; done

# Archived: raw segments, search archives and Parquet of both in the bucket.
for _ in $(seq 120); do
  [ "$(objects near segments)" -ge 2 ] && [ "$(objects far segments)" -ge 2 ] && [ "$(objects near tantivy_indexes)" -ge 2 ] \
    && [ "$(objects near columnar)" -ge 2 ] && [ "$(objects far columnar)" -ge 2 ] && break
  sleep 1
done
sleep 5
for t in near far; do
  s=$(objects $t segments); i=$(objects $t tantivy_indexes); c=$(objects $t columnar)
  [ "$s" -ge 2 ] && [ "$i" -ge 2 ] && [ "$c" -ge 2 ] && ok "$t in the bucket: $s raw segment, $i search and $c Parquet objects" \
    || bad "$t in the bucket: $s raw segment, $i search and $c Parquet objects"
done
ls=$(locals near segments); li=$(locals near tantivy_indexes); lc=$(locals near columnar)
[ "$ls" -eq "$(objects near segments)" ] && [ "$li" -eq "$(objects near tantivy_indexes)" ] && [ "$lc" -eq "$(objects near columnar)" ] \
  && ok "near on local disk too: $ls raw segments, $li search files, $lc Parquet files" \
  || bad "near on local disk: $ls/$(objects near segments) raw segments, $li/$(objects near tantivy_indexes) search files, $lc/$(objects near columnar) Parquet files"
far_local=$(( $(locals far segments) + $(locals far tantivy_indexes) + $(locals far columnar) ))
[ "$far_local" -eq 0 ] && ok "far: nothing in the local window" || bad "far: $far_local files in the local window"
twins=$(find "$SCRATCH/data" -path "*/columnar/near/*" -name '*.parquet' -not -path "$W/*" 2>/dev/null | wc -l)
[ "$twins" -eq 0 ] && ok "near's Parquet files have one local copy" || bad "near's Parquet files have a second local copy ($twins)"

stop; start || { bad "server did not restart"; exit 1; }
sleep 5
counted near >/dev/null; counted far >/dev/null # tables registered
before=$(gets); sleep 4
[ "$(gets)" = "$before" ] && ok "an idle node sends the bucket no GET" || bad "GETs while idle: $before -> $(gets)"

want="$N $N $N"
reads near
[ "$READ" = "$want" ] && ok "near reads every record: consumer, search, SQL = $READ" || bad "near reads $READ, want $want"
[ "$GOT" -eq 0 ] && ok "near: no GET to the bucket" || bad "near: $GOT GETs to the bucket"
reads far
[ "$READ" = "$want" ] && ok "far reads every record: $READ" || bad "far reads $READ, want $want"
[ "$GOT" -gt 0 ] && ok "far: $GOT GETs to the bucket (the check sees them)" || bad "far: no GET, so the check sees nothing"

echo "-- the window cut to 1 byte"
in_bucket=$(( $(objects near segments) + $(objects near tantivy_indexes) + $(objects near columnar) ))
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name near \
  --add-config local.retention.bytes=1 >/dev/null 2>&1
for _ in $(seq 30); do
  [ $(( $(locals near segments) + $(locals near tantivy_indexes) + $(locals near columnar) )) -eq 0 ] && break; sleep 1
done
left=$(( $(locals near segments) + $(locals near tantivy_indexes) + $(locals near columnar) ))
[ "$left" -eq 0 ] && ok "near's local copies removed" || bad "$left of near's local copies left"
now=$(( $(objects near segments) + $(objects near tantivy_indexes) + $(objects near columnar) ))
[ "$now" -eq "$in_bucket" ] && ok "the bucket keeps all $now of near's files" || bad "the bucket holds $now of near's $in_bucket files"
stop; start || { bad "server did not restart"; exit 1; }
sleep 5; counted near >/dev/null
reads near
[ "$READ" = "$want" ] && ok "near reads every record from the bucket: $READ" || bad "near reads $READ, want $want"
[ "$GOT" -gt 0 ] && ok "near: $GOT GETs to the bucket now" || bad "near: still no GET"

if [ $fail = 0 ]; then echo "PASSED"; else echo "FAILED"; fi
exit $fail
