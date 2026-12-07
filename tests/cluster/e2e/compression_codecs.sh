#!/bin/bash
# Every compression codec, from the Java client and librdkafka, lands and reads back.
#
# Kafka carries LZ4 in the LZ4 frame format. Up to v2.22.2 Chronik read it as
# the size-prefixed block format, so every LZ4 batch a real client produced was
# refused ("LZ4 decompression failed: the offset to copy is not contained in
# the decompressed buffer"): the producer retried until its delivery timeout
# and nothing was written. The other codecs worked.
#
# Here, on one node, for none/gzip/snappy/lz4/zstd: 5,000 numbered lines from
# the Java console producer and 5,000 from kcat (librdkafka), each into its own
# topic; then the end offset must be 5,000, kcat must read back exactly the
# lines sent, and the Java consumer (which checks CRCs and decompresses) must
# read all 5,000. LZ4 also from librdkafka speaking the old message formats:
# magic 1, and magic 0 (whose frame header checksum covers the magic bytes,
# KAFKA-3160).
#
# Usage: compression_codecs.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/codecs-$LABEL; LOG=tests/cluster/logs/codecs-$LABEL
B=localhost:9092
N=5000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
end_offset() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" 2>/dev/null | cut -d: -f3; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D" > "$LOG-server.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; wait $pid 2>/dev/null' EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done

CODECS="none gzip snappy lz4 zstd"
TOPICS=""
for c in $CODECS; do TOPICS="$TOPICS java-$c rdk-$c"; done
TOPICS="$TOPICS rdk-lz4-magic1 rdk-lz4-magic0"
for t in $TOPICS; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 1 --replication-factor 1 >/dev/null 2>&1
done
sleep 2
seq 1 $N > "$LOG-sent"

for c in $CODECS; do
  $K/kafka-console-producer.sh --bootstrap-server $B --topic java-$c \
    --producer-property compression.type=$c --producer-property linger.ms=20 \
    --producer-property delivery.timeout.ms=30000 --producer-property request.timeout.ms=10000 \
    < "$LOG-sent" > "$LOG-java-$c.log" 2>&1
  kcat -P -b $B -t rdk-$c -p 0 -z $c -X linger.ms=20 -X message.timeout.ms=30000 \
    < "$LOG-sent" 2> "$LOG-rdk-$c.log"
done
# librdkafka picks the message format from the broker version it assumes.
kcat -P -b $B -t rdk-lz4-magic1 -p 0 -z lz4 -X api.version.request=false -X broker.version.fallback=0.10.0 \
  -X message.timeout.ms=30000 < "$LOG-sent" 2> "$LOG-rdk-lz4-magic1.log"
kcat -P -b $B -t rdk-lz4-magic0 -p 0 -z lz4 -X api.version.request=false -X broker.version.fallback=0.9.0 \
  -X message.timeout.ms=30000 < "$LOG-sent" 2> "$LOG-rdk-lz4-magic0.log"
sleep 2

for t in $TOPICS; do
  echo "--- $t"
  expect "$t: end offset" "$(end_offset $t)" "$N"
  kcat -C -b $B -t $t -p 0 -o beginning -e -q 2>/dev/null > "$LOG-$t.kcat"
  expect "$t: kcat reads back the lines sent" "$(cmp -s "$LOG-$t.kcat" "$LOG-sent" && echo same || echo "differ ($(wc -l < "$LOG-$t.kcat") lines)")" "same"
  $K/kafka-console-consumer.sh --bootstrap-server $B --topic $t --from-beginning \
    --max-messages $N --timeout-ms 30000 > "$LOG-$t.java" 2> "$LOG-$t.java.err"
  expect "$t: Java consumer reads all" "$(sort -n "$LOG-$t.java" | cmp -s - "$LOG-sent" && echo all || echo "$(wc -l < "$LOG-$t.java") lines")" "all"
done
expect "server: decompression errors" "$(grep -c 'decompression failed' "$LOG-server.log")" "0"

[ $fail = 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
