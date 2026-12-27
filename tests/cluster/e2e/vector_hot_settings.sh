#!/bin/bash
# A record of a vector topic is found by vector search from the moment it is
# acknowledged, embedded from the text and with the model the topic names,
# whether it is still in the hot (near-real-time) index or already in the
# indexer's, and after a restart.
#
# What went wrong up to v2.23.11:
#   A. The hot path embedded the whole value whatever `vector.field` said, with
#      the server's model whatever `vector.embedding.model` said; queries used
#      the server's model too. A topic embedding a JSON field was never found
#      by that field's text: the indexer took the hot vector over as it was;
#      a topic naming a model was not found once the indexer embedded its
#      records itself (with that model).
#   B. Hot vectors were dropped before the indexer's index held them: on a
#      searchable topic when the search archive committed (before the
#      embedding step that reuses them, which then called the embedder), and
#      on any topic past CHRONIK_HOT_VECTOR_MAX_VECTORS.
#   C. A graceful stop embedded what was hot into the indexer's index but did
#      not save it: after a restart those records were not found until the
#      vector catch-up ran (180 s after boot, then every 600 s).
#
# One node, fake_embedder (the same text and model always embed the same, and
# another model embeds it differently; a search for a record's exact text
# finds it at distance 0). The vector catch-up is held off, so nothing repairs
# behind the checks.
#   1. vhs_field (vector.field=$.msg): JSON records found by their `msg` text
#      while hot and once the indexer embedded them.
#   2. vhs_model (vector.embedding.model=other-model): the same; and
#      vhs_model_cold (also vector.hot.enabled=false), embedded by the
#      indexer alone.
#   3. vhs_search (searchable), 600 records: the embedder goes down once the
#      hot index has them; all still found after the indexer archived them.
#   4. Restart with CHRONIK_HOT_VECTOR_MAX_VECTORS=10. vhs_trim: 50 records,
#      all found (more than the cap the indexer's index does not hold yet).
#   5. vhs_restart: 8 records found while hot; graceful stop, start: they and
#      every earlier topic's records found as soon as the broker serves.
#   6. vhs_alter: vector.field changed while records flow: records produced
#      after the change are found by the new field at once.
#   7. vhs_euc_a / vhs_euc_b: euclidean by vector.hnsw.metric / vector.index.metric;
#      a record scores the same while hot and once indexed, in both topics.
#
# Usage: vector_hot_settings.sh <binary> <label>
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
D=tests/cluster/data/vechs-$LABEL; LOG=tests/cluster/logs/vechs-$LABEL
B=localhost:9092; EPORT=18743; DIMS=32; MPORT=13743; DOWN=$D/embedder-down
N=20; S=600; R=8
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
text() { echo "$1 record $2 for $3"; } # tag, n, topic
produce() { # topic, tag, count, [json]
  seq 1 "$3" | while read -r i; do
    if [ -n "${4:-}" ]; then printf '{"msg":"%s","n":%d}\n' "$(text "$2" "$i" "$1")" "$i"
    else text "$2" "$i" "$1"; fi
  done | timeout 60 kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null
}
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
wait_found() { local f=0; for _ in $(seq "${4:-20}"); do f=$(found "$1" "$2" "$3"); [ "$f" = "$3" ] && break; sleep 1; done; echo "$f"; }
create() { # topic, configs
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" --add-config "$2" >/dev/null 2>&1
  sleep 2
}
# Lines of the server log naming both a message and a topic.
logged() { sed 's/\x1b\[[0-9;]*m//g' "$LOG-server.log" | grep -F "$1" | grep -c "topic=$2\b"; }
pid=
start() { # extra env...
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$MPORT \
    CHRONIK_EMBEDDING_PROVIDER=external CHRONIK_EMBEDDING_ENDPOINT=http://127.0.0.1:$EPORT/embed \
    CHRONIK_EMBEDDING_DIMENSIONS=$DIMS CHRONIK_VECTOR_CATCHUP_DELAY_SECS=3600 "$@" \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  return 1
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
"$EMB" $EPORT $DIMS --fail-file "$DOWN" > "$LOG-embedder.log" 2>&1 &
epid=$!
trap 'kill $pid $epid 2>/dev/null; wait $pid $epid 2>/dev/null' EXIT
start || { echo "FAIL: server did not start"; exit 1; }

echo "-- 1. vhs_field (vector.field=\$.msg): $N JSON records"
create vhs_field 'vector.enabled=true,searchable=false,vector.field=$.msg'
produce vhs_field f $N json
expect "found by the field's text as soon as produced (hot index)" "$(wait_found vhs_field f $N)" "$N"
expect "embedded by the indexer" "$(wait_vectors vhs_field $N 240)" "$N"
expect "found by the field's text (indexer's index)" "$(found vhs_field f $N)" "$N"

echo "-- 2. vhs_model (vector.embedding.model=other-model): $N records"
create vhs_model vector.enabled=true,searchable=false,vector.embedding.model=other-model
produce vhs_model m $N
expect "found as soon as produced (hot index)" "$(wait_found vhs_model m $N)" "$N"
expect "embedded by the indexer" "$(wait_vectors vhs_model $N 240)" "$N"
expect "found (indexer's index)" "$(found vhs_model m $N)" "$N"
echo "   vhs_model_cold (the same, vector.hot.enabled=false: only the indexer embeds)"
create vhs_model_cold vector.enabled=true,searchable=false,vector.embedding.model=other-model,vector.hot.enabled=false
produce vhs_model_cold c $N
expect "embedded by the indexer" "$(wait_vectors vhs_model_cold $N 240)" "$N"
expect "found (indexer's index)" "$(found vhs_model_cold c $N)" "$N"

echo "-- 3. vhs_search (searchable): $S records, embedder down before the indexer runs"
create vhs_search vector.enabled=true,searchable=true
produce vhs_search s $S
expect "found as soon as produced (hot index)" "$(wait_found vhs_search s $S)" "$S"
touch "$DOWN"
for _ in $(seq 80); do
  [ "$(( $(logged 'Embedding pipeline completed' vhs_search) + $(logged 'Created Tantivy index' vhs_search) ))" -ge 2 ] && break
  sleep 3
done
expect "archived and the embedding step ran" "$(logged 'Created Tantivy index' vhs_search)$(logged 'Embedding pipeline completed' vhs_search)" "11"
expect "found once archived, with the embedder down" "$(found vhs_search s $S)" "$S"
rm -f "$DOWN"

echo "-- 4. restart with CHRONIK_HOT_VECTOR_MAX_VECTORS=10; vhs_trim: 50 records"
kill -TERM $pid; wait $pid
start CHRONIK_HOT_VECTOR_MAX_VECTORS=10 || { echo "FAIL: server did not restart"; exit 1; }
create vhs_trim vector.enabled=true,searchable=false
produce vhs_trim t 50
expect "found as soon as produced, past the cap" "$(wait_found vhs_trim t 50)" "50"
sleep 3
expect "still found after the trim timer ran" "$(found vhs_trim t 50)" "50"

echo "-- 5. vhs_restart: $R records (under the cap), graceful stop, start"
create vhs_restart vector.enabled=true,searchable=false
produce vhs_restart r $R
expect "found as soon as produced (hot index)" "$(wait_found vhs_restart r $R)" "$R"
kill -TERM $pid; wait $pid
expect "graceful stop" "$?" "0"
start CHRONIK_HOT_VECTOR_MAX_VECTORS=10 || { echo "FAIL: server did not restart"; exit 1; }
expect "vhs_restart found after the restart" "$(wait_found vhs_restart r $R 30)" "$R"
expect "vhs_trim found after the restart" "$(found vhs_trim t 50)" "50"
expect "vhs_field found after the restart" "$(found vhs_field f $N)" "$N"
expect "vhs_search found after the restart" "$(found vhs_search s $S)" "$S"

echo "-- 6. vhs_alter: vector.field changed from \$.msg to \$.alt while records flow"
# Up to v2.23.11 the produce path kept a topic's vector settings for 60 s
# after a change: records produced meanwhile were embedded from the old field,
# and the indexer took those vectors over.
produce_alt() { # tag, count: the text under `alt`, something else under `msg`
  seq 1 "$2" | while read -r i; do
    printf '{"msg":"unrelated %s %d","alt":"%s"}\n' "$1" "$i" "$(text "$1" "$i" vhs_alter)"
  done | timeout 60 kcat -P -b $B -t vhs_alter -p 0 -X acks=1 2>/dev/null
}
create vhs_alter 'vector.enabled=true,searchable=false,vector.field=$.msg'
produce vhs_alter a $N json
expect "found by \$.msg before the change" "$(wait_found vhs_alter a $N)" "$N"
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name vhs_alter \
  --add-config 'vector.field=$.alt' >/dev/null 2>&1
sleep 1
produce_alt b $N
found_b() { local n=0 i r o
  for i in $(seq 1 $N); do o=$((N + i - 1))
    r=$(vsearch vhs_alter "$(text b "$i" vhs_alter)" 1 | jq -r '.results[0] | select(. != null) | select(.score < 0.0001) | .offset' 2>/dev/null)
    [ "$r" = "$o" ] && n=$((n + 1))
  done; echo $n; }
f=0; for _ in $(seq 20); do f=$(found_b); [ "$f" = "$N" ] && break; sleep 1; done
expect "records after the change found by \$.alt as soon as produced" "$f" "$N"
expect "embedded by the indexer" "$(wait_vectors vhs_alter $((2 * N)) 240)" "$((2 * N))"
expect "records after the change found by \$.alt (indexer's index)" "$(found_b)" "$N"

echo "-- 7. euclidean topics: vhs_euc_a (vector.hnsw.metric), vhs_euc_b (vector.index.metric)"
# Fewer records than the hot cap set at step 4 (10): more would make the
# indexer embed them at once, and the first search would not read the hot index.
E=8
# Up to v2.23.11 hot vectors were always scored by cosine, so a euclidean
# topic's fresh records scored on another scale than its indexed ones; and
# the documented name, vector.index.metric, was not read at all.
for t in vhs_euc_a vhs_euc_b; do
  m=hnsw; [ $t = vhs_euc_b ] && m=index
  create $t "vector.enabled=true,searchable=false,vector.$m.metric=euclidean"
  seq 1 $E | sed 's/^/metric probe record /' | timeout 60 kcat -P -b $B -t $t -p 0 -X acks=1 2>/dev/null
done
# offset:score of every record for one query, sorted by offset.
scores() { vsearch "$1" "metric probe query" $E | jq -r '.results[] | "\(.offset):\(.score)"' 2>/dev/null | sort -n; }
same_scores() { # two score lists, offsets equal, scores within 0.1%
  awk -F: 'NR==FNR { a[$1]=$2; next } ($1 in a) { d=a[$1]-$2; if (d<0) d=-d; m=a[$1]<0?-a[$1]:a[$1]; if (d <= 0.001*m+1e-6) n++ } END { print n+0 }' <(echo "$1") <(echo "$2"); }
wait_found_n() { local c=0; for _ in $(seq 20); do c=$(scores "$1" | grep -c .); [ "$c" = "$E" ] && break; sleep 1; done; echo $c; }
expect "vhs_euc_a: every record found while hot" "$(wait_found_n vhs_euc_a)" "$E"
hot_a=$(scores vhs_euc_a)
expect "vhs_euc_a: none indexed yet when searched while hot" "$(vectors vhs_euc_a)" "0"
expect "vhs_euc_a embedded by the indexer" "$(wait_vectors vhs_euc_a $E 240)" "$E"
expect "vhs_euc_b embedded by the indexer" "$(wait_vectors vhs_euc_b $E 240)" "$E"
# A restart starts the hot index empty: what is searched next is the indexed vectors only.
kill -TERM $pid; wait $pid
start CHRONIK_HOT_VECTOR_MAX_VECTORS=10 || { echo "FAIL: server did not restart"; exit 1; }
expect "vhs_euc_a: every record found once indexed" "$(wait_found_n vhs_euc_a)" "$E"
expect "vhs_euc_b: every record found once indexed" "$(wait_found_n vhs_euc_b)" "$E"
cold_a=$(scores vhs_euc_a); cold_b=$(scores vhs_euc_b)
expect "vhs_euc_a: a record scores the same while hot and once indexed" "$(same_scores "$hot_a" "$cold_a")" "$E"
expect "vhs_euc_b (documented name) scores as vhs_euc_a" "$(same_scores "$cold_a" "$cold_b")" "$E"

expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
