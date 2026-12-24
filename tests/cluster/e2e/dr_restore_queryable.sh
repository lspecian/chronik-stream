#!/bin/bash
# After a single node's data directory is lost and restored from the object
# store, what the bucket holds is queryable: /_sql and search, not only fetch
# (#231). Parquet goes to the bucket (CHRONIK_COLUMNAR_USE_OBJECT_STORE).
#
#   1. A few records archived, images uploaded; kill -9, directory deleted.
#   2. More records, then a graceful stop at once: they are archived by the
#      shutdown itself, after the last periodic image. Directory deleted.
#
# Usage: dr_restore_queryable.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$REPO"
command -v docker >/dev/null || { echo "SKIP: docker not installed"; exit 77; }
D=tests/cluster/data/drq-$LABEL; LOG=tests/cluster/logs/drq-$LABEL; T=drq
B=localhost:9092; API=http://localhost:6092
S3=http://127.0.0.1:8333; BUCKET=chronik-drq; PREFIX="run-$LABEL-$(date +%s)"; SW=chronik-drq-seaweedfs
fail=0; pid=
expect() { if [ "$2" = "$3" ]; then echo "  ok   $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi; }
keys() { curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/$1" | grep -o '<Key>[^<]*</Key>' | sed 's/<[^>]*>//g'; }
wipe() { [ -n "$D" ] && rm -rf "${REPO:?}/$D" && mkdir -p "$REPO/$D"; }
sql() { curl -s -m 30 $API/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) AS c FROM $T\"}" | jq -r '.rows[0].c // .error' 2>/dev/null; }
search() { curl -s -m 30 $API/$T/_search -H 'Content-Type: application/json' -d "{\"size\":0,\"track_total_hits\":true,\"query\":{\"match\":{\"msg\":\"$1\"}}}" | jq -r '.hits.total.value // .error' 2>/dev/null; }
until_is() { for _ in $(seq "$3"); do [ "$($1)" = "$2" ] && return; sleep 2; done; }
produce() { seq "$1" "$2" | sed 's/.*/{"n":&,"msg":"payment accepted"}/' | kcat -P -b $B -t $T -X acks=all; }
start_node() {
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DR_UPLOAD_INTERVAL_SECS=$2 CHRONIK_OFFSET_RESERVE_SETTLE_SECS=5 CHRONIK_COLUMNAR_USE_OBJECT_STORE=true \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX S3_REGION=us-east-1 \
    S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true "$BIN" start --data-dir "$D" > "$LOG-$1.log" 2>&1 &
  pid=$!
  for _ in $(seq 120); do curl -fsS -m 2 $API/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "FAIL: node did not come up ($LOG-$1.log)"; exit 1
}
trap '[ -n "$pid" ] && kill -9 $pid 2>/dev/null; docker rm -f $SW >/dev/null 2>&1' EXIT
check() { # <label> <records>
  expect "$1: records" "$($K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | awk -F: '{s+=$3} END {print s+0}')" "$2"
  expect "$1: fetched" "$(kcat -C -b $B -t $T -o beginning -e -q 2>/dev/null | wc -l)" "$2"
  until_is sql "$2" 15; expect "$1: /_sql count" "$(sql)" "$2"
  until_is "search payment" "$2" 15; expect "$1: search hits" "$(search payment)" "$2"
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1; . tests/cluster/ports_free.sh
docker rm -f $SW >/dev/null 2>&1
docker run -d --rm --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null || { echo "FAIL: could not start SeaweedFS"; exit 1; }
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null
mkdir -p "$(dirname "$LOG")"; wipe

start_node first 2
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true,searchable=true >/dev/null 2>&1
produce 1 40
for _ in $(seq 60); do [ -n "$(keys columnar)" ] && [ -n "$(keys tantivy_indexes)" ] && break; sleep 2; done
sleep 10 # images with the records of those files
echo "  bucket: $(keys '' | sed "s#$PREFIX/##; s#/.*##" | sort | uniq -c | tr -s ' \n' ' ')"
expect "Parquet in the bucket" "$([ -n "$(keys columnar)" ] && echo yes)" yes
expect "search archives in the bucket" "$([ -n "$(keys tantivy_indexes)" ] && echo yes)" yes
check "before" 40
kill -9 $pid; wait $pid 2>/dev/null; pid=

echo "-- killed, data directory lost, restored"
wipe; start_node restored 3600
check "restored" 40

echo "-- 25 more records, graceful stop at once, data directory lost, restored"
sleep 5; produce 41 65
kill $pid; wait $pid 2>/dev/null; pid=
wipe; start_node again 3600
check "after a graceful stop" 65
expect "panics" "$(cat "$LOG"-*.log | grep -ac panicked)" 0
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
