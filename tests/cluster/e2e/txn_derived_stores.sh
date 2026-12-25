#!/bin/bash
# /_sql, /_search and /_vector show what a read_committed consumer is given.
#
# Up to v2.23.10 the stores derived from the log (the SQL hot buffer and
# Parquet, the hot text index and the search archives) took every batch of
# it: one committed and one aborted transaction of 10 records each plus 2
# plain records were 12 records to a read_committed consumer and 24 rows and
# hits (the 10 aborted records and the 2 transaction markers on top), fresh
# and archived.
#
# Each check compares the offsets /_sql returns and the offsets /_search
# returns with the offsets a read_committed consumer of the stock Java client
# reads, and their counts:
#   1. fresh: a committed and an aborted transaction and plain records;
#   2. a transaction still open: neither its records nor the plain ones
#      written after it show; they do once it commits;
#   3. another one that aborts: only the plain records written after it show;
#   4. a transaction open across a restart, then aborted by the broker at its
#      timeout;
#   5. everything archived (no WAL left), after a restart;
#   6. segments archived while the broker runs, with a transaction open
#      across them, and after a reindex.
#
# A second topic with a vector index (and a local embedder,
# crates/chronik-embeddings/examples/fake_embedder.rs) goes through 1 to 5:
# a vector search for everything returns the consumer's offsets.
#
# Usage: txn_derived_stores.sh <binary> <label>
# Needs: KAFKA_HOME (and its JDK), kcat, jq; the fake_embedder example (built
# here when cargo is present).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/txnview-$LABEL; LOG=tests/cluster/logs/txnview-$LABEL
B=localhost:9092; T=txnview; TV=txnvec; EPORT=18733; DIMS=8
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
# same <what> <offsets> <offsets wanted>: two comma lists, shown by their size.
same() {
  local n; n=$(tr ',' '\n' <<<"$3" | grep -c .)
  if [ "$2" = "$3" ]; then echo "  ok   $1: the consumer's $n offsets"
  else
    local got extra missing
    got=$(tr ',' '\n' <<<"$2" | grep -c .)
    extra=$(comm -23 <(tr ',' '\n' <<<"$2" | sort) <(tr ',' '\n' <<<"$3" | sort) | sort -n | head -5 | paste -sd, -)
    missing=$(comm -13 <(tr ',' '\n' <<<"$2" | sort) <(tr ',' '\n' <<<"$3" | sort) | sort -n | head -5 | paste -sd, -)
    echo "  FAIL $1: $got offsets, the consumer reads $n (not the consumer's: ${extra:-none}; missing: ${missing:-none})"; fail=1
  fi
}
txn() { timeout 300 java -cp "$KAFKA_HOME/libs/*" tests/cluster/e2e/TxnTool.java "$1" $B "${@:2}" 2>>"$LOG-tool.err"; }
view_tool() { timeout 300 java -cp "$KAFKA_HOME/libs/*" tests/cluster/e2e/TxnViewTool.java "$1" $B "${@:2}" 2>>"$LOG-tool.err"; }
val() { grep "^$1=" <<<"$2" | head -1 | cut -d= -f2-; }
plain() { # prefix count: records outside any transaction
  for i in $(seq 0 $(($2 - 1))); do printf '%s%d\t{"k":"%s%d"}\n' "$1" $i "$1" $i; done \
    | kcat -P -b $B -t $T -p 0 -K '\t' -X acks=all 2>>"$LOG-tool.err"
}
GATES=$(mktemp -d)
declare -A HELD
# ended <tid> <n> <prefix> <commit|abort>: one whole transaction.
ended() { touch "$GATES/$1"; rm -f "$GATES/$1.sent"; view_tool held $T "$1" "$2" "$3" "$4" "$GATES/$1" >/dev/null; rm -f "$GATES/$1" "$GATES/$1.sent"; }
# open <tid> <n> <prefix> <commit|abort>: a transaction left open until `finish <tid>`.
open() {
  rm -f "$GATES/$1" "$GATES/$1.sent"
  view_tool held $T "$1" "$2" "$3" "$4" "$GATES/$1" >/dev/null &
  HELD[$1]=$!
  for _ in $(seq 120); do [ -e "$GATES/$1.sent" ] && return 0; sleep 0.5; done
  echo "  FAIL transaction $1 did not write its records"; fail=1
}
finish() { touch "$GATES/$1"; wait "${HELD[$1]}"; rm -f "$GATES/$1" "$GATES/$1.sent"; }

sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:100000}')"; }
sql_offsets() { sql "SELECT _offset FROM $T ORDER BY _offset" | jq -r '[.rows[]?._offset] | join(",")'; }
sql_count() { sql "SELECT COUNT(*) AS c FROM $T" | jq -r '.rows[0].c // "err"'; }
search() { curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' -d "$1"; }
search_offsets() {
  search '{"query":{"match_all":{}},"size":10000,"sort":[{"offset":"asc"}]}' | jq -r '[.hits.hits[]?._source.offset] | join(",")'
}
search_total() { search '{"query":{"match_all":{}},"size":0,"track_total_hits":true}' | jq -r '.hits.total.value // "err"'; }
# on <topic> <command...>: the helpers above and below, on another topic.
on() { local T=$1; shift; "$@"; }
vector_offsets() {
  curl -s -m 30 -X POST "localhost:6092/_vector/$TV/search" -H 'Content-Type: application/json' -d '{"query":"k","k":500}' \
    | jq -r '[.results[]?.offset] | sort | map(tostring) | join(",")'
}

# view <what> <the consumer's records by prefix>: /_sql and /_search against
# a read_committed consumer. Waits first for both to reach the consumer's
# count (the SQL hot buffer refreshes every second) or for `SETTLE` seconds;
# records that must not show are given `QUIET` seconds to show.
SETTLE=20; QUIET=4
view() {
  local out want n
  out=$(view_tool offsets $T committed); want=$(val offsets "$out"); n=$(val count "$out")
  expect "$1: a read_committed consumer reads" "$(val read "$out")" "$2"
  sleep $QUIET
  for _ in $(seq $SETTLE); do
    [ "$(sql_count)" = "$n" ] && [ "$(search_total)" = "$n" ] && break
    sleep 1
  done
  same "$1: /_sql rows" "$(sql_offsets)" "$want"
  expect "$1: /_sql COUNT(*)" "$(sql_count)" "$n"
  same "$1: /_search hits" "$(search_offsets)" "$want"
  expect "$1: /_search total" "$(search_total)" "$n"
}
# vview <what> <the consumer's records by prefix> [seconds]: the same for
# /_vector on the vector topic. After a restart the vectors of the records
# the stop archived come from the vector catch-up, which gets `seconds`.
vview() {
  local out want
  out=$(view_tool offsets $TV committed); want=$(val offsets "$out")
  expect "$1: a read_committed consumer of the vector topic reads" "$(val read "$out")" "$2"
  sleep $QUIET
  for _ in $(seq ${3:-$SETTLE}); do [ "$(vector_offsets)" = "$want" ] && break; sleep 1; done
  same "$1: /_vector hits" "$(vector_offsets)" "$want"
}

pid=
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_WAL_ROTATION_SIZE=100KB \
    CHRONIK_EMBEDDING_PROVIDER=external CHRONIK_EMBEDDING_ENDPOINT=http://127.0.0.1:$EPORT/embed \
    CHRONIK_EMBEDDING_DIMENSIONS=$DIMS CHRONIK_VECTOR_CATCHUP_DELAY_SECS=15 CHRONIK_VECTOR_CATCHUP_INTERVAL_SECS=10 \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
  sleep 2
}
stop() { kill "$1" $pid 2>/dev/null; wait $pid 2>/dev/null; }
wal_files() { find "$D/wal/${1:-$T}" -name 'wal_*.log' -size +0 2>/dev/null | wc -l; }
archives() { find "$D" -path "*$T*" \( -name '*.tar' -o -name '*.tar.gz' \) 2>/dev/null | wc -l; }
parquet_files() { find "$D" -path "*$T*" -name '*.parquet' 2>/dev/null | wc -l; }
# Highest offset the raw tier holds (raw segment names are <first>-<last>).
raw_last() { find "$D" -path "*/segments/$T/0/*" -name '*.segment' 2>/dev/null | sed -E 's#.*/[0-9]+-([0-9]+)\.segment$#\1#' | sort -n | tail -1; }
log_end() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | awk -F: '{print $3}'; }
# What a stop left in the WAL, and what the indexer said about it.
wal_left() {
  [ "$(wal_files)" = 0 ] && return
  find "$D/wal/$T" -name 'wal_*.log' -size +0 -printf '       %p %s bytes\n'
  grep -a "left in the WAL\|Keeping WAL\|Deleted WAL segment\|no file was deleted" "$LOG-server.log" | grep -a "$T" | tail -12 | cut -c1-330 | sed 's/^/       /'
}

echo "=== $LABEL ($BIN)"
# Built here when cargo is available; a host without it (an e2e runner given
# only binaries) uses a prebuilt one.
EMBEDDER=${CARGO_TARGET_DIR:-target}/release/examples/fake_embedder
if command -v cargo >/dev/null; then
  cargo build --release -q -p chronik-embeddings --example fake_embedder || { echo "FAIL: could not build fake_embedder"; exit 1; }
fi
[ -x "$EMBEDDER" ] || { echo "FAIL: build the embedder: cargo build --release -p chronik-embeddings --example fake_embedder"; exit 1; }
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-tool.err"; : > "$LOG-server.log"
"$EMBEDDER" $EPORT $DIMS > "$LOG-embedder.log" 2>&1 &
epid=$!
start
trap 'kill $pid $epid 2>/dev/null; wait $pid $epid 2>/dev/null; rm -rf "$GATES"' EXIT
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config searchable=true,columnar.enabled=true >/dev/null 2>&1
$K/kafka-topics.sh --bootstrap-server $B --create --topic $TV --partitions 1 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $TV --add-config vector.enabled=true >/dev/null 2>&1
sleep 3

echo "-- 1. fresh: a committed and an aborted transaction, plain records"
plain p 1
ended tx-c 10 c commit
ended tx-a 10 a abort
plain p 1
view "fresh" "c10 p2"
on $TV plain p 1
on $TV ended tv-c 10 c commit
on $TV ended tv-a 10 a abort
on $TV plain p 1
vview "fresh" "c10 p2"

echo "-- 2. a transaction still open, then committed"
open tx-o 10 o commit
plain q 2
view "open" "c10 p2"
finish tx-o
view "committed" "c10 o10 p2 q2"
on $TV open tv-o 10 o commit
on $TV plain q 2
vview "open" "c10 p2"
finish tv-o
vview "committed" "c10 o10 p2 q2"

echo "-- 3. a transaction still open, then aborted"
open tx-x 10 x abort
plain r 2
view "open" "c10 o10 p2 q2"
finish tx-x
view "aborted" "c10 o10 p2 q2 r2"
on $TV open tv-x 10 x abort
on $TV plain r 2
vview "open" "c10 o10 p2 q2"
finish tv-x
vview "aborted" "c10 o10 p2 q2 r2"

echo "-- 4. a transaction open across a restart, aborted at its timeout"
txn txn $T tx-y 10 y leave 30000 >/dev/null
plain s 2
stop -TERM; start
view "still open after the restart" "c10 o10 p2 q2 r2"
expect "the stop archived the vector topic's log (WAL files left)" "$(wal_files $TV)" "0"
vview "archived, after the restart" "c10 o10 p2 q2 r2" 120
for _ in $(seq 90); do
  [ "$(val read "$(view_tool offsets $T committed)")" = "c10 o10 p2 q2 r2 s2" ] && break
  sleep 1
done
view "aborted at its timeout" "c10 o10 p2 q2 r2 s2"

echo "-- 5. everything archived, after a restart"
plain t 2
stop -TERM
expect "the stop archived the log (WAL files left)" "$(wal_files)" "0"; wal_left
[ "$(archives)" -ge 1 ] && echo "  ok   search archives written: $(archives)" || { echo "  FAIL no search archive"; fail=1; }
[ "$(parquet_files)" -ge 1 ] && echo "  ok   Parquet files written: $(parquet_files)" || { echo "  FAIL no Parquet file"; fail=1; }
start
view "archived" "c10 o10 p2 q2 r2 s2 t2"
vview "after another restart" "c10 o10 p2 q2 r2" 120
expect "a consumer of everything still reads the aborted records" \
  "$(val read "$(view_tool offsets $T all)")" "a10 c10 o10 p2 q2 r2 s2 t2 x10 y10"

echo "-- 6. archived while running, a transaction open across segments"
before=$(archives)
ended tx-g 2000 g commit
ended tx-h 2000 h abort
ended tx-g 2000 j commit
for _ in $(seq 60); do [ "$(archives)" -gt "$before" ] && break; sleep 3; done
[ "$(archives)" -gt "$before" ] && echo "  ok   segments were archived while running" || { echo "  FAIL nothing archived within 3 minutes"; fail=1; }
view "archived while running" "c10 g2000 j2000 o10 p2 q2 r2 s2 t2"
open tx-i 2000 i commit
plain u 2
ended tx-k 2000 k commit
sleep 45
view "open across sealed segments" "c10 g2000 j2000 o10 p2 q2 r2 s2 t2"
finish tx-i
view "committed" "c10 g2000 i2000 j2000 k2000 o10 p2 q2 r2 s2 t2 u2"
# The marker that ended tx-i sits last, in a segment of its own: one with no
# record to show is archived with the next one, and its WAL file stays until
# then. Its batches are in the raw tier meanwhile, also after a clean stop
# (up to the first version of this change the WAL was their only copy).
end=$(log_end)
stop -TERM
expect "after a clean stop the raw tier holds the log to its end (the marker)" "$(raw_last)" "$((end - 1))"
start
plain v 2
stop -TERM
expect "the stop archived the log (WAL files left)" "$(wal_files)" "0"; wal_left
start
view "all archived, after a restart" "c10 g2000 i2000 j2000 k2000 o10 p2 q2 r2 s2 t2 u2 v2"

curl -s -m 10 -X POST localhost:6092/admin/reindex -H 'Content-Type: application/json' -d "{\"topic\":\"$T\"}" >/dev/null
progress='{"running":true}'
for _ in $(seq 120); do
  progress=$(curl -s -m 10 localhost:6092/admin/reindex)
  [ "$(jq -r .running <<<"$progress")" = false ] && break
  sleep 1
done
expect "reindex: archives failed" "$(jq -r .failed <<<"$progress")" "0"
[ "$(jq -r .rebuilt <<<"$progress")" -ge 1 ] && echo "  ok   reindex rebuilt $(jq -r .rebuilt <<<"$progress") archives" \
  || { echo "  FAIL reindex rebuilt nothing: $progress"; fail=1; }
view "after a reindex" "c10 g2000 i2000 j2000 k2000 o10 p2 q2 r2 s2 t2 u2 v2"

errors=$(grep -ac " ERROR " "$LOG-server.log")
expect "ERROR lines in the server log" "$errors" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
