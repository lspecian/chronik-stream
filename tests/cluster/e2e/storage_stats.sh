#!/bin/bash
# Stored bytes per topic and layer (#207): `chronik_storage_usage_bytes` and
# `chronik_topic_stored_bytes{topic,layer}`, and `GET /_stats/topics`.
#
# Up to v2.23.5 nothing set `chronik_storage_usage_bytes` (it read 0, and the
# operator's disk-based scaling read it), and there was no way to get a
# topic's size on disk.
#
# One node, a searchable columnar topic of two partitions, small WAL segments
# so records reach every layer. Once they have and nothing changes any more,
# each layer of each partition is what its files on disk add up to (WAL
# files, raw segments, Parquet files, search archives), the topic's and the
# node's totals are the sums, records are the offsets produced, and the
# metrics agree with the endpoint.
#
# Usage: storage_stats.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/storage-stats-$LABEL; LOG=tests/cluster/logs/storage-stats-$LABEL
B=localhost:9092; PER=3000; METRICS=13995; T=sized
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sum() { xargs -r stat -c %s 2>/dev/null | awk '{ s += $1 } END { print s + 0 }'; }
disk() { # layer partition -> bytes of its files
  case $1 in
    wal) find "$D/wal/$T/$2" -maxdepth 1 -type f 2>/dev/null | sum ;;
    segments) ls "$D"/segments/segments/$T/$2/*.segment 2>/dev/null | sum ;;
    parquet) find "$D" -path "*/$T/partition=$2/*" -name '*.parquet' 2>/dev/null | sum ;;
    index) find "$D" -path "*/$T/partition-$2/*" -name 'segment-*.tar' 2>/dev/null | sum ;;
  esac
}
stats() { curl -s -m 30 "localhost:6092/_stats/topics/$T"; }
metric() { curl -s -m 10 "localhost:$METRICS/metrics" | awk -v n="$1" '$1 == n { print $2; f = 1 } END { if (!f) print "absent" }'; }
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_METRICS_PORT=$METRICS \
    CHRONIK_STORAGE_STATS_INTERVAL_SECS=2 CHRONIK_WAL_ROTATION_SIZE=100KB \
    CHRONIK_ARCHIVE_MERGE=false CHRONIK_COLUMNAR_MERGE=false CHRONIK_COLUMNAR_CATCHUP=false RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 2 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3
for p in 0 1; do
  seq 1 $PER | awk -v p=$p '{ printf "{\"partition\":%d,\"n\":%d,\"text\":\"stored bytes record %d of a sized topic\"}\n", p, $1, $1 }' \
    | kcat -P -b $B -t $T -p $p -X acks=1 2>/dev/null
done

# Wait until every layer of both partitions holds something and two reads
# in a row agree (nothing left moving between layers).
prev=""; prev_disk=""; settled=no
for _ in $(seq 120); do
  s=$(stats)
  cur=$(echo "$s" | jq -c '[.topic.partitions[]? | .bytes]' 2>/dev/null)
  full=$(echo "$s" | jq '[.topic.partitions[]? | .bytes | (.segments > 0 and .parquet > 0 and .index > 0)] | (length == 2 and all)' 2>/dev/null)
  if [ "$full" = true ] && [ "$cur" = "$prev" ]; then
    ondisk=""; for p in 0 1; do for l in wal segments parquet index; do ondisk="$ondisk $(disk $l $p)"; done; done
    [ "$ondisk" = "$prev_disk" ] && { settled=yes; break; }
    prev_disk=$ondisk
  fi
  prev=$cur; sleep 3
done
expect "segments, Parquet and index of both partitions hold records, and settled" "$settled" "yes"

# Archived WAL segments are deleted: a few more records stay in the WAL, below
# the rotation size, and count there.
TAIL=100
for p in 0 1; do
  seq 1 $TAIL | awk -v p=$p '{ printf "{\"partition\":%d,\"tail\":%d}\n", p, $1 }' | kcat -P -b $B -t $T -p $p -X acks=1 2>/dev/null
done
for _ in $(seq 30); do
  s=$(stats)
  [ "$(echo "$s" | jq -r '.topic.records')" = $((2 * (PER + TAIL))) ] \
    && [ "$(echo "$s" | jq '[.topic.partitions[].bytes.wal > 0] | all')" = true ] \
    && [ "$(echo "$s" | jq -r '.topic.partitions[0].bytes.wal')" = "$(disk wal 0)" ] && break
  sleep 2
done

s=$(stats)
expect "/_stats/topics/$T answers" "$(echo "$s" | jq -r '.topic.topic // "none"')" "$T"
for p in 0 1; do
  for l in wal segments parquet index; do
    expect "partition $p $l bytes = its files" "$(echo "$s" | jq -r ".topic.partitions[] | select(.partition == $p) | .bytes.$l")" "$(disk $l $p)"
  done
  expect "partition $p total = its layers" "$(echo "$s" | jq -r ".topic.partitions[] | select(.partition == $p) | .bytes | (.total == .wal + .segments + .parquet + .index)")" "true"
  expect "partition $p records" "$(echo "$s" | jq -r ".topic.partitions[] | select(.partition == $p) | .records")" "$((PER + TAIL))"
  expect "partition $p WAL holds the tail" "$(echo "$s" | jq -r ".topic.partitions[] | select(.partition == $p) | .bytes.wal > 0")" "true"
done
expect "topic records" "$(echo "$s" | jq -r '.topic.records')" "$((2 * (PER + TAIL)))"
for l in wal segments parquet index total; do
  expect "topic $l = its partitions" "$(echo "$s" | jq -r "(.topic.bytes.$l) == ([.topic.partitions[].bytes.$l] | add)")" "true"
done

all=$(curl -s -m 30 localhost:6092/_stats/topics)
expect "node total = its topics" "$(echo "$all" | jq -r '.bytes.total == ([.topics[].bytes.total] | add)')" "true"
expect "chronik_storage_usage_bytes = the node total" "$(metric chronik_storage_usage_bytes)" "$(echo "$all" | jq -r '.bytes.total')"
for l in wal segments parquet index; do
  expect "chronik_topic_stored_bytes $l" "$(metric "chronik_topic_stored_bytes{topic=\"$T\",layer=\"$l\"}")" "$(echo "$s" | jq -r ".topic.bytes.$l // \"missing\"")"
done
expect "unknown topic answers 404" "$(curl -s -o /dev/null -w '%{http_code}' -m 10 localhost:6092/_stats/topics/nope)" "404"

[ $fail = 0 ] && echo "PASS" || echo "FAIL"
exit $fail
