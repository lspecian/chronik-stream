#!/bin/bash
# Archives of sealed segments are merged from the hot index's segments when
# it holds them whole, and built from the WAL otherwise; either way searches
# answer as with archives built from the WAL alone
# (docs/design/ARCHIVE_FROM_HOT_INDEX.md).
#
# One node, small WAL segments (several sealed per partition), the same
# corpus each time:
#   - reference: hot index off, every archive built from the WAL;
#   - hot index on: the archives come from the hot index
#     (chronik_archive_builds_total{source="hot"}), none from the WAL;
#   - kill -9 halfway through the load, restart, load the rest;
#   - a hot index capped below the load (CHRONIK_HOT_TEXT_HARD_MAX_DOCS):
#     segments it skipped records of are built from the WAL.
# In each case: every record archived and searchable, and the counts of a
# set of queries equal the reference's.
#
# Usage: archive_from_hot.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/archive-from-hot-$LABEL; LOG=tests/cluster/logs/archive-from-hot-$LABEL
B=localhost:9092; N=20000; P=2
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
tests/search_bench/gen.sh "$D/corpus" $N $N >/dev/null
CORPUS="$D/corpus/bulk-00000.ndjson"

pid=
start() { # extra env assignments...
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_WAL_ROTATION_SIZE=1MB "$@" \
    "$BIN" start --data-dir "$D/data" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { [ -n "$pid" ] && { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }; pid=; }
crash() { kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; pid=; }
builds() { curl -s -m 5 localhost:13092/metrics | awk -v s="$1" '$1 == "chronik_archive_builds_total{source=\""s"\"}" { print $2 }'; }
count() { # topic query-json
  curl -s -m 30 -X POST "localhost:6092/$1/_search" -H 'Content-Type: application/json' \
    -d "{\"query\":$2,\"size\":0,\"track_total_hits\":true}" | jq '.hits.total.value'
}
# Records the archives of a topic hold, from their catalogue entries.
archived_records() {
  find "$D/data" -path "*/tantivy_indexes/$1/*" -name '*.tar' | wc -l
}
produce() { # topic first-line last-line
  sed -n "$2,$3p" "$CORPUS" | awk -v p=$P '{ print (NR % p) "\t" $0 }' |
    while IFS=$'\t' read -r part line; do printf '%s\n' "$line" >> "$D/p$part.ndjson"; done
  for p in $(seq 0 $((P - 1))); do
    [ -s "$D/p$p.ndjson" ] && kcat -P -b $B -t "$1" -p "$p" < "$D/p$p.ndjson" 2>/dev/null
    rm -f "$D/p$p.ndjson"
  done
}
create() { $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions $P --replication-factor 1 >/dev/null 2>&1; }
# Wait until nothing of the topic is left to archive: the hot index off would
# report it unsearchable; here, until the coverage gauge says every record is
# covered and the archive count stops moving.
settle() { # topic
  local last=-1 same=0 n
  for _ in $(seq 90); do
    n=$(archived_records "$1")
    if [ "$n" = "$last" ] && [ "$n" -gt 0 ]; then same=$((same + 1)); else same=0; fi
    last=$n
    [ "$same" -ge 20 ] && return 0
    sleep 2
  done
}
QUERIES=(
  '{"match_all":{}}'
  '{"match":{"message":"timeout"}}'
  '{"match":{"message":"connection refused"}}'
  '{"term":{"level":"error"}}'
  '{"range":{"latency_ms":{"gte":500}}}'
  '{"bool":{"must":[{"match":{"message":"connection"}}],"filter":[{"term":{"status":503}}]}}'
)
counts() { local q out=""; for q in "${QUERIES[@]}"; do out="$out $(count "$1" "$q")"; done; echo "${out# }"; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
trap stop EXIT

echo "reference (hot index off):"
rm -rf "$D/data"; start CHRONIK_HOT_TEXT_ENABLED=false
T=afh-ref; create $T; produce $T 1 $N; settle $T
REF=$(counts $T)
expect "every record archived" "$(count $T '{"match_all":{}}')" "$N"
echo "  reference counts: $REF"
stop

echo "hot index on:"
rm -rf "$D/data"; start
T=afh-hot; create $T; produce $T 1 $N; settle $T
expect "counts" "$(counts $T)" "$REF"
hot=$(builds hot); wal=$(builds wal)
expect "archives built from the hot index (some)" "$([ "${hot:-0}" -gt 0 ] && echo yes)" "yes"
expect "archives built from the WAL" "${wal:-0}" "0"
echo "  builds: hot=$hot wal=$wal, archives=$(archived_records $T)"
stop

echo "kill -9 halfway, restart, the rest:"
rm -rf "$D/data"; start
T=afh-crash; create $T; produce $T 1 $((N / 2)); sleep 3; crash
start; produce $T $((N / 2 + 1)) $N; settle $T
expect "counts" "$(counts $T)" "$REF"
echo "  builds after the restart: hot=$(builds hot) wal=$(builds wal)"
stop

echo "hot index capped below the load:"
rm -rf "$D/data"; start CHRONIK_HOT_TEXT_MAX_DOCS=500 CHRONIK_HOT_TEXT_HARD_MAX_DOCS=2000
T=afh-cap; create $T; produce $T 1 $N; settle $T
expect "counts" "$(counts $T)" "$REF"
wal=$(builds wal)
expect "archives built from the WAL (some)" "$([ "${wal:-0}" -gt 0 ] && echo yes)" "yes"
echo "  builds: hot=$(builds hot) wal=$wal"
stop

[ "$fail" = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
