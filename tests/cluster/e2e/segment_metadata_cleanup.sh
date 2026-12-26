#!/bin/bash
# The node's metadata lists the raw segments its store holds, and no others.
#
# Every archived raw segment is recorded in the node-local metadata
# (`SegmentMetadata`: offsets, size, path). Up to v2.23.10 nothing ever removed
# a record again: retention, DeleteRecords, a follower's truncation and the
# cleanup of a copy moved to other nodes deleted the files and left the
# records, so the metadata (its WAL, its checkpoint, the disaster-recovery
# image) grew with every segment a node ever archived, and what reads it
# (DescribeLogDirs, the vector catch-up, fetch when the store cannot be
# listed) saw segments that were gone.
#
# Here, one node, three topics of one partition, five bursts each, each burst
# archived to its own raw segment. Then:
#   - ret: retention.bytes = the size of the raw segments of bursts 3-5, so
#          bursts 1-2 go;
#   - dr:  DeleteRecords to the start of burst 4, so bursts 1-3 go;
#   - del: the topic is deleted and created again under the same name, and
#          gets one burst, of the size of the old topic's first.
# The raw segment files on disk are those of the records kept, the records
# read are those, and what DescribeLogDirs (kafka-log-dirs.sh) reports for each
# partition is what the node stores of it (`/_stats/topics`), lower for ret and
# dr than before. The same after a restart. (Up to v2.23.11 DescribeLogDirs
# answered the bytes of the raw segments the metadata recorded, so this test
# read the records through it; their removal is covered by unit tests in
# chronik-storage archive.rs and wal_metadata_store.rs.)
#
# The new del is archived like any topic. Up to v2.23.10 the indexer remembered
# every WAL segment it had archived, by number and size, for the life of the
# process: the new topic's first segment (number 0 again, the same size) was
# taken for the old one's and skipped until a restart, its records never
# archived.
# And what a node records for a topic created again survives a restart: see
# recreated_topic_restart.sh.
#
# With a third argument, a previous binary (v2.23.10 or older), the node runs
# that binary until the segments are deleted, and the binary under test takes
# over its data directory: the records the old one left behind go with the
# first retention pass.
#
# Usage: segment_metadata_cleanup.sh <binary> <label> [previous-binary]
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}; PREV=${3:-}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/segment-metadata-$LABEL; LOG=tests/cluster/logs/segment-metadata-$LABEL
B=localhost:9092; PER=500; METRICS=13996
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
raw() { ls "$D"/segments/segments/"$1"/0/*.segment 2>/dev/null | sort -V; }
names() { raw "$1" | sed 's|.*/||; s|\.segment$||' | tr '\n' ' '; }
on_disk() { raw "$1" | xargs -r stat -c %s 2>/dev/null | awk '{ s += $1 } END { print s + 0 }'; }
listed() { # topic -> the size DescribeLogDirs reports for partition 0
  $K/kafka-log-dirs.sh --bootstrap-server $B --describe --topic-list "$1" 2>/dev/null | grep '^{' \
    | jq -r --arg p "$1-0" '[.brokers[].logDirs[].partitions[]? | select(.partition == $p) | .size] | add // 0'
}
earliest() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" --time -2 2>/dev/null | awk -F: '{ print $3 }'; }
latest() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" --time -1 2>/dev/null | awk -F: '{ print $3 }'; }
count_read() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o beginning -e -q -f '%o\n' 2>/dev/null | wc -l; }
stored() { curl -s -m 10 "localhost:6092/_stats/topics/$1" | jq -r '[.topic.partitions[]? | select(.partition == 0) | .bytes.total][0] // 0'; }
agrees() { # topic -> "yes" once DescribeLogDirs reports what the node stores (a stats pass every 2 s)
  local r s; for _ in $(seq 10); do r=$(listed "$1"); s=$(stored "$1"); [ "$r" = "$s" ] && { echo yes; return; }; sleep 2; done
  echo "no (reported $r, stored $s)"
}
start() { # binary
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS CHRONIK_STORAGE_STATS_INTERVAL_SECS=2 \
    CHRONIK_RETENTION_DELAY_SECS=3 CHRONIK_RETENTION_CHECK_INTERVAL_SECS=3 RUST_LOG=info \
    "$1" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
create() { $K/kafka-topics.sh --bootstrap-server $B --create --topic "$1" --partitions 1 --replication-factor 1 \
  --config retention.ms=-1 >/dev/null 2>&1; }
burst() { # topic n
  seq 1 $PER | awk -v b=$2 '{ printf "burst%d record %d of a topic whose raw segments are deleted again\n", b, $1 }' \
    | kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null
}

echo "=== $LABEL ($BIN${PREV:+, data written by $PREV})"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start "${PREV:-$BIN}"
trap stop EXIT
TOPICS="ret dr del"
for t in $TOPICS; do create "$t"; done
sleep 3
for b in 1 2 3 4 5; do
  for t in $TOPICS; do burst "$t" $b; done
  for _ in $(seq 40); do
    n=0; for t in $TOPICS; do [ "$(raw "$t" | wc -l)" -ge $b ] && n=$((n + 1)); done
    [ $n = 3 ] && break; sleep 2
  done
done
for t in $TOPICS; do expect "$t: five raw segments" "$(raw "$t" | wc -l)" "5"; done
before_ret=$(listed ret); before_dr=$(listed dr)
echo "  before: ret reports $before_ret bytes ($(on_disk ret) raw on disk), dr $before_dr ($(on_disk dr) raw on disk)"

# ret: keep bursts 3-5 by size.
keep=$(raw ret | tail -3 | xargs stat -c %s | awk '{ s += $1 } END { print s }')
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name ret --add-config retention.bytes=$keep >/dev/null 2>&1
# dr: delete bursts 1-3.
dr_start=$((3 * PER))
printf '{"partitions":[{"topic":"dr","partition":0,"offset":%d}],"version":1}\n' $dr_start > "$D/delete-records.json"
$K/kafka-delete-records.sh --bootstrap-server $B --offset-json-file "$D/delete-records.json" >/dev/null 2>&1
# del: gone, and back under the same name.
$K/kafka-topics.sh --bootstrap-server $B --delete --topic del >/dev/null 2>&1
ret_start=$((2 * PER))
for _ in $(seq 30); do
  [ "$(earliest ret)" = $ret_start ] && [ "$(raw ret | wc -l)" = 3 ] && [ "$(raw dr | wc -l)" = 2 ] && [ "$(raw del | wc -l)" = 0 ] && break
  sleep 2
done
create del
sleep 3
expect "del: created again, its end offset" "$(latest del)" "0"
expect "del: created again, DescribeLogDirs reports what is stored" "$(agrees del)" "yes"
burst del 6
for _ in $(seq 60); do [ "$(raw del | wc -l)" -ge 1 ] && break; sleep 2; done

if [ -n "$PREV" ]; then
  echo "  left by the previous binary: ret reports $(listed ret) bytes ($(on_disk ret) raw on disk), dr $(listed dr) ($(on_disk dr) raw on disk)"
  stop; start "$BIN"; sleep 10 # its first retention pass
fi

check() { # when
  echo "$1:"
  expect "ret: raw segments on disk" "$(names ret)" "$ret_start-$((3 * PER - 1)) $((3 * PER))-$((4 * PER - 1)) $((4 * PER))-$((5 * PER - 1)) "
  expect "ret: earliest offset, records read" "$(earliest ret) $(count_read ret)" "$ret_start $((5 * PER - ret_start))"
  expect "ret: DescribeLogDirs reports what is stored" "$(agrees ret)" "yes"
  expect "dr: raw segments on disk" "$(names dr)" "$dr_start-$((4 * PER - 1)) $((4 * PER))-$((5 * PER - 1)) "
  expect "dr: earliest offset, records read" "$(earliest dr) $(count_read dr)" "$dr_start $((5 * PER - dr_start))"
  expect "dr: DescribeLogDirs reports what is stored" "$(agrees dr)" "yes"
  expect "del: raw segments on disk" "$(names del)" "0-$((PER - 1)) "
  expect "del: end offset, records read" "$(latest del) $(count_read del)" "$PER $PER"
  expect "del: DescribeLogDirs reports what is stored" "$(agrees del)" "yes"
}
if [ -z "$PREV" ]; then
  # Deleting segments lowers what is reported.
  expect "ret: DescribeLogDirs reports less than before retention" "$([ "$(listed ret)" -lt "$before_ret" ] && echo yes || echo "no ($(listed ret), was $before_ret)")" "yes"
  expect "dr: DescribeLogDirs reports less than before DeleteRecords" "$([ "$(listed dr)" -lt "$before_dr" ] && echo yes || echo "no ($(listed dr), was $before_dr)")" "yes"
fi
check "after the segments were deleted"
stop; start "$BIN"; sleep 8
check "after a restart"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
