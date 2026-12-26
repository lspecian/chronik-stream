#!/bin/bash
# A node that stops being a replica of a partition removes its copy, and a
# copy placed on it again is whole.
#
# Up to v2.23.6 a node a partition moved away from (a reassignment or
# remove-node) kept everything: WAL, raw segments, search archives, and its
# recorded high watermark, so a copy placed on it again later would resume
# from the old log end. Checks, on the 3-node local cluster with the sweep
# every 5 s:
#   - "dr" (1 partition) is written on node 2 until it has archived segments,
#     then moved to node 3: node 2's WAL directory, raw segments (their
#     metadata records with them, which stayed up to v2.23.10) and catalogue
#     entries for it go, node 3 serves every record;
#   - the partition is moved back to node 2: it copies the whole log again
#     from offset 0 (every record readable from node 2 as leader, the end
#     offset unchanged), and records written afterwards land after it.
#
# Usage: dropped_replica_cleanup.sh <binary> <label>
# Needs: kcat, jq, KAFKA_HOME (kafka-topics.sh, kafka-reassign-partitions.sh).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
: "${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092; T=dr; N=3000
WORK=$(mktemp -d)
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
KT="$KAFKA_HOME/bin/kafka-topics.sh --bootstrap-server $B"
KR="$KAFKA_HOME/bin/kafka-reassign-partitions.sh --bootstrap-server $B"
N2=tests/cluster/data/node2
replicas() { $KT --describe --topic $T 2>/dev/null | awk '/Partition: 0\t/ { for (i = 1; i <= NF; i++) if ($i == "Replicas:") { print $(i+1); exit } }'; }
isr() { $KT --describe --topic $T 2>/dev/null | awk '/Partition: 0\t/ { for (i = 1; i <= NF; i++) if ($i == "Isr:") print $(i+1) }'; }
move_to() { # node: reassign dr-0 to [node] and wait until it is done
  echo "{\"version\":1,\"partitions\":[{\"topic\":\"$T\",\"partition\":0,\"replicas\":[$1]}]}" > "$WORK/plan.json"
  $KR --reassignment-json-file "$WORK/plan.json" --execute >/dev/null 2>&1
  for _ in $(seq 90); do
    [ "$(replicas)" = "$1" ] && [ "$(isr)" = "$1" ] && return 0
    sleep 2
  done
  return 1
}
count() { timeout 60 kcat -C -b $B -t $T -p 0 -o beginning -e -q 2>/dev/null | wc -l; }
end_offset() { timeout 30 kcat -Q -b $B -t $T:0:-1 2>/dev/null | awk '{ print $NF }'; }
wal_dirs() { ls -d $N2/wal/$T/0 2>/dev/null | wc -l; }
raw_segments() { find $N2/segments -path "*/segments/$T/0/*" -type f 2>/dev/null | wc -l; }
catalogued() { grep -o "\"topic\": \"$T\"" $N2/segment_index.json 2>/dev/null | wc -l; }
listed() { # the size node 2 reports for a copy of the partition (DescribeLogDirs; 0: it reports none)
  timeout 30 "$KAFKA_HOME/bin/kafka-log-dirs.sh" --bootstrap-server localhost:9093 --describe --broker-list 2 --topic-list $T 2>/dev/null \
    | grep '^{' | jq -r --arg p "$T-0" '[.brokers[].logDirs[].partitions[]? | select(.partition == $p) | .size] | add // 0'
}
cleanup() { ./tests/cluster/stop.sh >/dev/null 2>&1; rm -rf "$WORK"; }
trap cleanup EXIT

echo "=== $LABEL ($BIN)"
CHRONIK_BIN=$BIN CHRONIK_DELETED_TOPIC_SWEEP_DELAY_SECS=5 CHRONIK_DELETED_TOPIC_SWEEP_INTERVAL_SECS=5 \
  CHRONIK_WAL_ROTATION_SIZE=64KB ./tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: start.sh failed"; exit 1; }
for _ in $(seq 90); do kcat -L -b $B >/dev/null 2>&1 && break; sleep 2; done
sleep 10
$KT --create --topic $T --replica-assignment 2 >/dev/null 2>&1
sleep 3
seq 0 $((N - 1)) | awk '{ printf "{\"n\":%d,\"message\":\"dropped replica record %d\"}\n", $1, $1 }' \
  | timeout 120 kcat -P -b $B -t $T -p 0 -X acks=all 2>/dev/null
for _ in $(seq 60); do [ "$(raw_segments)" -gt 0 ] && [ "$(catalogued)" -gt 0 ] && break; sleep 3; done
expect "node 2 holds $T" "$([ "$(wal_dirs)" = 1 ] && [ "$(raw_segments)" -gt 0 ] && [ "$(catalogued)" -gt 0 ] && echo yes)" "yes"
expect "$T end offset" "$(end_offset)" "$N"

expect "$T moves to node 3" "$(move_to 3 && echo done)" "done"
expect "node 3 serves every record" "$(count)" "$N"
for _ in $(seq 40); do
  [ "$(wal_dirs)" = 0 ] && [ "$(raw_segments)" = 0 ] && [ "$(catalogued)" = 0 ] && break
  sleep 3
done
expect "node 2 removed its WAL of $T" "$(wal_dirs)" "0"
expect "node 2 removed its raw segments of $T" "$(raw_segments)" "0"
expect "node 2 removed its catalogue entries of $T" "$(catalogued)" "0"
expect "node 2 reports no copy of $T (DescribeLogDirs)" "$(listed)" "0"
expect "node 2 logged the removal" \
  "$(grep -c "$T-0: this node is no longer a replica" tests/cluster/logs/node2.log 2>/dev/null)" "1"

expect "$T moves back to node 2" "$(move_to 2 && echo done)" "done"
expect "node 2 serves every record again" "$(count)" "$N"
expect "$T end offset after moving back" "$(end_offset)" "$N"
for i in $(seq 0 9); do echo "{\"after\":$i}"; done | timeout 60 kcat -P -b $B -t $T -p 0 -X acks=all 2>/dev/null
expect "records written after land after the copy" "$(count) $(end_offset)" "$((N + 10)) $((N + 10))"

[ $fail = 0 ] && echo "PASS: dropped_replica_cleanup ($LABEL)" || echo "FAIL: dropped_replica_cleanup ($LABEL)"
exit $fail
