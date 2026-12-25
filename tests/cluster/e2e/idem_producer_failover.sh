#!/bin/bash
# An idempotent producer keeps exactly-once delivery while brokers fail.
#
# The producer numbers its batches per partition (producer id, epoch,
# sequence) and resends a batch whose answer it did not get. The partition
# leader recognises a resend by its sequence and does not write it again. That
# state must survive the leader: a new leader after a failover, and a broker
# after a restart, know each producer's last sequence from the log.
#
#   1. Three nodes; topics idem-r and idem-t, 4 partitions, replication 3.
#   2. Exact: one producer's batches (raw requests, chosen sequences) to
#      idem-r-0; its leader is killed twice, and after each failover the
#      resends are duplicates and the next batch is written; then the whole
#      cluster restarts (boot replay alone) and again; then the partition's
#      WAL is archived and the cluster restarts once more (the archive
#      alone): 60 records, each once.
#   3. Realistic: a stock Java idempotent producer (acks=all, 5 in flight) sends 300,000
#      records, while two brokers are killed (kill -9) in turn and restarted.
#      Every record is acknowledged, none refused, and the topic holds each
#      exactly once.
#
# Before: the sequences lived only in the leader's memory, so a new leader
# took a resend for new records (a duplicate) or refused the next batch.
#
# Usage: idem_producer_failover.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, a JDK (java runs the single-file TxnTool).
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
source "$(dirname "$0")/../catalog/lib.sh"
EOS_TOOL="$ROOT/tests/cluster/e2e/TxnTool.java"
N=${IDEM_N:-300000}
OUT="$DIR/data/idem-failover-$LABEL"
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
val() { printf '%s\n' "$2" | grep "^$1=" | tail -1 | cut -d= -f2-; }
tool() { java -cp "$KAFKA_HOME/libs/*" "$EOS_TOOL" "$1" "$BOOTS" "${@:2}" 2>"$OUT/tool-$1.err"; }

echo "=== $LABEL ($CHRONIK_BIN)"
cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
sender=
trap '[ -n "$sender" ] && kill $sender 2>/dev/null; cluster_stop' EXIT
rm -rf "$OUT"; mkdir -p "$OUT"
for t in idem-r idem-t; do
  "$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $t --partitions 4 --replication-factor 3 >/dev/null 2>&1
done
sleep 3

# Part 1, exact: batches of one producer with chosen sequences, resent after
# the partition's leader is killed.
echo "-- resends to a new leader"
ids=$(tool initpid)
pid=$(val pid "$ids"); epoch=$(val epoch "$ids")
send() { val error "$(tool seqsend idem-r 0 "$pid" "$epoch" "$1" 10)"; }
expect "producer id" "$(val error "$ids")" "NONE"
expect "sequence 0 written" "$(send 0)" "NONE"
expect "sequence 10 written" "$(send 10)" "NONE"
for round in 1 2; do
  leader=$(val leader "$(tool leader idem-r 0)")
  echo "   killing node $leader, the leader of idem-r-0"
  node_kill "$leader"
  last=$(( round * 10 ))
  expect "round $round: resend of sequence $last is a duplicate" "$(send $last)" "DUPLICATE_SEQUENCE_NUMBER"
  expect "round $round: resend of sequence 0 is a duplicate" "$(send 0)" "DUPLICATE_SEQUENCE_NUMBER"
  expect "round $round: sequence $(( last + 10 )) is written" "$(send $(( last + 10 )))" "NONE"
  node_start "$leader" >/dev/null || echo "  (node $leader did not restart)"
  sleep 5
done
# Round 3: the whole cluster restarts, so the leader knows the producer only
# from replaying its own WAL at boot.
echo "   restarting every node"
for n in 1 2 3; do node_kill $n; done
for n in 1 2 3; do node_start $n >/dev/null || echo "  (node $n did not restart)"; done
wait_leader 60 >/dev/null
expect "round 3: resend of sequence 30 is a duplicate" "$(send 30)" "DUPLICATE_SEQUENCE_NUMBER"
expect "round 3: resend of sequence 0 is a duplicate" "$(send 0)" "DUPLICATE_SEQUENCE_NUMBER"
expect "round 3: sequence 40 is written" "$(send 40)" "NONE"
# Round 4: the partition goes quiet, its WAL is archived and deleted on every
# node, and the cluster restarts: the log that said where the producer is
# lives only in the archive now (#289: up to v2.23.10 every node then knew
# nothing of the producer, and its next batch was refused as out of order,
# which a librdkafka producer takes as fatal).
wal_left() { find "$DIR"/data/node{1,2,3}/wal/idem-r/0 -name 'wal_*.log' -size +0 2>/dev/null | wc -l; }
for _ in $(seq 120); do [ "$(wal_left)" = 0 ] && break; sleep 3; done
expect "round 4: idem-r-0's WAL archived on every node (WAL files left)" "$(wal_left)" "0"
echo "   restarting every node"
for n in 1 2 3; do node_kill $n; done
for n in 1 2 3; do node_start $n >/dev/null || echo "  (node $n did not restart)"; done
wait_leader 60 >/dev/null
expect "round 4: resend of sequence 40 is a duplicate" "$(send 40)" "DUPLICATE_SEQUENCE_NUMBER"
expect "round 4: sequence 50 is written" "$(send 50)" "NONE"
r_end=$("$K"/kafka-get-offsets.sh --bootstrap-server "$BOOTS" --topic idem-r 2>/dev/null | awk -F: '{ s += $3 } END { print s+0 }')
r_count=$(tool count idem-r)
expect "idem-r-0 holds each batch once" "$r_end" "60"
expect "records read" "$(val records "$r_count")" "60"
expect "each once" "$(val distinct "$r_count")" "60"

# Part 2, realistic: a stock producer under failures.
echo "-- a stock idempotent producer while brokers fail"
IDEM_PAUSE_EVERY_MS=${IDEM_PAUSE_EVERY_MS:-1} tool idem idem-t $N > "$OUT/send.out" &
sender=$!
progress() { grep '^progress=' "$OUT/send.out" | tail -1 | cut -d= -f2; }

for round in 1 2; do
  for _ in $(seq 600); do
    p=$(progress); [ "${p:-0}" -ge $(( round * N / 3 )) ] && break; sleep 0.25
  done
  echo "-- round $round: $p records sent; killing node $round"
  node_kill "$round"
  sleep 10
  node_start "$round" >/dev/null || echo "  (node $round did not restart)"
done

wait $sender; sender=
sent=$(cat "$OUT/send.out")
echo "  send: acked=$(val acked "$sent") $(grep '^error=' "$OUT/send.out" | tr '\n' ' ')"
expect "every record acknowledged" "$(val acked "$sent")" "$N"
expect "no record refused" "$(grep -c '^error=' "$OUT/send.out")" "0"
end=$("$K"/kafka-get-offsets.sh --bootstrap-server "$BOOTS" --topic idem-t 2>/dev/null | awk -F: '{ s += $3 } END { print s+0 }')
counted=$(tool count idem-t)
expect "records in idem-t" "$(val records "$counted")" "$N"
expect "each exactly once" "$(val distinct "$counted")" "$N"
expect "end offsets" "$end" "$N"
expect "panics" "$(panics)" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
