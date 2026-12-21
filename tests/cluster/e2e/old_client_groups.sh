#!/bin/bash
# A consumer group of an older Java client (Kafka 2.8) works on the cluster.
#
# A 3.7 producer writes 1000 records with acks=all; a Kafka 2.8.2 console
# consumer, in a group, reads them through two different nodes. Kafka 2.4-2.8
# clients look up their coordinator with FindCoordinator v3, the first
# flexible version: up to v2.23.5 the broker read v3 as v2 (a plain string
# where a compact one is sent), answered it with an error, and when it did
# parse, wrote the answer as v2, so the client failed with "Error reading
# byte array". Such a consumer group read 0 records.
#
# Usage: old_client_groups.sh <binary> <label>
# Needs: KAFKA_HOME (3.x) and KAFKA_OLD_HOME (a Kafka 2.8 distribution,
#        e.g. kafka_2.13-2.8.2); without KAFKA_OLD_HOME it is skipped (77).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
[ -n "${KAFKA_OLD_HOME:-}" ] && [ -x "$KAFKA_OLD_HOME/bin/kafka-console-consumer.sh" ] \
  || { echo "SKIP: set KAFKA_OLD_HOME to a Kafka 2.8 distribution"; exit 77; }
OLD="$KAFKA_OLD_HOME/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
WORK=$(mktemp -d); fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1; rm -rf "$WORK"' EXIT
sleep 5

$K/kafka-topics.sh --bootstrap-server localhost:9092 --create --topic old-client \
  --partitions 3 --replication-factor 3 >/dev/null 2>&1
seq 1 1000 | timeout 120 $K/kafka-console-producer.sh --bootstrap-server localhost:9092 \
  --topic old-client --producer-property acks=all >/dev/null 2>&1

for port in 9092 9093; do
  n=$(timeout 120 $OLD/kafka-console-consumer.sh --bootstrap-server localhost:$port --topic old-client \
        --group old-client-$port --from-beginning --max-messages 1000 --timeout-ms 60000 \
        2> "$WORK/consumer-$port.err" | sort -u | wc -l)
  if [ "$n" -eq 1000 ]; then
    ok "Kafka 2.8 consumer group via :$port read 1000 of 1000"
  else
    bad "Kafka 2.8 consumer group via :$port read $n of 1000: $(grep -aE 'Exception' "$WORK/consumer-$port.err" | grep -v TimeoutException | head -1 | cut -c1-200)"
  fi
done

# The group's offsets are committed: the 2.8 tool describes the group.
out=$(timeout 60 $OLD/kafka-consumer-groups.sh --bootstrap-server localhost:9092 --describe --group old-client-9092 2>&1)
lag=$(echo "$out" | awk '$1 == "old-client-9092" && $2 == "old-client" {s += $6} END {print s + 0}')
rows=$(echo "$out" | awk '$1 == "old-client-9092" && $2 == "old-client"' | wc -l)
[ "$rows" -eq 3 ] && [ "$lag" -eq 0 ] \
  && ok "Kafka 2.8 kafka-consumer-groups.sh: 3 partitions, lag 0" \
  || bad "Kafka 2.8 kafka-consumer-groups.sh: $rows partitions, lag $lag: $(echo "$out" | grep -iE 'exception|error' | head -1 | cut -c1-200)"

[ $fail -eq 0 ] && echo "PASS" || echo "FAIL"
exit $fail
