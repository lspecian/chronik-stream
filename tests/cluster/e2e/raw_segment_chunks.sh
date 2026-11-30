#!/bin/bash
# Raw archive segments are written in chunks a fetch reads one at a time, and
# segments written as one zstd stream (v2.19.3 to v2.20.11) still read.
#
# A fetch of archived records used to decompress and decode its whole raw
# segment (tens of MB) to serve one or a few MB: with consumers' default 1 MB
# fetches, archived reads ran at 11.5 MB/s, CPU-bound. Chunked segments carry an
# index; a fetch reads the head and the chunk(s) holding its offsets.
#
# One node: the previous binary archives topic A (one zstd stream), then this
# one, on the same data directory, archives topic B (same records). Checks:
#   - A's segment is a zstd stream, B's is chunked with several chunks;
#   - with the WAL reclaimed, every record of both topics reads back intact and
#     in order, with large and with small (64 KB) fetches;
#   - a consumer starting mid-segment gets exactly the offset it asked for;
#   - the same after a restart.
#
# Usage: raw_segment_chunks.sh <binary> <previous-binary> <label>
# Needs: kcat.
set -u
BIN=${1:?binary under test}; PREV=${2:?previous binary (writes one-stream zstd segments)}; LABEL=${3:?label}
prev_ver=$("$PREV" version 2>/dev/null | sed -n "s/^Chronik Server v//p" | head -1)
if [ -z "$prev_ver" ] || [ "$(printf "%s\n" "$prev_ver" 2.19.3 | sort -V | head -1)" != 2.19.3 ] \
  || [ "$(printf "%s\n" "$prev_ver" 2.20.11 | sort -V | tail -1)" != 2.20.11 ]; then
  echo "WRONG BASELINE: the previous binary is v${prev_ver:-unknown}; this check needs one that writes one-stream zstd segments (v2.19.3 to v2.20.11)"
  exit 2
fi
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/rawc-$LABEL; LOG=tests/cluster/logs/rawc-$LABEL
B=localhost:9092; N=200000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
seg() { ls "$D"/segments/segments/"$1"/0/*.segment 2>/dev/null | head -1; }
records() { seq 0 $((N - 1)) | awk '{ printf "{\"level\":\"INFO\",\"service\":\"svc-%d\",\"n\":%d,\"message\":\"request handled in %d ms\"}\n", $1 % 13, $1, $1 % 97 }'; }
start() { # binary
  CHRONIK_ADVERTISED_ADDR=localhost "$1" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
archive() { # topic: produce N records, wait until archived and the WAL copy reclaimed
  records | kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null
  for _ in $(seq 80); do
    [ -n "$(seg "$1")" ] && [ "$(find "$D/wal/$1/0" -type f -size +0 2>/dev/null | wc -l)" = 0 ] && return 0
    sleep 3
  done
  echo "  FAIL $1: not archived with the WAL reclaimed within 4 minutes"; fail=1
}
consumed() { # topic [kcat -X ...] -> sha of the values read back
  local t=$1; shift
  timeout 120 kcat -C -b $B -t "$t" -p 0 -o beginning -c $N -X check.crcs=true "$@" -q -f '%s\n' 2>/dev/null | sha256sum | cut -c1-16
}
small() { echo "-X fetch.max.bytes=65536 -X message.max.bytes=65536 -X fetch.message.max.bytes=65536"; }
first_offset() { # topic offset -> the first offset a consumer starting there gets
  timeout 60 kcat -C -b $B -t "$1" -p 0 -o "$2" -c 1 -q -f '%o\n' 2>/dev/null | head -1
}
check_reads() { # phase
  expect "$1: stream segment read back" "$(consumed rawsa)" "$want"
  expect "$1: chunked segment read back" "$(consumed rawsb)" "$want"
  # shellcheck disable=SC2046
  expect "$1: stream segment, 64 KB fetches" "$(consumed rawsa $(small))" "$want"
  # shellcheck disable=SC2046
  expect "$1: chunked segment, 64 KB fetches" "$(consumed rawsb $(small))" "$want"
  expect "$1: chunked, start mid-segment" "$(first_offset rawsb 123457)" "123457"
  expect "$1: stream, start mid-segment" "$(first_offset rawsa 123457)" "123457"
}

echo "=== $LABEL ($BIN, previous $PREV)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
trap stop EXIT
want=$(records | sha256sum | cut -c1-16)

start "$PREV"
archive rawsa
stop
start "$BIN"
archive rawsb
a=$(seg rawsa); b=$(seg rawsb)
expect "previous binary's segment is one zstd stream" "$(head -c 8 "$a")" "CHRNKZ1"
expect "this binary's segment is chunked" "$(head -c 8 "$b")" "CHRNKC1"
chunks=$(od -An -t u8 -j 12 -N 8 "$b" | tr -d ' ')
expect "in several chunks" "$([ "${chunks:-0}" -ge 5 ] && echo yes || echo "no: ${chunks:-?}")" "yes"
echo "raw segments: stream $(stat -c %s "$a") bytes, chunked $(stat -c %s "$b") bytes in $chunks chunks"
check_reads "after archiving"

stop; start "$BIN"
check_reads "after a restart"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
