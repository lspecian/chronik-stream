#!/bin/bash
# A raw segment holds each batch once, whatever the producer compressed it
# with (#269).
#
# A batch was archived as its decoded records plus the wire bytes a fetch
# returns. Decoded records compress well in the segment; records the producer
# compressed do not compress again, so a producer with compression.type=zstd
# left raw segments 88% larger than one that sent the same records
# uncompressed. Now only the wire batch is stored and decoded on read.
#
# One node, one topic per codec (none, zstd, gzip, snappy, lz4), the same
# records into each, archived with the WAL reclaimed. Checks:
#   - the raw segments of the zstd and gzip topics are within a tenth of those of
#     the uncompressed topic, and those of the snappy and lz4 topics (codecs
#     that compress less) within a quarter of it;
#   - every topic reads back intact and in order, CRCs checked, with large and
#     with 64 KB fetches, and by a Java consumer;
#   - the same after a restart.
#
# Usage: raw_segment_one_copy.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
command -v kcat >/dev/null || { echo "SKIP: kcat not installed"; exit 77; }
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/rawone-$LABEL; LOG=tests/cluster/logs/rawone-$LABEL
B=localhost:9092; N=200000; CODECS="none zstd gzip snappy lz4"
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
expect() { [ "$2" = "$3" ] && ok "$1: $2" || bad "$1: got '$2', want '$3'"; }
# JSON log records with an id no two share, as a client's would have.
records() {
  awk -v n=$N 'BEGIN { srand(42); split("info warn error debug", lv, " ");
    for (o = 0; o < n; o++) printf "{\"n\":%d,\"level\":\"%s\",\"service\":\"svc-%d\",\"trace_id\":\"%08x%08x%08x%08x\",\"body\":\"request %d answered in %d ms\"}\n",
      o, lv[o % 4 + 1], o % 13, rand() * 4294967295, rand() * 4294967295, rand() * 4294967295, rand() * 4294967295, o, o % 900 }'
}
bytes() { find "$D/segments/segments/rawone-$1" -name '*.segment' -printf '%s\n' 2>/dev/null | awk '{s += $1} END {print s + 0}'; }
pid=
start() {
  CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
archived() { # codec: its segment is written and the WAL copy reclaimed
  [ "$(bytes "$1")" -gt 0 ] && [ "$(find "$D/wal/rawone-$1/0" -type f -size +0 2>/dev/null | wc -l)" = 0 ]
}
consumed() { # codec [kcat -X ...] -> sha of the values read back
  local c=$1; shift
  timeout 120 kcat -C -b $B -t "rawone-$c" -p 0 -o beginning -c $N -X check.crcs=true "$@" -q -f '%s\n' 2>/dev/null | sha256sum | cut -c1-16
}
java_consumed() { # codec -> sha of the values a Java consumer read (it checks every batch's CRC)
  timeout 120 "$K/kafka-console-consumer.sh" --bootstrap-server $B --topic "rawone-$1" --partition 0 --offset earliest \
    --max-messages $N --timeout-ms 60000 2>/dev/null | sha256sum | cut -c1-16
}
small() { echo "-X fetch.max.bytes=65536 -X message.max.bytes=65536 -X fetch.message.max.bytes=65536"; }
check_reads() { # phase
  local c
  for c in $CODECS; do
    expect "$1, $c: read back" "$(consumed $c)" "$want"
    # shellcheck disable=SC2046
    expect "$1, $c: 64 KB fetches" "$(consumed $c $(small))" "$want"
  done
  expect "$1, zstd: a Java consumer" "$(java_consumed zstd)" "$want"
  expect "$1, lz4: a Java consumer" "$(java_consumed lz4)" "$want"
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
trap stop EXIT
records > "$D/records.jsonl"
want=$(sha256sum < "$D/records.jsonl" | cut -c1-16)

start
for c in $CODECS; do
  "$K/kafka-topics.sh" --bootstrap-server $B --create --topic "rawone-$c" --partitions 1 >/dev/null 2>&1
  kcat -P -b $B -t "rawone-$c" -p 0 -z "$c" -X acks=1 < "$D/records.jsonl" 2>/dev/null
done
for _ in $(seq 100); do
  left=0; for c in $CODECS; do archived "$c" || left=$((left + 1)); done
  [ $left = 0 ] && break
  sleep 3
done
[ "${left:-1}" = 0 ] && ok "all five topics archived, their WAL reclaimed" || bad "$left topics not archived with the WAL reclaimed within 5 minutes"

none=$(bytes none)
echo "  ..   raw segments: $(for c in $CODECS; do printf '%s %s  ' "$c" "$(bytes "$c")"; done)"
for c in zstd gzip; do
  [ "$(bytes $c)" -le $((none + none / 10)) ] && ok "$c: $(bytes $c) bytes, within a tenth of uncompressed ($none)" \
    || bad "$c: $(bytes $c) bytes, uncompressed takes $none (+$(( ($(bytes $c) - none) * 100 / none ))%)"
done
for c in snappy lz4; do
  [ "$(bytes $c)" -le $((none + none / 4)) ] && ok "$c: $(bytes $c) bytes, within a quarter of uncompressed ($none)" \
    || bad "$c: $(bytes $c) bytes, uncompressed takes $none (+$(( ($(bytes $c) - none) * 100 / none ))%)"
done
check_reads "after archiving"

stop; start
check_reads "after a restart"

rm -f "$D/records.jsonl"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
