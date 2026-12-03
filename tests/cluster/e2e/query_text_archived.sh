#!/bin/bash
# `/_query` text and hybrid search find records that only an archive holds.
#
# Since v2.20 almost every searchable record lives in the archive tier; the hot
# index keeps the newest CHRONIK_HOT_TEXT_MAX_DOCS per partition. `/_query`'s
# text mode and the text side of `/_vector/{topic}/hybrid` read only the hot
# index and the index layouts from before v2.20, so:
#   - `/_query/capabilities` said `text_search: false` for every topic and a
#     text query was refused (400, "No executable nodes");
#   - hybrid found nothing on its text side and ranked by vector alone.
#
# 3-node cluster, a 3-partition searchable + vector topic (mock embedder),
# 3,000 records; the first 20 of each partition carry a planted word, then
# 980 fillers each, so once archived those 60 are out of the hot index
# (CHRONIK_HOT_TEXT_MAX_DOCS=100). `/_search` must count 60 (sanity); `/_query`
# text through each node must return the same 60 records; hybrid must find
# them on its text side.
#
# Usage: query_text_archived.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, curl, jq; builds target/release/mock-embedder.
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
source "$(dirname "$0")/../catalog/lib.sh"
for c in kcat jq curl; do command -v $c >/dev/null || { echo "SKIP: $c not installed"; exit 77; }; done
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
MOCK="$REPO/target/release/mock-embedder"
# tests/mock_embedder is its own workspace, so `-p mock-embedder` from the repo root
# never found it: the check passed only where a hand-built binary already sat.
[ -x "$MOCK" ] || cargo build --release --manifest-path "$REPO/tests/mock_embedder/Cargo.toml" --target-dir "$REPO/target" >/dev/null 2>&1 || { echo "SKIP: cannot build mock-embedder"; exit 77; }
MOCK_PORT=18099; DIMS=64
T=qtext_$$; WORD=zebraquokka; PER=1000; PLANTED=20
ENV="CHRONIK_WAL_ROTATION_SIZE=64KB CHRONIK_HOT_TEXT_MAX_DOCS=100 CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_EMBEDDING_PROVIDER=external CHRONIK_EMBEDDING_ENDPOINT=http://localhost:$MOCK_PORT/embed CHRONIK_EMBEDDING_DIMENSIONS=$DIMS"
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
api() { echo $((6091 + $1)); }
search_count() { curl -s -m 30 -XPOST "localhost:$(api 1)/$T/_search" -H 'Content-Type: application/json' \
  -d "{\"query\":{\"match\":{\"value\":\"$WORD\"}},\"size\":0,\"track_total_hits\":true}" | jq -r '.hits.total.value // 0'; }

echo "=== $LABEL ($CHRONIK_BIN)"
PORT=$MOCK_PORT DIMS=$DIMS "$MOCK" > "$DIR/logs/mock-embedder.log" 2>&1 &
MOCK_PID=$!
trap 'kill $MOCK_PID 2>/dev/null; cluster_stop' EXIT
EXTRA_ENV="$ENV" cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
"$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $T --partitions 3 --replication-factor 3 >/dev/null 2>&1
"$K"/kafka-configs.sh --bootstrap-server "$BOOTS" --alter --entity-type topics --entity-name $T \
  --add-config 'searchable=true,vector.enabled=true,vector.field=$.msg' >/dev/null 2>&1
sleep 5
for p in 0 1 2; do
  { seq 1 $PLANTED | awk -v w=$WORD -v p=$p '{ printf "{\"msg\":\"planted %s record %d in partition %d\"}\n", w, $1, p }'
    seq 1 $((PER - PLANTED)) | awk -v p=$p '{ printf "{\"msg\":\"filler log line %d of partition %d about disk and network\"}\n", $1, p }'
  } | timeout 120 kcat -P -b "$BOOTS" -t $T -p $p -X acks=all 2>/dev/null
done

# The planted records searchable (archived) and out of the hot index.
n=0; for _ in $(seq 60); do n=$(search_count); [ "$n" = $((3 * PLANTED)) ] && break; sleep 3; done
expect "_search finds the planted records" "$n" "$((3 * PLANTED))"
archived=0; for _ in $(seq 60); do
  archived=$(find "$DIR"/data/node*/segments/tantivy_indexes/$T -name '*.tar' 2>/dev/null | wc -l)
  [ "$archived" -ge 3 ] && break; sleep 3
done
expect "archives written" "$( [ "$archived" -ge 3 ] && echo yes || echo "$archived")" "yes"
sleep 10 # hot-index trim after the archive covers the records

expect "capabilities: text_search" \
  "$(curl -s -m 30 "localhost:$(api 1)/_query/capabilities" | jq -r --arg t $T '.[] | select(.topic == $t) | .text_search')" "true"
for node in 1 2 3; do
  r=$(curl -s -m 60 -XPOST "localhost:$(api $node)/_query" -H 'Content-Type: application/json' \
    -d "{\"sources\":[{\"topic\":\"$T\",\"modes\":[\"text\"]}],\"q\":{\"text\":\"$WORD\"},\"k\":200}")
  hits=$(jq -r '[.results[]? | "\(.partition)-\(.offset)"] | unique | length' <<<"$r" 2>/dev/null)
  expect "node$node: /_query text finds the archived records" "${hits:-0}" "$((3 * PLANTED))"
done

# Hybrid: the text side finds them too (vectors need the embedder to catch up).
vec=0; for _ in $(seq 60); do
  vec=$(curl -s -m 10 "localhost:$(api 1)/_vector/$T/stats" | jq -r '.total_vectors // 0'); [ "$vec" -ge $((3 * PER)) ] && break; sleep 3
done
h=$(curl -s -m 60 -XPOST "localhost:$(api 1)/_vector/$T/hybrid" -H 'Content-Type: application/json' \
  -d "{\"query\":\"$WORD\",\"k\":100,\"vector_weight\":0.5}")
expect "hybrid: text side finds the archived records" "$(jq -r '.text_results_count // 0' <<<"$h")" "$((3 * PLANTED))"
expect "panics" "$(panics)" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
