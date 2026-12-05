#!/bin/bash
# Cluster nodes sharing one S3 bucket keep their archives apart, and an archive
# written at the shared prefix by an older version is carried over.
#
# Every node archives every partition it holds, under keys named by topic,
# partition and offsets. In one bucket the three replicas wrote the same keys,
# and a node trimming its archive deleted objects the others still listed. Now
# each node's data lives under <prefix>/node-<id>/; disaster-recovery images
# stay at the shared prefix.
#
#   1. The previous binary (shared layout) archives topic "legacy" on a 3-node
#      cluster into a SeaweedFS bucket: segments at <prefix>/segments/.
#   2. This binary starts on the same data directories: every node adopts the
#      legacy archive into its namespace (marker node-<id>/.layout-v1) and
#      archives a new topic "fresh" only under node-<id>/ (nothing new at the
#      shared segments/ prefix).
#   3. Restart: every record of both topics reads back, from offset 0, values
#      intact (the archived ones from each node's own namespace).
#
# Usage: cluster_shared_bucket.sh <binary> <previous-binary> <label>
# Needs: KAFKA_HOME, kcat, docker (chrislusf/seaweedfs).
set -u
NEW=${1:?binary under test}; OLD=${2:?previous binary (shared layout, v2.21.1 or earlier)}; LABEL=${3:?label}
export CHRONIK_BIN=$OLD
source "$(dirname "$0")/../catalog/lib.sh"
command -v docker >/dev/null || { echo "SKIP: docker not installed"; exit 77; }
S3=http://127.0.0.1:8333; BUCKET=chronik-csb
PREFIX="run-$LABEL-$(date +%s)"
SW=chronik-csb-seaweedfs; N=12000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
keys() { curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/$1" | grep -o '<Key>[^<]*</Key>' | sed 's/<[^>]*>//g'; }
payloads() { seq 0 $((N - 1)) | awk -v t="$1" '{ printf "{\"t\":\"%s\",\"n\":%d,\"pad\":\"%048d\"}\n", t, $1, $1 }'; }
ends() { "$K"/kafka-get-offsets.sh --bootstrap-server "$BOOTS" --topic "$1" 2>/dev/null | awk -F: '{s+=$3} END {print s+0}'; }
consumed() { # topic -> sha of the sorted values read back
  timeout 120 kcat -C -b "$BOOTS" -t "$1" -o beginning -c $N -q -f '%s\n' 2>/dev/null | sort | sha256sum | cut -c1-16
}
archive() { # topic key-prefix: produce, then wait until segments of every partition are in the bucket under key-prefix
  payloads "$1" | kcat -P -b "$BOOTS" -t "$1" -X acks=all 2>/dev/null
  for _ in $(seq 60); do
    [ "$(keys "$2" | grep "\.segment$" | awk -F/ '{print $(NF-1)}' | sort -u | wc -l)" -ge 6 ] && return 0; sleep 3
  done
  echo "  note: $1 not archived under $2 within 3 minutes"
}
start_all() { for n in 1 2 3; do node_start $n || { echo "FAIL: node $n did not start"; exit 1; }; done; sleep 5; }

echo "=== $LABEL (new $NEW, previous $OLD)"
docker rm -f $SW >/dev/null 2>&1
docker run -d --rm --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null \
  || { echo "FAIL: could not start SeaweedFS"; exit 1; }
trap 'cluster_stop; docker rm -f $SW >/dev/null 2>&1' EXIT
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null
export EXTRA_ENV="CHRONIK_WAL_ROTATION_SIZE=100KB CHRONIK_DR_UPLOAD_INTERVAL_SECS=2 OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 \
S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX S3_REGION=us-east-1 S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true"

echo "-- 1. previous binary, shared layout"
cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
sleep 5
for t in legacy fresh; do
  "$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $t --partitions 6 --replication-factor 3 >/dev/null 2>&1
done
sleep 3
archive legacy segments/legacy/
sleep 10
shared_before=$(keys segments/legacy/ | grep -c '\.segment$')
expect "legacy segments at the shared prefix" "$([ "$shared_before" -gt 0 ] && echo yes || echo "no ($shared_before)")" "yes"
expect "legacy: records" "$(ends legacy)" "$N"
cluster_stop

echo "-- 2. this binary on the same data"
BIN=$NEW
start_all
# The copy runs in the background (the broker serves the shared copies meanwhile).
for n in 1 2 3; do
  for _ in $(seq 60); do [ "$(keys node-$n/.layout-v1 | grep -c layout)" = 1 ] && break; sleep 2; done
  expect "node $n adopted the shared archive (marker)" "$(keys node-$n/.layout-v1 | grep -c layout)" "1"
  held=$(keys node-$n/segments/legacy/ | grep -c '\.segment$')
  expect "node $n holds at least the legacy segments" "$([ "$held" -ge "$shared_before" ] && echo yes || echo "no ($held of $shared_before)")" "yes"
done
archive fresh node-1/segments/fresh/
sleep 10
expect "fresh: records" "$(ends fresh)" "$N"
expect "fresh: nothing new at the shared segments/ prefix" "$(keys segments/fresh/ | grep -c '\.segment$')" "0"
per_node=0; for n in 1 2 3; do [ "$(keys node-$n/segments/fresh/ | grep -c '\.segment$')" -gt 0 ] && per_node=$((per_node + 1)); done
expect "fresh: archived in every node's namespace" "$per_node" "3"
expect "disaster-recovery images still shared (one per node)" "$(keys dr/catalog/ | grep -c '\.img$')" "3"

echo "-- 3. restart: everything reads back"
cluster_stop
start_all
want_legacy=$(payloads legacy | sort | sha256sum | cut -c1-16)
want_fresh=$(payloads fresh | sort | sha256sum | cut -c1-16)
expect "legacy read back from 0" "$(consumed legacy)" "$want_legacy"
expect "fresh read back from 0" "$(consumed fresh)" "$want_fresh"
errors=$(cat "$DIR"/logs/node*.log 2>/dev/null | grep -c ' ERROR ')
expect "no ERROR lines" "$errors" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
