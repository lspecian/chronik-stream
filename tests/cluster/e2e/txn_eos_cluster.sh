#!/bin/bash
# Exactly-once in a cluster while the transaction coordinator fails.
#
# The coordinator is the catalog leader, and its state is catalog state, so a
# new leader carries on every transaction where the old one stopped: a
# decision taken is completed (markers, offsets), an open transaction is
# aborted on timeout or by its producer's retry.
#
#   1. Three nodes; topics eos-src and eos-dst, 4 partitions, replication 3.
#   2. 40,000 records into eos-src.
#   3. A stock Java consume-transform-produce loop copies them to eos-dst
#      (sendOffsetsToTransaction, read_committed), while the catalog leader is
#      killed twice (a different node each time) and restarted.
#   4. eos-dst read read_committed holds each record exactly once, and the
#      group's committed offsets are the end of eos-src.
#
# Before: coordinator state lived on one node and offsets committed at once,
# so a failover lost the transactions in flight.
#
# Usage: txn_eos_cluster.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, a JDK (java runs the single-file TxnTool).
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
source "$(dirname "$0")/../catalog/lib.sh"
EOS_TOOL="$ROOT/tests/cluster/e2e/TxnTool.java"
N=40000
OUT="$DIR/data/txneos-cluster-$LABEL"
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
val() { printf '%s\n' "$2" | grep "^$1=" | tail -1 | cut -d= -f2-; }
eos() { java -cp "$KAFKA_HOME/libs/*" "$EOS_TOOL" "$1" "$BOOTS" "${@:2}" 2>"$OUT/tool-$1.err"; }

echo "=== $LABEL ($CHRONIK_BIN)"
cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
copier=
trap '[ -n "$copier" ] && kill $copier 2>/dev/null; cluster_stop' EXIT
rm -rf "$OUT"; mkdir -p "$OUT"
for t in eos-src eos-dst; do
  "$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $t --partitions 4 --replication-factor 3 >/dev/null 2>&1
done
sleep 3
seq 1 $N | awk '{ printf "%d|v-%d\n", $1, $1 }' | kcat -P -K "|" -b "$BOOTS" -t eos-src -X acks=all 2>/dev/null
src_end=$("$K"/kafka-get-offsets.sh --bootstrap-server "$BOOTS" --topic eos-src 2>/dev/null | awk -F: '{ s += $3 } END { print s+0 }')
expect "records in eos-src" "$src_end" "$N"

# Small, paced transactions (100 records, 50 ms apart): about a minute of
# copying, so both failures land in the middle of it.
TXN_MAX_POLL_RECORDS=100 TXN_PAUSE_MS=50 eos copy eos-src eos-dst eos-copy-g eos-copy-tx $N > "$OUT/copy.out" &
copier=$!
progress() { grep '^progress=' "$OUT/copy.out" | tail -1 | cut -d= -f2; }

for round in 1 2; do
  for _ in $(seq 120); do
    p=$(progress); [ "${p:-0}" -ge $(( round * N / 4 )) ] && break; sleep 0.5
  done
  leader=$(current_leader)
  echo "-- round $round: $p records copied; killing the catalog leader, node $leader"
  node_kill "$leader"
  sleep 15
  node_start "$leader" >/dev/null || echo "  (node $leader did not restart)"
  wait_leader 30 >/dev/null
done

wait $copier; copier=
copy_out=$(cat "$OUT/copy.out")
echo "  copy: copied=$(val copied "$copy_out") aborts=$(val aborts "$copy_out") commit-timeouts=$(grep -c '^commit-timeout=' "$OUT/copy.out")"
expect "the copy finished" "$(val copied "$copy_out")" "$N"
expect "the copy was not fenced" "$(grep -c '^fenced=' "$OUT/copy.out")" "0"
counted=$(eos count eos-dst)
expect "records in eos-dst" "$(val records "$counted")" "$N"
expect "each exactly once" "$(val distinct "$counted")" "$N"
committed=$("$K"/kafka-consumer-groups.sh --bootstrap-server "$BOOTS" --describe --group eos-copy-g 2>/dev/null \
  | awk '$2 == "eos-src" && $4 ~ /^[0-9]+$/ { s += $4 } END { print s+0 }')
expect "the group's offsets are the end of eos-src" "$committed" "$N"
expect "panics" "$(panics)" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
