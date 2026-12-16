#!/bin/bash
# Metadata v0 (librdkafka with broker.version.fallback=0.9.0) creates the
# topics it names, as Kafka does, and nothing else.
#
# Up to v2.23.2 a Metadata v0 request for all topics made the broker create
# `test` and `test-topic` (3 partitions each), and every topic any client had
# asked for since boot, a deleted one included; a v0 request naming a topic
# did not create it. Since v2.23.1 the resulting responses also tripped
# librdkafka 2.3's metadata parser ("tmpabuf memory shortage"), so a 0.9
# client could not produce at all.
#
# One node:
#   - a v0 listing of all topics creates none;
#   - a 0.9 producer to a new topic creates it and every record lands;
#   - a topic deleted after that stays deleted through further v0 listings.
#
# Usage: metadata_v0.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/metadata-v0-$LABEL; LOG=tests/cluster/logs/metadata-v0-$LABEL
B=localhost:9092; N=2000
V0=(-X api.version.request=false -X broker.version.fallback=0.9.0)
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
pid=
stop() { [ -n "$pid" ] && { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }; pid=; }
topics() { $K/kafka-topics.sh --bootstrap-server $B --list 2>/dev/null | grep -v '^__' | sort | paste -sd, -; }
end_offset() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" 2>/dev/null | awk -F: '{ s += $3 } END { print s + 0 }'; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
trap stop EXIT
CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D/data" > "$LOG-server.log" 2>&1 &
pid=$!
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done

kcat "${V0[@]}" -b $B -L > "$LOG-list1.log" 2>&1
expect "a v0 listing creates no topic" "$(topics)" ""

seq 1 $N | kcat "${V0[@]}" -P -b $B -t v0-new -z lz4 -X message.timeout.ms=30000 > "$LOG-produce.log" 2>&1
expect "a v0 producer creates the topic it names" "$(topics)" "v0-new"
expect "every record lands" "$(end_offset v0-new)" "$N"
expect "the 0.9 client parsed every metadata response" "$(grep -c 'PROTOERR' "$LOG-produce.log")" "0"

$K/kafka-topics.sh --bootstrap-server $B --delete --topic v0-new >/dev/null 2>&1
sleep 2
for _ in 1 2 3; do kcat "${V0[@]}" -b $B -L >> "$LOG-list2.log" 2>&1; done
expect "a deleted topic stays deleted" "$(topics)" ""

stop
[ "$fail" = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
