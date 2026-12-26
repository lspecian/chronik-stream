#!/bin/bash
# DescribeLogDirs answers with what the node stores and its disk's real space.
#
# Up to v2.23.11 the answer named the log directory "/data" whatever the data
# directory was, gave a partition's size as the sum of the raw segments the
# metadata recorded (0 for records still in the WAL, nothing for the search
# archives or Parquet), and only v0 was advertised, so the directory's total
# and usable bytes (v4) never reached a client; they were made up anyway (the
# size of the directory's inode, and half of it).
#
# One node, small WAL segments, storage stats every 2 s. Topic `ld` of two
# partitions (2,000 records into 0, 300 into 1, partly archived), topic `ld2`
# of one partition with nothing in it. Checks, with kafka-log-dirs.sh and a
# Java AdminClient (LogDirsTool.java, v4):
#   - the log directory is the data directory;
#   - each partition's size is the total `/_stats/topics/{topic}` reports for
#     it (WAL, raw segments, archives, Parquet), partition 0 larger than 1,
#     the empty partition 0;
#   - total and usable bytes are the data directory's filesystem's (df).
#
# Usage: log_dirs_real_sizes.sh <binary> <label>
# Needs: KAFKA_HOME, a JDK, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for c in kcat jq java; do command -v $c >/dev/null || { echo "SKIP: $c not installed"; exit 77; }; done
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/logdirs-$LABEL; LOG=tests/cluster/logs/logdirs-$LABEL
B=localhost:9092; METRICS=13997
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
pid=
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS CHRONIK_WAL_ROTATION_SIZE=100KB \
    CHRONIK_STORAGE_STATS_INTERVAL_SECS=2 CHRONIK_DEFAULT_SEARCHABLE=true RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
stats_bytes() { # topic partition -> its total in /_stats/topics
  curl -s -m 10 "localhost:6092/_stats/topics/$1" | jq -r --argjson p "$2" '[.topic.partitions[]? | select(.partition == $p) | .bytes.total][0] // "none"'
}
log_dirs() { # kafka-log-dirs.sh's JSON
  timeout 60 "$K/kafka-log-dirs.sh" --bootstrap-server $B --describe --topic-list ld,ld2 2>/dev/null | grep '^{'
}
cli_size() { jq -r --arg p "$2" '[.brokers[].logDirs[].partitions[]? | select(.partition == $p) | .size][0] // "none"' <<<"$1"; }
tool() { timeout 120 java -cp "$KAFKA_HOME/libs/*" "$REPO/tests/cluster/e2e/LogDirsTool.java" $B 2>/dev/null; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT
"$K/kafka-topics.sh" --bootstrap-server $B --create --topic ld --partitions 2 >/dev/null 2>&1
"$K/kafka-topics.sh" --bootstrap-server $B --create --topic ld2 --partitions 1 >/dev/null 2>&1
sleep 3
seq 1 2000 | awk '{ printf "{\"n\":%d,\"body\":\"record %d of partition zero, padded to a few hundred bytes so the WAL rotates: %s\"}\n", $1, $1, "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }' \
  | kcat -P -b $B -t ld -p 0 -X acks=1 2>/dev/null
seq 1 300 | awk '{ printf "{\"n\":%d,\"body\":\"record %d of partition one\"}\n", $1, $1 }' | kcat -P -b $B -t ld -p 1 -X acks=1 2>/dev/null
# Some of partition 0 archived (raw segment and search archive), the rest in the WAL.
for _ in $(seq 60); do
  ls "$D"/segments/segments/ld/0/*.segment >/dev/null 2>&1 && break; sleep 2
done
expect "ld-0 partly archived" "$(ls "$D"/segments/segments/ld/0/*.segment 2>/dev/null | wc -l | awk '{print ($1 > 0) ? "yes" : "no"}')" "yes"
sleep 8 # quiet: the indexer's run over, a stats pass after it

dir=$(realpath "$D")
# Sizes move only while something is archived or merged: compare until one
# reading agrees (a few tries).
for _ in $(seq 10); do
  j=$(log_dirs)
  s0=$(stats_bytes ld 0); s1=$(stats_bytes ld 1); s2=$(stats_bytes ld2 0)
  [ "$(cli_size "$j" ld-0)" = "$s0" ] && [ "$(cli_size "$j" ld-1)" = "$s1" ] && break
  sleep 3
done
expect "kafka-log-dirs.sh: the log directory" "$(jq -r '[.brokers[].logDirs[].logDir][0] // "none"' <<<"$j")" "$dir"
expect "kafka-log-dirs.sh: ld-0 size = what /_stats reports" "$(cli_size "$j" ld-0)" "$s0"
expect "kafka-log-dirs.sh: ld-1 size = what /_stats reports" "$(cli_size "$j" ld-1)" "$s1"
expect "kafka-log-dirs.sh: ld2-0 size = what /_stats reports" "$(cli_size "$j" ld2-0)" "$s2"
expect "ld-0 stores more than ld-1, ld-1 more than nothing" \
  "$( [ "${s0:-0}" -gt "${s1:-0}" ] 2>/dev/null && [ "${s1:-0}" -gt 0 ] 2>/dev/null && echo yes || echo "no (ld-0 $s0, ld-1 $s1)")" "yes"

# The AdminClient (v4): the same sizes, and the filesystem's space.
out=$(tool)
expect "AdminClient: one log directory, the data directory" "$(awk '$1 == "DIR" { print $3 }' <<<"$out" | tr '\n' ' ')" "$dir "
expect "AdminClient: ld-0 size" "$(awk '$1 == "PART" && $3 == "ld-0" { print $4 }' <<<"$out")" "$(stats_bytes ld 0)"
expect "AdminClient: ld-1 size" "$(awk '$1 == "PART" && $3 == "ld-1" { print $4 }' <<<"$out")" "$(stats_bytes ld 1)"
read -r total usable < <(awk '$1 == "DIR" { print $4, $5; exit }' <<<"$out")
read -r df_total df_avail < <(df -B1 --output=size,avail "$D" | tail -1)
expect "AdminClient: total bytes = the filesystem's size (df)" "${total:-none}" "$df_total"
diff=$(( ${usable:--1} - df_avail )); diff=${diff#-}
expect "AdminClient: usable bytes = the filesystem's available bytes (df, within 64 MB)" \
  "$( [ "${usable:--1}" -ge 0 ] && [ $diff -le $((64 << 20)) ] && echo yes || echo "no (${usable:-none}, df $df_avail)")" "yes"

panics=$(grep -c "panicked" "$LOG-server.log")
expect "panics" "$panics" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
