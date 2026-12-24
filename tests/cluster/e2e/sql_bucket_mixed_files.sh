#!/bin/bash
# /_sql reads every Parquet file of a topic, wherever each one is: on local
# disk, or only in the bucket.
#
# The query engine reads all the files of a table through one store, the
# first file's. A topic whose files were partly local and partly only in the
# bucket lost the rows of the other kind from every answer, without an error:
# the engine asked the wrong store for them and took "not found" for "no such
# file". With CHRONIK_COLUMNAR_USE_OBJECT_STORE that is the usual state: a
# flushed file keeps a local copy (CHRONIK_COLUMNAR_KEEP_LOCAL, the default),
# a merged one is written to the bucket only.
#
# One node, Parquet in a SeaweedFS bucket. Three one-partition topics:
#   merged  four waves, merged into one object (bucket only), then a fifth
#           wave (bucket and local copy): bucket file first, local file last;
#   lost    two waves, then the local copy of the second file is deleted
#           (a replaced disk): local file first, bucket file last;
#   later   one wave written before the node kept Parquet in the bucket (a
#           plain local file), one after, with no local copy.
# Every answer over each topic counts every record, for as long as asked.
#
# Usage: sql_bucket_mixed_files.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat docker; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-bucket-mixed.XXXXXX")
B=localhost:9092; PER=20000; METRICS=13995
S3=http://127.0.0.1:8333; BUCKET=chronik-sqlmix; PREFIX="run-$LABEL-$(date +%s)"; SW=chronik-sqlmix-seaweedfs
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
cold() { sql "SELECT COUNT(*) AS c FROM mix_${1}_cold" | jq -r '.rows[0].c // 0' 2>/dev/null | grep -E '^[0-9]+$' || echo 0; }
metric() { curl -s -m 5 localhost:$METRICS/metrics | awk -v m="$1" '$1 == m {print $2; f = 1} END {if (!f) print "none"}' | head -1; }
# "count sum" of a topic's records, as /_sql answers.
answer() { sql "SELECT COUNT(*) AS c, SUM(n) AS s FROM mix_$1" | jq -r 'if .rows then .rows[0] | "\(.c) \(.s)" else "error: \(.error // "none")" end'; }
expected() { awk -v n="$1" 'BEGIN { s = 0; for (o = 0; o < n; o++) s += o; printf "%d %d", n, s }'; }
objects() { curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/" | grep -o '<Key>[^<]*</Key>' | sed 's/<[^>]*>//g' | grep "/mix-$1/.*\.parquet$"; }
locals() { find "$SCRATCH/data/columnar/mix-$1" -name '*.parquet' 2>/dev/null; }
PID=
start() { # extra env...
  env CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX S3_REGION=us-east-1 \
    S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true \
    CHRONIK_COLUMNAR_MERGE_DELAY_SECS=3 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=3 CHRONIK_COLUMNAR_MERGE_GRACE_SECS=3 \
    CHRONIK_SQL_RESULT_CACHE_BYTES=0 RUST_LOG=${RUST_LOG:-info} "$@" "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=; }
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; [ -n "${KEEP_LOG:-}" ] && cp "$SCRATCH/server.log" "$KEEP_LOG"; rm -rf "$SCRATCH"; docker rm -f $SW >/dev/null 2>&1' EXIT
topic() {
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "mix-$1" --partitions 1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "mix-$1" \
    --add-config columnar.enabled=true,columnar.partitioning=none >/dev/null 2>&1
}
wave() { # topic number: the wave's records, then wait until they are in Parquet
  awk -v from=$((($2 - 1) * PER)) -v n=$PER 'BEGIN { for (o = from; o < from + n; o++)
    printf "k%d\t{\"n\":%d,\"body\":\"request %d answered in %d ms\"}\n", o, o, o, o % 900 }' \
    | kcat -P -b $B -t "mix-$1" -K '\t' -X acks=all 2>/dev/null
  for _ in $(seq 120); do [ "$(metric "chronik_sql_hot_waiting_records")" != none ] && [ "$(objects "$1" | wc -l)" -ge "${3:-1}" ] && [ -z "$(find "$SCRATCH/data/wal/mix-$1/0" -type f -size +0 2>/dev/null)" ] && return 0; sleep 1; done
  bad "$1: wave $2 not in Parquet within 2 minutes"
}
# Asks ten times over five seconds: every answer must be the whole topic.
exact() { # topic waves what
  local want got wrong=0 seen=
  want=$(expected $(($2 * PER)))
  for _ in $(seq 10); do got=$(answer "$1"); [ "$got" = "$want" ] || { wrong=$((wrong + 1)); seen=$got; }; sleep 0.5; done
  [ $wrong -eq 0 ] && ok "$3: ten answers, each $want" || bad "$3: $wrong of 10 answers were not '$want' (one said '$seen')"
}

echo "=== $LABEL ($BIN)"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$REPO"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
docker rm -f $SW >/dev/null 2>&1
docker run -d --rm --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null || { echo "FAIL: could not start SeaweedFS"; exit 1; }
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null

echo "-- later: a file written before Parquet went to the bucket, one after"
start CHRONIK_COLUMNAR_USE_OBJECT_STORE=false CHRONIK_COLUMNAR_MERGE=false || { bad "server did not start"; exit 1; }
topic later; sleep 2
awk -v n=$PER 'BEGIN { for (o = 0; o < n; o++) printf "k%d\t{\"n\":%d,\"body\":\"request %d answered in %d ms\"}\n", o, o, o, o % 900 }' \
  | kcat -P -b $B -t mix-later -K '\t' -X acks=all 2>/dev/null
for _ in $(seq 120); do [ "$(cold later)" -ge $PER ] && break; sleep 1; done
[ "$(locals later | wc -l)" -ge 1 ] && [ "$(objects later | wc -l)" -eq 0 ] && ok "its first wave is a local file only" \
  || bad "first wave: $(locals later | wc -l) local files, $(objects later | wc -l) objects (want some and none)"
stop
start CHRONIK_COLUMNAR_USE_OBJECT_STORE=true CHRONIK_COLUMNAR_KEEP_LOCAL=false CHRONIK_COLUMNAR_MERGE=false || { bad "server did not restart"; exit 1; }
wave later 2 1
[ "$(objects later | wc -l)" -ge 1 ] && ok "its second wave is an object in the bucket only" || bad "second wave: no object in the bucket"
exact later 2 "a local file and a bucket object"
stop

echo "-- merged: an object written by a merge, then a flushed file with a local copy"
start CHRONIK_COLUMNAR_USE_OBJECT_STORE=true || { bad "server did not restart"; exit 1; }
topic merged; topic lost; sleep 2
for w in 1 2 3 4; do wave merged $w 1; done
for _ in $(seq 60); do [ "$(objects merged | wc -l)" -eq 1 ] && [ "$(locals merged | wc -l)" -eq 0 ] && break; sleep 1; done
[ "$(objects merged | wc -l)" -eq 1 ] && [ "$(locals merged | wc -l)" -eq 0 ] && ok "four waves merged into one object, no local copy of it" \
  || bad "after the merge: $(objects merged | wc -l) objects, $(locals merged | wc -l) local files (want 1 and 0)"
exact merged 4 "the merged object alone"
wave merged 5 2
[ "$(locals merged | wc -l)" -eq 1 ] && ok "the fifth wave's file has a local copy" || bad "fifth wave: $(locals merged | wc -l) local files (want 1)"
exact merged 5 "a bucket-only object and a file with a local copy"

echo "-- lost: the local copy of a later file is gone"
wave lost 1 1; wave lost 2 2
exact lost 2 "two files with local copies"
newest=$(locals lost | sort | tail -1)
[ -n "$newest" ] && rm -f "$newest" && ok "deleted the local copy of the second file" || bad "no local copy to delete"
sleep 2 # the listing's refresh
exact lost 2 "a file with a local copy and one without"

stop
grep -c " ERROR " "$SCRATCH/server.log" | { read -r e; echo "  ..   $e ERROR lines in the server log"; }
[ $fail -eq 0 ] && echo "PASS: $LABEL" || echo "FAIL: $LABEL"
exit $fail
