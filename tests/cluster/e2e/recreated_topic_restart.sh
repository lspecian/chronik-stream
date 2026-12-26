#!/bin/bash
# A restart leaves a topic that was deleted and created again as it was.
#
# A node rebuilds its catalog at boot by applying the catalog log again, the
# deletion of the old topic included. Up to v2.23.10 that deletion was
# announced a second time, and the node dropped what it had recorded under the
# name since, for the topic created again: its log start (records removed with
# DeleteRecords were served again), its high watermark, and the records of its
# raw segments and Parquet files. Had the announcement come a little later in
# the boot, the topic's data would have gone too.
#
# Here, one node: topic x gets a burst, archived; it is deleted and created
# again; the new x gets two bursts, archived, and DeleteRecords up to offset
# 200. Then two restarts. After each, the earliest offset is still 200, a
# consumer reads the 800 records from there, and DescribeLogDirs reports what
# the node stores of the partition (`/_stats/topics`). (Up to v2.23.11
# DescribeLogDirs answered the raw segments the metadata recorded, and this
# test read those through it.)
#
# Usage: recreated_topic_restart.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/recreated-topic-$LABEL; LOG=tests/cluster/logs/recreated-topic-$LABEL
B=localhost:9092; PER=500; METRICS=13995
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
raw() { ls "$D"/segments/segments/"$1"/0/*.segment 2>/dev/null | sort -V; }
listed() { # topic -> the size DescribeLogDirs reports for partition 0
  $K/kafka-log-dirs.sh --bootstrap-server $B --describe --topic-list "$1" 2>/dev/null | grep '^{' \
    | jq -r --arg p "$1-0" '[.brokers[].logDirs[].partitions[]? | select(.partition == $p) | .size] | add // 0'
}
earliest() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" --time -2 2>/dev/null | awk -F: '{ print $3 }'; }
latest() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" --time -1 2>/dev/null | awk -F: '{ print $3 }'; }
first_read() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o beginning -e -q -f '%o\n' 2>/dev/null | head -1; }
count_read() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o beginning -e -q -f '%o\n' 2>/dev/null | wc -l; }
stored() { curl -s -m 10 "localhost:6092/_stats/topics/$1" | jq -r '[.topic.partitions[]? | select(.partition == 0) | .bytes.total][0] // 0'; }
agrees() { # topic -> "yes" once DescribeLogDirs reports what the node stores (a stats pass every 2 s)
  local r s; for _ in $(seq 10); do r=$(listed "$1"); s=$(stored "$1"); [ "$r" = "$s" ] && [ "$r" -gt 0 ] && { echo yes; return; }; sleep 2; done
  echo "no (reported $r, stored $s)"
}
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS CHRONIK_STORAGE_STATS_INTERVAL_SECS=2 RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
create() { $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 >/dev/null 2>&1; }
burst() { # topic label
  seq 1 $PER | awk -v b="$2" '{ printf "burst %s record %d of a topic deleted and created again\n", b, $1 }' \
    | kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT

create x
sleep 3
burst x old
for _ in $(seq 60); do [ "$(raw x | wc -l)" -ge 1 ] && break; sleep 2; done
expect "setup: the first x is archived, its end offset" "$(raw x | wc -l) $(latest x)" "1 $PER"
$K/kafka-topics.sh --bootstrap-server $B --delete --topic x >/dev/null 2>&1
for _ in $(seq 30); do [ "$(raw x | wc -l)" = 0 ] && break; sleep 2; done
create x
sleep 3
expect "setup: x created again, its end offset" "$(latest x)" "0"
# Longer records than the old topic's: v2.23.10 did not archive a first
# segment of the old one's size (segment_metadata_cleanup.sh).
burst x new-first; burst x new-second
for _ in $(seq 75); do [ "$(raw x | wc -l)" -ge 1 ] && break; sleep 2; done
sleep 3
start_at=200
printf '{"partitions":[{"topic":"x","partition":0,"offset":%d}],"version":1}\n' $start_at > "$D/delete-records.json"
$K/kafka-delete-records.sh --bootstrap-server $B --offset-json-file "$D/delete-records.json" >/dev/null 2>&1
sleep 2

check() { # when
  echo "$1:"
  expect "earliest and end offset" "$(earliest x) $(latest x)" "$start_at $((2 * PER))"
  expect "first offset read, records read" "$(first_read x) $(count_read x)" "$start_at $((2 * PER - start_at))"
  expect "DescribeLogDirs reports what is stored" "$(agrees x)" "yes"
}
check "before a restart"
for round in first second; do
  stop; start; sleep 5
  check "after the $round restart"
done

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
