#!/bin/bash
# A follower's truncation removes the metadata records of the raw segments it
# cuts away, with their files.
#
# Up to v2.23.10 the files went and the records stayed (as after retention,
# see segment_metadata_cleanup.sh). After a truncation that is more than a
# leak: ListOffsets takes the end of the log as the highest of the partition's
# high watermark and the end of its recorded segments, so a node that had
# archived records the cluster never committed, discarded them, and led the
# partition again answered an end offset beyond its log.
#
# Three local nodes on the shifted ports (9392-9394), as local_divergence.sh
# with DIVERGE_ARCHIVED=1, node 1 the preferred leader:
#   1. 100 records, acks=all                    -> all three replicas agree
#   2. SIGSTOP nodes 2 and 3; 40 records, acks=1 -> only node 1 has them, and
#      archives them (a raw segment and its record)
#   3. SIGKILL node 1, SIGCONT the others       -> one of them leads
#   4. 10 records, acks=all                     -> the log ends at 110
#   5. node 1 returns, cuts its log (the archived segment goes), catches up
#      and is handed the leadership back
# Then, asked of node 1 as leader: the end offset is 110, 110 records are
# read, none of the 40; and what DescribeLogDirs reports for its copy is what
# it stores of it (`/_stats/topics`). (Up to v2.23.11 DescribeLogDirs answered
# the raw segments the metadata recorded, and this test read those through it.)
#
# Usage: segment_metadata_truncation.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq, zstd.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
DIR=tests/cluster; LOGS=$DIR/logs
. "$DIR/segment_text.sh"
BOOT=localhost:9392,localhost:9393,localhost:9394
T=segmeta-trunc; PREFIX_N=100; ORPHAN_N=40; WINNER_N=10
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
pid_of() { cat "$LOGS/alt-node$1.pid" 2>/dev/null; }
start_node() { # node id
  mkdir -p "$LOGS" "$DIR/data/alt-node$1"
  # The followers stay frozen through an idle seal and an indexer pass: keep
  # them in the in-sync set meanwhile, or none is elected.
  CHRONIK_REPLICA_LAG_TIME_MAX_MS=600000 CHRONIK_LEADER_REBALANCE_INTERVAL_SECS=5 \
    CHRONIK_UNIFIED_API_PORT=$((6391 + $1)) CHRONIK_STORAGE_STATS_INTERVAL_SECS=2 RUST_LOG=info \
    "$BIN" start --config "$DIR/altport-node$1.toml" >> "$LOGS/alt-node$1.log" 2>&1 &
  echo $! > "$LOGS/alt-node$1.pid"
}
stop_all() {
  for n in 1 2 3; do
    p=$(pid_of "$n")
    [ -n "$p" ] && kill -CONT "$p" 2>/dev/null
    [ -n "$p" ] && kill -9 "$p" 2>/dev/null && wait "$p" 2>/dev/null
    rm -f "$LOGS/alt-node$n.pid"
  done
}
trap stop_all EXIT
wait_for_port() {
  for _ in $(seq 60); do
    (exec 3<>/dev/tcp/127.0.0.1/"$1") 2>/dev/null && { exec 3<&-; return 0; }
    sleep 1
  done
  return 1
}
leader_of() { # api port to ask
  curl -s -m 5 "http://localhost:$1/admin/status" 2>/dev/null \
    | tr '{' '\n' | grep "\"topic\":\"$T\"" | grep '"partition":0,' \
    | grep -o '"leader":[0-9]*' | head -1 | tr -cd '0-9'
}
# A frozen broker accepts connections and never answers: name the brokers
# that can answer on every call, with timeouts.
TIMEOUTS="-X socket.timeout.ms=4000 -X metadata.request.timeout.ms=4000"
produce() { # first last acks tag brokers
  seq "$1" "$2" | sed "s/^/$4-/" | timeout 60 kcat -P -b "$5" -t $T -p 0 -X request.required.acks="$3" $TIMEOUTS 2>/dev/null
}
read_all() { timeout 60 kcat -C -b "$1" -t $T -p 0 -o beginning -e -q $TIMEOUTS 2>/dev/null; }
end_offset() { timeout 30 kcat -Q -b "$1" -t $T:0:-1 $TIMEOUTS 2>/dev/null | awk '{ print $NF }'; }
raw() { ls "$DIR/data/alt-node$1/segments/segments/$T"/0/*.segment 2>/dev/null | sort -V; }
on_node() { # node tag -> distinct records of that tag in its WAL and raw segments
  seg_text "$DIR/data/alt-node$1/wal/$T"/0/*.log $(raw "$1") 2>/dev/null | grep -ahoE "$2-[0-9]+" | sort -u | wc -l
}
archived_on_node() { seg_text $(raw "$1") 2>/dev/null | grep -ahoE "$2-[0-9]+" | sort -u | wc -l; }
listed() { # node -> the size DescribeLogDirs reports for its copy of partition 0
  timeout 30 "$K/kafka-log-dirs.sh" --bootstrap-server "localhost:$((9391 + $1))" --describe --broker-list "$1" --topic-list $T 2>/dev/null \
    | grep '^{' | jq -r --arg p "$T-0" '[.brokers[].logDirs[].partitions[]? | select(.partition == $p) | .size] | add // 0'
}
stored() { curl -s -m 10 "localhost:$((6391 + $1))/_stats/topics/$T" | jq -r '[.topic.partitions[]? | select(.partition == 0) | .bytes.total][0] // 0'; }
agrees() { # node -> "yes" once DescribeLogDirs reports what it stores (a stats pass every 2 s)
  local r s; for _ in $(seq 10); do r=$(listed "$1"); s=$(stored "$1"); [ "$r" = "$s" ] && [ "$r" -gt 0 ] && { echo yes; return; }; sleep 2; done
  echo "no (reported $r, stored $s)"
}

echo "=== $LABEL ($BIN)"
busy=$(ss -ltnH 2>/dev/null | awk '$4 ~ /:(9392|9393|9394|5101|5102|5103|6392|6393|6394)$/')
[ -z "$busy" ] || { echo "FAIL: the shifted ports are in use:"; echo "$busy"; trap - EXIT; exit 1; }
rm -f "$LOGS"/alt-node[123].pid
rm -rf "$DIR/data/alt-node"{1,2,3}; mkdir -p "$LOGS"
for n in 1 2 3; do : > "$LOGS/alt-node$n.log"; start_node $n; done
for p in 9392 9393 9394; do wait_for_port $p || { echo "FAIL: the node on port $p never came up"; exit 1; }; done
sleep 12
"$K/kafka-topics.sh" --bootstrap-server $BOOT --create --topic $T --replica-assignment 1:2:3 >/dev/null 2>&1
sleep 3

# 1. The common prefix, on disk on all three.
produce 1 $PREFIX_N -1 prefix $BOOT
for _ in $(seq 60); do
  n=0; for i in 1 2 3; do [ "$(on_node $i prefix)" -ge $PREFIX_N ] && n=$((n + 1)); done
  [ $n = 3 ] && break; sleep 1
done
expect "setup: the prefix on nodes 1, 2, 3" "$(on_node 1 prefix) $(on_node 2 prefix) $(on_node 3 prefix)" "$PREFIX_N $PREFIX_N $PREFIX_N"
expect "setup: the leader" "$(leader_of 6392)" "1"

# 2. Records only node 1 has, archived there.
kill -STOP "$(pid_of 2)" "$(pid_of 3)"; sleep 2
produce $((PREFIX_N + 1)) $((PREFIX_N + ORPHAN_N)) 1 orphan localhost:9392
for _ in $(seq 120); do [ "$(archived_on_node 1 orphan)" -ge $ORPHAN_N ] && break; sleep 2; done
expect "setup: node 1 archived the records only it has" "$(archived_on_node 1 orphan)" "$ORPHAN_N"
echo "  node 1 before: raw segments $(raw 1 | sed 's|.*/||; s|\.segment$||' | tr '\n' ' ')"

# 3. Node 1 dies, the others take over; 4. and write.
p=$(pid_of 1); kill -9 "$p"; wait "$p" 2>/dev/null; rm -f "$LOGS/alt-node1.pid"
kill -CONT "$(pid_of 2)" "$(pid_of 3)"
new=""
for _ in $(seq 36); do
  sleep 5; now=$(leader_of 6393)
  [ -n "$now" ] && [ "$now" != 1 ] && { new=$now; break; }
done
[ -n "$new" ] || { echo "  FAIL: leadership never moved off node 1"; exit 1; }
produce $((PREFIX_N + 1)) $((PREFIX_N + WINNER_N)) -1 winner localhost:9393,localhost:9394
end=$((PREFIX_N + WINNER_N))
expect "setup: the log ends, with node $new leading" "$(end_offset localhost:9393,localhost:9394)" "$end"

# 5. Node 1 returns, cuts its log and is handed the leadership back.
start_node 1
wait_for_port 9392 || { echo "  FAIL: node 1 did not come back"; exit 1; }
for _ in $(seq 60); do
  [ "$(leader_of 6393)" = 1 ] && [ "$(on_node 1 winner)" -ge $WINNER_N ] && break; sleep 2
done
# Until it has archived what it fetched again: its files are then settled.
for _ in $(seq 60); do
  [ "$(archived_on_node 1 winner)" -ge $WINNER_N ] && break; sleep 2
done
cut=$(grep -aoE "truncated to [0-9]+ \([0-9]+ WAL segment\(s\) removed, [0-9]+ bytes discarded, [0-9]+ archived segment\(s\) removed\)" "$LOGS/alt-node1.log" | tail -1)
echo "  node 1: ${cut:-no truncation logged}"
expect "node 1 removed archived segments in its cut" "$([ "$(echo "$cut" | grep -oE '[0-9]+ archived' | grep -oE '^[0-9]+')" -gt 0 ] 2>/dev/null && echo yes || echo no)" "yes"
expect "the leader again" "$(leader_of 6393)" "1"
expect "node 1 holds none of the records it discarded" "$(on_node 1 orphan)" "0"
expect "end offset, asked of node 1" "$(end_offset $BOOT)" "$end"
read_all $BOOT > "$LOGS/segmeta-trunc-$LABEL.read"
expect "records read: all, prefix, written after the failover, discarded" \
  "$(wc -l < "$LOGS/segmeta-trunc-$LABEL.read") $(grep -c '^prefix-' "$LOGS/segmeta-trunc-$LABEL.read") $(grep -c '^winner-' "$LOGS/segmeta-trunc-$LABEL.read") $(grep -c '^orphan-' "$LOGS/segmeta-trunc-$LABEL.read")" \
  "$end $PREFIX_N $WINNER_N 0"
echo "  node 1 after: raw segments $(raw 1 | sed 's|.*/||; s|\.segment$||' | tr '\n' ' ')"
expect "node 1: DescribeLogDirs reports what it stores" "$(agrees 1)" "yes"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
