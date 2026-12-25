#!/bin/bash
# A follower truncation cuts the vector index too.
#
# A leader that accepted records its followers never received, and then lost
# the election, discards them when it follows the new leader: WAL, raw
# segments, search archives and Parquet were cut, the vectors were not. The
# node kept the embeddings of records that no longer exist, answered
# `/_vector/{topic}/search` with them, and never embedded the new leader's
# records at those offsets (the index skips an offset it holds), for good:
# the stale vectors went into the next snapshot.
#
# Three nodes, one embedder (fake_embedder: the same text always embeds the
# same, so a search for a record's exact text finds it at distance 0), two
# vector topics led by node 1, 60 committed records each:
#   cold: nodes 2 and 3 are frozen (SIGSTOP), node 1 takes 30 records only it
#         has, archives them and embeds them (the cold index holds them);
#   hot:  the same 30, written just before node 1 is frozen itself, so only
#         its in-memory hot index holds them (and the indexer, whose pass may
#         start as the node thaws, is embedding them when the log is cut).
# Node 1 is frozen, nodes 2 and 3 thawed: they elect, take leadership, and get
# 10 records at the same offsets. Node 1 is thawed and truncates to 60.
#
# On node 1 alone (X-Chronik-Depth: no fan-out), for both topics:
#   - right after the cut, no search for one of the 30 discarded records finds
#     it;
#   - once it has archived the new leader's 10: the index holds 70 vectors,
#     none at or above offset 70, each of the 10 is found at its offset by its
#     own text, none of the 30 is;
#   - the same after node 1 is killed and restarted (the cut is in the
#     snapshot it loads).
#
# Usage: vector_truncation.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, curl, jq; the fake_embedder example, from
# FAKE_EMBEDDER=<path> or built here (cargo build --release -p
# chronik-embeddings --example fake_embedder).
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
source "$(dirname "$0")/../catalog/lib.sh"
for c in kcat jq curl; do command -v $c >/dev/null || { echo "SKIP: $c not installed"; exit 77; }; done
EMB=${FAKE_EMBEDDER:-$ROOT/target/release/examples/fake_embedder}
if [ -z "${FAKE_EMBEDDER:-}" ] && command -v cargo >/dev/null; then
  cargo build --release -q -p chronik-embeddings --example fake_embedder >/dev/null 2>&1
fi
[ -x "$EMB" ] || { echo "SKIP: no fake_embedder at $EMB (set FAKE_EMBEDDER)"; exit 77; }

EPORT=18741; DIMS=32
TC=vtr_cold_$$; TH=vtr_hot_$$
P=60; O=30; W=10
SURVIVORS=localhost:9093,localhost:9094
KT=(-X socket.timeout.ms=6000 -X metadata.request.timeout.ms=6000)
# The frozen followers must stay in sync for as long as node 1 needs to
# archive what only it holds: out of the in-sync set neither is elected.
ENV="CHRONIK_EMBEDDING_PROVIDER=external CHRONIK_EMBEDDING_ENDPOINT=http://127.0.0.1:$EPORT/embed \
CHRONIK_EMBEDDING_DIMENSIONS=$DIMS CHRONIK_REPLICA_LAG_TIME_MAX_MS=600000 CHRONIK_AUTO_LEADER_REBALANCE=false \
CHRONIK_VECTOR_CATCHUP_DELAY_SECS=20 CHRONIK_VECTOR_CATCHUP_INTERVAL_SECS=15"
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
text() { echo "$1 record $2 for $3"; } # tag, n, topic
produce() { # topic, tag, count, acks, brokers
  seq 1 "$3" | while read -r i; do text "$2" "$i" "$1"; done \
    | timeout 90 kcat -P -b "$5" -t "$1" -p 0 -X acks="$4" "${KT[@]}" 2>/dev/null
}
# Node 1's own answer: a forwarded request is not fanned out.
vsearch() { # topic, query, k
  curl -s -m 20 -X POST "localhost:6092/_vector/$1/search" -H 'Content-Type: application/json' \
    -H 'X-Chronik-Depth: 1' -d "{\"query\":\"$2\",\"k\":$3}"
}
vectors() { curl -s -m 10 "localhost:6092/_vector/$1/stats" | jq -r '.total_vectors // 0' 2>/dev/null; }
wait_vectors() { # topic, want, seconds
  local v=0
  for _ in $(seq $(( $3 / 3 ))); do v=$(vectors "$1"); [ "$v" = "$2" ] && break; sleep 3; done
  echo "${v:-0}"
}
# How many of the records `tag` 1..n a search for their own text finds (at
# distance 0); with `base`, only at the offset the record was given.
found() { # topic, tag, n, [base offset]
  local n=0 i r
  for i in $(seq 1 "$3"); do
    r=$(vsearch "$1" "$(text "$2" "$i" "$1")" 1 | jq -r '.results[0] | select(. != null) | select(.score < 0.0001) | .offset' 2>/dev/null)
    [ -z "$r" ] && continue
    [ -n "${4:-}" ] && [ "$r" != "$(( $4 + i - 1 ))" ] && continue
    n=$((n + 1))
  done
  echo $n
}
highest() { vsearch "$1" "$(text prefix 1 "$1")" 500 | jq -r '[.results[]?.offset] | max // -1' 2>/dev/null; }
leader() { kcat -L -b "$2" -t "$1" "${KT[@]}" 2>/dev/null | grep -o 'partition 0, leader [0-9]*' | grep -o '[0-9]*$'; }
cuts() { sed 's/\x1b\[[0-9;]*m//g' "$DIR/logs/node1.log" | grep -c "$1-0: truncated to $P "; }
thaw() { for n in 1 2 3; do p=$(node_pid $n); [ -n "$p" ] && kill -CONT "$p" 2>/dev/null; done; }
settled() { # label: what node 1 holds of each topic once it has archived the new leader's records
  for t in $TC $TH; do
    expect "$1: $t vectors on node 1" "$(wait_vectors $t $((P + W)) 240)" "$((P + W))"
    expect "$1: $t highest offset in the index" "$(highest $t)" "$((P + W - 1))"
    expect "$1: $t new leader's records found at their offsets" "$(found $t winner $W $P)" "$W"
    expect "$1: $t discarded records still found" "$(found $t orphan $O)" "0"
  done
}

echo "=== $LABEL ($CHRONIK_BIN)"
"$EMB" $EPORT $DIMS > "$DIR/logs/vtr-embedder.log" 2>&1 &
EPID=$!
trap 'thaw; kill $EPID 2>/dev/null; cluster_stop' EXIT
EXTRA_ENV="$ENV" cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
for t in $TC $TH; do
  "$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $t --replica-assignment 1:2:3 >/dev/null 2>&1
done
"$K"/kafka-configs.sh --bootstrap-server "$BOOTS" --alter --entity-type topics --entity-name $TC \
  --add-config vector.enabled=true >/dev/null 2>&1
"$K"/kafka-configs.sh --bootstrap-server "$BOOTS" --alter --entity-type topics --entity-name $TH \
  --add-config vector.enabled=true,searchable=false >/dev/null 2>&1
sleep 5
expect "node 1 leads both topics" "$(leader $TC localhost:9092)$(leader $TH localhost:9092)" "11"

echo "-- $P committed records per topic, embedded on node 1"
for t in $TC $TH; do produce $t prefix $P all "$BOOTS"; done
for t in $TC $TH; do expect "$t vectors on node 1" "$(wait_vectors $t $P 240)" "$P"; done
for t in $TC $TH; do
  expect "$t end offset on every node" \
    "$(for b in 9092 9093 9094; do kcat -Q -b localhost:$b -t $t:0:-1 "${KT[@]}" 2>/dev/null | grep -o '[0-9]*$'; done | paste -sd,)" "$P,$P,$P"
done

echo "-- nodes 2 and 3 frozen; $O records only node 1 has"
for n in 2 3; do kill -STOP "$(node_pid $n)"; done
sleep 2
produce $TC orphan $O 1 localhost:9092
expect "$TC: node 1 archived and embedded them" "$(wait_vectors $TC $((P + O)) 240)" "$((P + O))"
produce $TH orphan $O 1 localhost:9092
h=0; for _ in $(seq 20); do h=$(found $TH orphan $O $P); [ "$h" = "$O" ] && break; sleep 1; done
expect "$TH: node 1 finds them (hot index)" "$h" "$O"
expect "$TC: node 1 finds them (cold index)" "$(found $TC orphan $O $P)" "$O"

echo "-- node 1 frozen, nodes 2 and 3 thawed: they take over and get $W records at the same offsets"
kill -STOP "$(node_pid 1)"
for n in 2 3; do kill -CONT "$(node_pid $n)"; done
moved=0
for _ in $(seq 90); do
  lc=$(leader $TC localhost:9093); lh=$(leader $TH localhost:9093)
  case "$lc$lh" in 22|23|32|33) moved=1; break;; esac
  sleep 2
done
expect "leadership moved off node 1" "$moved" "1"
[ $moved = 1 ] || { echo "RESULT $LABEL: FAIL (no divergence to test)"; exit 1; }
for t in $TC $TH; do produce $t winner $W all "$SURVIVORS"; done
for t in $TC $TH; do
  expect "$t end offset on the new leader" "$(kcat -Q -b localhost:9093 -t $t:0:-1 "${KT[@]}" 2>/dev/null | grep -o '[0-9]*$')" "$((P + W))"
done

echo "-- node 1 thawed: it follows, and cuts its log at $P"
touch "$DIR/data/vtr-cut-$LABEL"
kill -CONT "$(node_pid 1)"
cut=0
for _ in $(seq 90); do [ "$(cuts $TC)" -ge 1 ] && [ "$(cuts $TH)" -ge 1 ] && { cut=1; break; }; sleep 2; done
expect "node 1 truncated both topics to $P" "$cut" "1"
[ $cut = 1 ] || { echo "RESULT $LABEL: FAIL (node 1 did not truncate)"; exit 1; }
for t in $TC $TH; do expect "right after the cut: $t discarded records still found" "$(found $t orphan $O)" "0"; done
settled "after the cut"
for t in $TC $TH; do
  got=$(timeout 60 kcat -C -b localhost:9092 -t $t -p 0 -o beginning -e -q "${KT[@]}" 2>/dev/null \
    | awk '{ n[$1]++ } END { printf "prefix=%d winner=%d orphan=%d", n["prefix"], n["winner"], n["orphan"] }')
  expect "$t records read through node 1" "$got" "prefix=$P winner=$W orphan=0"
done

echo "-- node 1 killed and restarted"
# What a restart loads is the snapshot. Wait for one written since the cut:
# the cut writes it; without it, the next periodic one (every 300 s).
snap=0
for _ in $(seq 110); do
  n=$(find "$DIR/data/node1/vectors/$TC" "$DIR/data/node1/vectors/$TH" -name '0.idx' -newer "$DIR/data/vtr-cut-$LABEL" 2>/dev/null | wc -l)
  [ "$n" = 2 ] && { snap=1; break; }
  sleep 3
done 2>/dev/null
expect "node 1 wrote both snapshots after the cut" "$snap" "1"
node_kill 1
EXTRA_ENV="$ENV" node_start 1 || { echo "  FAIL node 1 did not restart"; fail=1; }
for _ in $(seq 60); do
  [ "$(curl -s -m 5 "localhost:6092/_vector/$TC/stats" | jq -r '.loading' 2>/dev/null)" = false ] && break; sleep 2
done
settled "after a restart"

expect "panics" "$(panics)" "0"
rm -f "$DIR/data/vtr-cut-$LABEL"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
