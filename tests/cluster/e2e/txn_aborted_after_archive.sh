#!/bin/bash
# A read_committed consumer never gets the records of an aborted or open
# transaction, also once they are archived and the broker has restarted.
#
# Before: the broker learned which transactions were aborted or open from
# the WAL alone. A segment that is archived has its WAL deleted, so after a
# restart the aborted transactions of archived records were forgotten and a
# read_committed consumer got their records; a transaction still open across
# the restart was readable too.
#
#   1. An aborted transaction stays unread after its records are archived and
#      the broker restarts.
#   2. A transaction open across a restart stays behind the last stable
#      offset, and unread once the broker aborts it at its timeout, also
#      after another restart.
#   3. The same after a kill -9 (the WAL is replayed on top of what the
#      archive said).
#   4. A topic deleted and created again starts without the old one's
#      aborted transactions.
#
# Usage: txn_aborted_after_archive.sh <binary> <label>
# Needs: KAFKA_HOME (and its JDK).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/txnarch-$LABEL; LOG=tests/cluster/logs/txnarch-$LABEL
B=localhost:9092; T=txnarch
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
tool() { timeout 300 java -cp "$KAFKA_HOME/libs/*" tests/cluster/e2e/TxnTool.java "$1" $B "${@:2}" 2>>"$LOG-tool.err"; }
val() { grep "^$1=" <<<"$2" | head -1 | cut -d= -f2-; }
pid=
start() {
  CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
  sleep 2
}
stop() { kill "$1" $pid 2>/dev/null; wait $pid 2>/dev/null; }
wal_files() { find "$D/wal/$T" -name 'wal_*.log' -size +0 2>/dev/null | wc -l; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-tool.err"; : > "$LOG-server.log"
start
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null' EXIT
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1

echo "-- 1. an aborted transaction, archived, after a restart"
tool txn $T txnarch-a 10 c commit 60000 >/dev/null
tool txn $T txnarch-a 10 a abort 60000 >/dev/null
expect "before the restart, a committed read" "$(val read "$(tool read $T committed)")" "c10"
stop -TERM; expect "the stop archived the log (WAL files left)" "$(wal_files)" "0"
start
expect "after the restart, a committed read" "$(val read "$(tool read $T committed)")" "c10"
expect "the aborted records are still in the log" "$(val read "$(tool read $T all)")" "a10 c10"

echo "-- 2. a transaction open across a restart"
tool txn $T txnarch-o 10 o leave 20000 >/dev/null
stop -TERM; start
out=$(tool read $T committed)
expect "still open: a committed read" "$(val read "$out")" "c10"
expect "still open: the last stable offset is its first record" "$(val end "$out")" "22"
for _ in $(seq 60); do
  [ "$(val end "$(tool read $T committed)")" = "$(val end "$(tool read $T all)")" ] && break
  sleep 1
done
expect "aborted at its timeout: a committed read" "$(val read "$(tool read $T committed)")" "c10"
stop -TERM; start
expect "and after another restart" "$(val read "$(tool read $T committed)")" "c10"
expect "nothing is lost from the log" "$(val read "$(tool read $T all)")" "a10 c10 o10"

echo "-- 3. after a kill -9"
tool txn $T txnarch-a 10 b abort 60000 >/dev/null
tool txn $T txnarch-a 10 d commit 60000 >/dev/null
stop -KILL; start
expect "a committed read" "$(val read "$(tool read $T committed)")" "c10 d10"
stop -TERM; start
expect "and once that is archived too" "$(val read "$(tool read $T committed)")" "c10 d10"

echo "-- 4. the topic deleted and created again"
$K/kafka-topics.sh --bootstrap-server $B --delete --topic $T >/dev/null 2>&1
for _ in $(seq 30); do [ -z "$(find "$D" -path "*txn-index/$T/*" 2>/dev/null)" ] && break; sleep 1; done
expect "its transaction state is gone" "$(find "$D" -path "*txn-index/$T/*" | wc -l)" "0"
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
tool txn $T txnarch-n 40 n commit 60000 >/dev/null
stop -TERM; start
expect "the new topic's committed records are all read" "$(val read "$(tool read $T committed)")" "n40"

errors=$(grep -ac " ERROR " "$LOG-server.log")
expect "ERROR lines in the server log" "$errors" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
