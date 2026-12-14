#!/bin/bash
# Archives on S3 are searched by byte range, with the same answers as when
# they were downloaded whole.
#
# Up to v2.22.2 a search on a remote store downloaded every archive it opened
# whole into the search cache (gigabytes for a query needing kilobytes, and a
# 4 GB cache that could not hold a large topic). Archives now end with a
# hotcache (file layout plus what opening the index reads) and a search reads
# only the ranges Tantivy asks for.
#
# 400,000 log-shaped JSON records over 3 partitions on a single node whose
# object store is SeaweedFS. Once archived, the local copies are removed and
# the same queries run twice, after a restart each: whole downloads
# (CHRONIK_SEARCH_RANGE_READS=never) and range reads (the default). The
# answers must match exactly; only the second makes ranged reads, and a term
# query reads a small part of what the archives hold.
#
# Usage: search_s3_ranges.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
command -v kcat >/dev/null || { echo "SKIP: kcat not installed"; exit 77; }
command -v docker >/dev/null || { echo "SKIP: docker not installed"; exit 77; }
D=tests/cluster/data/s3ranges-$LABEL; LOG=tests/cluster/logs/s3ranges-$LABEL
B=localhost:9092; T=s3ranges; N=400000; PARTS=3; METRICS=localhost:13999
S3=http://127.0.0.1:8333; BUCKET=chronik-s3ranges
PREFIX="run-$LABEL-$(date +%s)"
SW=chronik-s3ranges-seaweedfs
WORK=$(mktemp -d)
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
list() { curl -s "$S3/$BUCKET?list-type=2&max-keys=10000&prefix=$PREFIX/" | sed 's/<Contents>/\n/g'; }
archive_count() { list | grep -c '\.tar</Key>'; }
archive_bytes() { list | grep '\.tar</Key>' | grep -o '<Size>[0-9]*' | grep -o '[0-9]*' | awk '{s+=$1} END {print s+0}'; }
metric() { curl -s "$METRICS/metrics" | awk -v m="$1" '$1 == m {print $2}'; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
docker rm -f $SW >/dev/null 2>&1
docker run -d --rm --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null \
  || { echo "FAIL: could not start SeaweedFS"; exit 1; }
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null

rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
start_node() { # <log suffix> [env...]
  local suffix=$1; shift
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_WAL_ROTATION_SIZE=8MB CHRONIK_DEFAULT_SEARCHABLE=true \
    CHRONIK_METRICS_PORT=13999 CHRONIK_SEARCH_RESULT_CACHE_BYTES=0 \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX \
    S3_REGION=us-east-1 S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true \
    "$@" "$BIN" start --data-dir "$D" > "$LOG-$suffix.log" 2>&1 &
  pid=$!
  for _ in $(seq 120); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "FAIL: node did not come up ($LOG-$suffix.log)"; return 1
}
stop_node() { kill $pid; wait $pid 2>/dev/null; }
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null; docker rm -f $SW >/dev/null 2>&1; rm -rf "$WORK"' EXIT
start_node load || exit 1

$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions $PARTS --replication-factor 1 >/dev/null 2>&1
sleep 2
awk -v n=$N 'BEGIN {
  split("failed to place order|connection refused by upstream|charge card failed|payment charged ok|cache miss for user|request served", b, "|")
  split("frontend|frontend-proxy|payment|checkout|cart", s, "|")
  for (i = 0; i < n; i++)
    printf "{\"Body\":\"%s %d\",\"ServiceName\":\"%s\",\"SeverityNumber\":%d,\"Timestamp\":%d}\n", b[i % 6 + 1], i % 97, s[int(i / 6) % 5 + 1], i % 24, 1758585600000 + i * 1000
}' > "$WORK/all"
for p in $(seq 0 $((PARTS - 1))); do
  awk -v p=$p -v n=$PARTS 'NR % n == p' "$WORK/all" | kcat -P -b $B -t $T -p $p -X acks=all 2>/dev/null
done
expect "end offsets" "$($K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | awk -F: '{s+=$3} END {print s}')" "$N"

# Archived: one per partition at least, and no new one for 20 s.
last=-1; stable=0
for _ in $(seq 90); do
  n=$(archive_count)
  if [ "$n" -ge $PARTS ] && [ "$n" = "$last" ]; then stable=$((stable + 1)); else stable=0; fi
  [ $stable -ge 4 ] && break
  last=$n; sleep 5
done
total_bytes=$(archive_bytes)
echo "  archives on S3: $(archive_count), $total_bytes bytes"
expect "archived to S3" "$([ "$(archive_count)" -ge $PARTS ] && echo yes || echo no)" "yes"
stop_node

QUERIES=(
  'term|{"query":{"match":{"Body":"refused"}},"size":10}'
  'phrase|{"query":{"match_phrase":{"Body":"charge card failed"}},"size":5}'
  'keyword filter|{"query":{"bool":{"must":[{"match":{"Body":"failed"}}],"filter":[{"term":{"ServiceName.keyword":"payment"}}]}},"size":5,"track_total_hits":true}'
  'range count|{"query":{"range":{"SeverityNumber":{"gte":5,"lte":9}}},"size":0,"track_total_hits":true}'
  'terms agg|{"size":0,"aggs":{"svc":{"terms":{"field":"ServiceName.keyword","size":10}}}}'
  'sort|{"query":{"match":{"Body":"served"}},"sort":[{"Timestamp":"desc"}],"size":5}'
  'match_all|{"query":{"match_all":{}},"size":3}'
  'wildcard|{"query":{"wildcard":{"Body":"*nnec*"}},"size":0,"track_total_hits":true}'
)
run_queries() { # <out dir>
  mkdir -p "$1"
  for q in "${QUERIES[@]}"; do
    name=${q%%|*}; body=${q#*|}
    curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' -d "$body" \
      | sed -E 's/"took":[0-9]+//' > "$1/$name"
  done
}

# Whole downloads.
rm -rf "$D/segments" "$D/search-cache"
start_node whole CHRONIK_SEARCH_RANGE_READS=never CHRONIK_HOT_TEXT_ENABLED=false || exit 1
sleep 5
run_queries "$WORK/whole"
expect "ranged reads when downloading whole" "$(metric chronik_search_remote_reads_total)" "0"
stop_node

# Range reads.
rm -rf "$D/segments" "$D/search-cache"
start_node ranged CHRONIK_HOT_TEXT_ENABLED=false || exit 1
sleep 5
b0=$(metric chronik_search_remote_read_bytes_total); b0=${b0:-0}
curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' \
  -d '{"query":{"match":{"Body":"refused"}},"size":10}' > /dev/null
b1=$(metric chronik_search_remote_read_bytes_total); b1=${b1:-0}
echo "  a term query read $((b1 - b0)) of $total_bytes archive bytes"
expect "a term query reads under a fifth of the archives" "$([ $((b1 - b0)) -gt 0 ] && [ $(((b1 - b0) * 5)) -lt "$total_bytes" ] && echo yes || echo no)" "yes"
run_queries "$WORK/ranged"
reads=$(metric chronik_search_remote_reads_total)
echo "  ranged reads: ${reads:-none}, $(metric chronik_search_remote_read_bytes_total) bytes"
expect "ranged reads made" "$([ "${reads:-0}" -gt 0 ] && echo yes || echo no)" "yes"
expect "nothing downloaded into the search cache" "$(find "$D/search-cache" -type f 2>/dev/null | wc -l)" "0"

for q in "${QUERIES[@]}"; do
  name=${q%%|*}
  hits=$(grep -o '"total":{"value":[0-9]*' "$WORK/whole/$name" | grep -o '[0-9]*$')
  expect "$name: answers something" "$([ -s "$WORK/whole/$name" ] && ! grep -q '"error"' "$WORK/whole/$name" && [ "${hits:-0}" -gt 0 ] && echo yes || echo no)" "yes"
  expect "$name: same answer by range ($hits hits)" "$(cmp -s "$WORK/whole/$name" "$WORK/ranged/$name" && echo same || echo differs)" "same"
done
expect "panics" "$(cat "$LOG"-*.log | grep -c panicked)" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
