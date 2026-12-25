#!/bin/bash
# The hot vector index holds what the indexer's index does not yet, and
# nothing else.
#
# Records of a vector topic are embedded as they are produced into an
# in-memory index, searched together with the one the indexer fills when it
# archives them. What stayed in it, or was not read from it:
#
#   - A deleted topic's entries stayed. A topic created again under the name
#     answered searches with the old topic's records, never embedded its own
#     at those offsets (the index skips an offset it holds), and the indexer
#     took the old vectors over into its index.
#   - Entries the indexer's index held too were dropped only when a search
#     archive of the partition committed: for a topic that is not searchable
#     never, so each of its partitions kept its newest vectors twice, up to
#     the trim limit (CHRONIK_HOT_VECTOR_MAX_VECTORS, 50,000).
#   - A query with a capital letter (or a space at an end) never read it: the
#     query's embedding was looked up under the query as typed, and is kept
#     under its lowercased form.
#
# One node, fake_embedder (the same text always embeds the same, so a search
# for a record's exact text finds it at distance 0):
#   1. A vector topic, not searchable, 50 records: found at once (hot), also
#      by a query in capitals; then embedded by the indexer and evicted from
#      the hot index.
#   2. The same for a searchable topic.
#   3. The first topic is deleted and created again, 20 other records: each is
#      found at its offset by its own text, none of the old 50 is, before and
#      after the indexer archived them.
#
# Usage: vector_hot_index.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, curl, jq; the fake_embedder example, from
# FAKE_EMBEDDER=<path> or built here.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
for c in kcat jq curl; do command -v $c >/dev/null || { echo "SKIP: $c not installed"; exit 77; }; done
EMB=${FAKE_EMBEDDER:-$REPO/target/release/examples/fake_embedder}
if [ -z "${FAKE_EMBEDDER:-}" ] && command -v cargo >/dev/null; then
  cargo build --release -q -p chronik-embeddings --example fake_embedder >/dev/null 2>&1
fi
[ -x "$EMB" ] || { echo "SKIP: no fake_embedder at $EMB (set FAKE_EMBEDDER)"; exit 77; }
D=tests/cluster/data/vechot-$LABEL; LOG=tests/cluster/logs/vechot-$LABEL
B=localhost:9092; EPORT=18742; DIMS=32; MPORT=13742
TV=vhot_plain; TS=vhot_search; N=50; M=20
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
text() { echo "$1 record $2 for $3"; } # tag, n, topic
produce() { seq 1 "$3" | while read -r i; do text "$2" "$i" "$1"; done | timeout 60 kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null; }
vsearch() { curl -s -m 20 -X POST "localhost:6092/_vector/$1/search" -H 'Content-Type: application/json' -d "{\"query\":\"$2\",\"k\":$3}"; }
vectors() { curl -s -m 10 "localhost:6092/_vector/$1/stats" | jq -r '.total_vectors // 0' 2>/dev/null; }
wait_vectors() { local v=0; for _ in $(seq $(( $3 / 3 ))); do v=$(vectors "$1"); [ "$v" = "$2" ] && break; sleep 3; done; echo "${v:-0}"; }
# Records `tag` 1..n found at offset n-1 by a search for their own text.
found() { # topic, tag, n
  local n=0 i r
  for i in $(seq 1 "$3"); do
    r=$(vsearch "$1" "$(text "$2" "$i" "$1")" 1 | jq -r '.results[0] | select(. != null) | select(.score < 0.0001) | .offset' 2>/dev/null)
    [ "$r" = "$((i - 1))" ] && n=$((n + 1))
  done
  echo $n
}
wait_found() { local f=0; for _ in $(seq 20); do f=$(found "$1" "$2" "$3"); [ "$f" = "$3" ] && break; sleep 1; done; echo "$f"; }
metric() { curl -s -m 10 localhost:$MPORT/metrics | grep -F "$1" | grep -v '^#' | awk '{ print $NF }' | head -1; }
create() { # topic, configs
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" --add-config "$2" >/dev/null 2>&1
  sleep 2
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
"$EMB" $EPORT $DIMS > "$LOG-embedder.log" 2>&1 &
epid=$!
CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$MPORT \
  CHRONIK_EMBEDDING_PROVIDER=external CHRONIK_EMBEDDING_ENDPOINT=http://127.0.0.1:$EPORT/embed \
  CHRONIK_EMBEDDING_DIMENSIONS=$DIMS \
  "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
pid=$!
trap 'kill $pid $epid 2>/dev/null; wait $pid $epid 2>/dev/null' EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done

n=0
for t in $TV $TS; do
  [ $t = $TS ] && cfg=vector.enabled=true,searchable=true || cfg=vector.enabled=true,searchable=false
  echo "-- $t ($cfg): $N records"
  create $t $cfg
  produce $t first $N
  n=$((n + N))
  expect "$t: found as soon as produced (hot index)" "$(wait_found $t first $N)" "$N"
  c=$(vsearch $t "First Record 1 For $t" 5 | jq -r '.results | length' 2>/dev/null)
  expect "$t: a query in capitals reads the hot index too (results)" "${c:-0}" "5"
  expect "$t: embedded by the indexer" "$(wait_vectors $t $N 240)" "$N"
  expect "$t: still found" "$(found $t first $N)" "$N"
  e=0; for _ in $(seq 10); do e=$(metric 'chronik_hot_vector_vectors_total{op="evicted"}'); [ "$e" = "$n" ] && break; sleep 1; done
  expect "hot vectors evicted once the indexer's index holds them (so far)" "$e" "$n"
done

echo "-- $TV deleted and created again: $M other records"
$K/kafka-topics.sh --bootstrap-server $B --delete --topic $TV >/dev/null 2>&1
for _ in $(seq 30); do [ ! -d "$D/vectors/$TV" ] && break; sleep 2; done
expect "old vector index removed" "$( [ -d "$D/vectors/$TV" ] && echo present || echo gone)" "gone"
sleep 3
create $TV vector.enabled=true,searchable=false
produce $TV second $M
expect "new records found at their offsets (hot index)" "$(wait_found $TV second $M)" "$M"
expect "old topic's records found" "$(found $TV first $N)" "0"
expect "new records embedded by the indexer" "$(wait_vectors $TV $M 240)" "$M"
expect "new records found at their offsets (indexer's index)" "$(found $TV second $M)" "$M"
expect "old topic's records found" "$(found $TV first $N)" "0"

expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
