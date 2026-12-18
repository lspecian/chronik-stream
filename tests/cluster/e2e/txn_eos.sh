#!/bin/bash
# Kafka transactions are exactly-once (one node), with the stock Java client.
#
# Before: offsets sent in a transaction (TxnOffsetCommit) were committed at
# once, so an aborted transaction still moved its consumer group on and its
# input was never processed again; a transaction left open was never timed
# out, so read_committed readers stayed behind it for good; and a new
# producer with the same transactional id did not abort the open
# transaction of the session it replaced.
#
#   1. Offsets sent in an aborted transaction are not committed; offsets of
#      a committed one are, and only at commit.
#   2. A transaction open past its timeout is aborted by the broker: the last
#      stable offset reaches the log end, its records are not readable
#      committed, and its producer is fenced.
#   3. A new producer with the same transactional id aborts the open
#      transaction it replaces; the old producer is fenced.
#   4. An exactly-once copy of 20,000 records (consume, produce, offsets in
#      one transaction) writes each record once.
#
# Usage: txn_eos.sh <binary> <label>
# Needs: KAFKA_HOME (and its JDK), kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/txneos-$LABEL; LOG=tests/cluster/logs/txneos-$LABEL
B=localhost:9092; N=20000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
tool() { timeout 300 java -cp "$KAFKA_HOME/libs/*" tests/cluster/e2e/TxnTool.java "$1" $B "${@:2}" 2>>"$LOG-tool.err"; }
val() { grep "^$1=" <<<"$2" | head -1 | cut -d= -f2-; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-tool.err"
CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null' EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
for t in eos-in eos-in-out eos-timeout eos-reinit; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 1 --replication-factor 1 >/dev/null 2>&1
done
$K/kafka-topics.sh --bootstrap-server $B --create --topic eos-src --partitions 4 --replication-factor 1 >/dev/null 2>&1
$K/kafka-topics.sh --bootstrap-server $B --create --topic eos-dst --partitions 4 --replication-factor 1 >/dev/null 2>&1
seq 1 100 | kcat -P -b $B -t eos-in -p 0 2>/dev/null
sleep 2

echo "-- 1. offsets inside the transaction"
out=$(tool offsets eos-in eos-g1 txn-offsets)
expect "aborted transaction leaves the group uncommitted" "$(val after-abort "$out")" "none"
expect "offsets wait for the commit" "$(val before-commit "$out")" "none"
expect "committed transaction commits them" "$(val after-commit "$out")" "70"

echo "-- 2. a transaction past its timeout is aborted"
out=$(tool timeout eos-timeout txn-timeout 3000 15000)
expect "read_committed stops below the open transaction" "$(val lso-while-open "$out")" "held"
expect "last stable offset reaches the log end" "$(val lso-at-end "$out")" "yes"
expect "its records are not committed" "$(val committed-records "$out")" "0"
expect "its producer is fenced" "$(val late-commit "$out" | grep -cE 'ProducerFenced|InvalidProducerEpoch|InvalidTxnState')" "1"

echo "-- 3. a new session aborts the open transaction it replaces"
out=$(tool reinit eos-reinit txn-reinit)
expect "the old producer is fenced" "$(val zombie-commit "$out" | grep -cE 'ProducerFenced|InvalidProducerEpoch')" "1"
expect "only the new session's records are committed" "$(val committed-records "$out")" "3"
expect "none of the replaced session's" "$(val first-session-records "$out")" "0"
expect "last stable offset reaches the log end" "$(val lso-at-end "$out")" "yes"

echo "-- 4. exactly-once copy of $N records"
seq 1 $N | kcat -P -b $B -t eos-src 2>/dev/null
out=$(tool copy eos-src eos-dst eos-copy txn-copy $N)
expect "copied" "$(val copied "$out")" "$N"
out=$(tool count eos-dst)
expect "records in the output" "$(val records "$out")" "$N"
expect "each once" "$(val distinct "$out")" "$N"

expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
