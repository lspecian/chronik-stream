#!/bin/bash
# A WAL segment kept back for a follower is read again after a restart. If its
# archive had been merged into a larger one by then, it was archived a second
# time beside it: searches counted its records twice or, when both archives began
# at the same offset, lost the merged one's other records.
#   PASS = after a restart with such a segment, the end offset, the search
#          count, the hits and /_sql all hold every record once.
#
# Usage: rearchived_segment.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d); B=localhost:19392; API=http://localhost:16392; T=rearch; W=$D/data/wal/$T/0
PID=
trap '[ -n "$PID" ] && kill -9 $PID 2>/dev/null; rm -rf $D' EXIT
fail=0
ok() { if [ "$2" = "$3" ]; then echo "  ok: $1 ($2)"; else echo "  FAIL: $1: got $2, expected $3"; fail=1; fi; }
start() {
  CHRONIK_DATA_DIR=$D/data CHRONIK_KAFKA_PORT=19392 CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13392 \
    CHRONIK_UNIFIED_API_PORT=16392 CHRONIK_DEFAULT_COLUMNAR=true CHRONIK_DEFAULT_SEARCHABLE=true \
    CHRONIK_ARCHIVE_MERGE_DELAY_SECS=3 CHRONIK_ARCHIVE_MERGE_INTERVAL_SECS=3 CHRONIK_ARCHIVE_MERGE_GRACE_SECS=1 \
    RUST_LOG=info "$BIN" start --data-dir $D/data >> $D/log 2>&1 &
  PID=$!
  for i in $(seq 60); do $K/kafka-broker-api-versions.sh --bootstrap-server $B >/dev/null 2>&1 && return 0; sleep 1; done
  echo "FAIL: server not ready"; exit 1
}
end() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | cut -d: -f3; }
produce() { seq 1 100 | sed "s/.*/{\"r\":\"burst$1 &\"}/" | kcat -P -b $B -t $T -p 0 -X acks=all -X batch.num.messages=20; }
wal() { find $W -name '*.log' -size +0 2>/dev/null | wc -l; }
reclaimed() { for i in $(seq 40); do [ "$(wal)" = 0 ] && return 0; sleep 3; done; echo "INCONCLUSIVE: the WAL was not reclaimed"; exit 2; }
archives() { find $D/data -path "*/$T/*" -name 'segment-*.tar' | sed 's|.*/segment-||; s|\.tar$||' | sort -n | tr '\n' ' '; }
search() { curl -s -m 30 $API/$T/_search -H 'Content-Type: application/json' -d "$1"; }

echo "=== $LABEL ($BIN)"
start
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
produce 1
OLD=$(find $W -name '*.log' -size +0 | head -1)
[ -n "$OLD" ] || { echo "INCONCLUSIVE: no WAL segment to keep"; exit 2; }
cp "$OLD" $D/kept; reclaimed
for b in 2 3 4; do produce $b; reclaimed; done
for i in $(seq 30); do [ "$(archives)" = "0-399 " ] && break; sleep 2; done
[ "$(archives)" = "0-399 " ] || { echo "INCONCLUSIVE: archives not merged: $(archives)"; exit 2; }
kill $PID; wait $PID 2>/dev/null
# What a segment kept back for a follower leaves behind.
cp $D/kept "$OLD"
start; reclaimed; sleep 5
ok "archives" "$(archives)" "0-399 "
ok "end offset" "$(end)" 400
ok "search count, all" "$(search '{"query":{"match_all":{}},"size":0,"track_total_hits":true}' | jq -r .hits.total.value)" 400
ok "search count, the kept segment's word" "$(search '{"query":{"match":{"r":"burst1"}},"size":0,"track_total_hits":true}' | jq -r .hits.total.value)" 100
ok "hits, distinct offsets" "$(search '{"query":{"match_all":{}},"size":1000}' | jq -r '.hits.hits | "\(length) \([.[]._id] | unique | length)"')" "400 400"
ok "/_sql" "$(curl -s $API/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) AS n FROM $T\"}" | jq -r '.rows[0].n')" 400
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
