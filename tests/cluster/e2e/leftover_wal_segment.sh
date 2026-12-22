#!/bin/bash
# #229: a WAL segment kept back for a follower can outlive the segments after
# it. When it was all the WAL a partition had at boot, its end was taken for the
# end of the log: the leader handed out offsets the archive already held, over
# acknowledged records.
#   PASS = after a restart with only an old WAL segment left, the end offset is
#          unchanged, new records continue from it, and every record is readable
#          at its own offset, by fetch and by /_sql.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d); B=localhost:19292; API=http://localhost:16292; T=leftover; W=$D/data/wal/$T/0
PID=
trap '[ -n "$PID" ] && kill -9 $PID 2>/dev/null; rm -rf $D' EXIT
fail=0
ok() { if [ "$2" = "$3" ]; then echo "  ok: $1 ($2)"; else echo "  FAIL: $1: got $2, expected $3"; fail=1; fi; }
start() {
  CHRONIK_DATA_DIR=$D/data CHRONIK_KAFKA_PORT=19292 CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13292 \
    CHRONIK_UNIFIED_API_PORT=16292 CHRONIK_DEFAULT_COLUMNAR=true RUST_LOG=info "$BIN" start --data-dir $D/data >> $D/log 2>&1 &
  PID=$!
  for i in $(seq 60); do $K/kafka-broker-api-versions.sh --bootstrap-server $B >/dev/null 2>&1 && return 0; sleep 1; done
  echo "FAIL: server not ready"; exit 1
}
end() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic $T 2>/dev/null | cut -d: -f3; }
produce() { seq 1 $2 | sed "s/.*/{\"r\":\"$1-&\"}/" | kcat -P -b $B -t $T -p 0 -X acks=all -X batch.num.messages=20; }
wal() { find $W -name '*.log' -size +0 2>/dev/null | wc -l; }
reclaimed() { for i in $(seq 40); do [ "$(wal)" = 0 ] && return 0; sleep 5; done; echo "INCONCLUSIVE: the WAL was not reclaimed"; exit 2; }

echo "=== $LABEL ($BIN)"
start
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
produce a 200
OLD=$(find $W -name '*.log' -size +0 | head -1)
[ -n "$OLD" ] || { echo "INCONCLUSIVE: no WAL segment to keep"; exit 2; }
cp "$OLD" $D/kept; reclaimed
produce b 300; reclaimed
ok "end before the restart" "$(end)" 500
kill $PID; wait $PID 2>/dev/null
# What a segment kept back for a follower leaves: an old file, nothing after it.
rm -f $W/*.log; cp $D/kept "$OLD"
start
ok "end after the restart" "$(end)" 500
produce c 50
ok "end after 50 more" "$(end)" 550
kcat -C -b $B -t $T -p 0 -o beginning -e -q -f '%o %s\n' 2>/dev/null > $D/read
ok "records read" "$(wc -l < $D/read)" 550
ok "distinct offsets" "$(awk '{print $1}' $D/read | sort -u | wc -l)" 550
ok "distinct records" "$(awk '{print $2}' $D/read | sort -u | wc -l)" 550
ok "first new record's offset" "$(grep '"c-1"' $D/read | awk '{print $1}')" 500
sql() { curl -s $API/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) AS n, COUNT(DISTINCT _offset) AS d FROM $T\"}" | jq -r '.rows[0]|"\(.n) \(.d)"' 2>/dev/null; }
for i in $(seq 20); do [ "$(sql)" = "550 550" ] && break; sleep 2; done
ok "records and offsets in /_sql" "$(sql)" "550 550"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
