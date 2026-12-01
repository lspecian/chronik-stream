#!/bin/bash
# A deleted topic's archives are never served, and what older versions left
# behind is removed.
#
# Up to v2.16.9 deleting a topic left its archives (raw segments, search
# archives and their catalogue entries) on every node. On a live cluster one
# node still held 211 search archives of 123 deleted topics, and an all-topic
# search answered with their records.
#
# One node: the old binary archives two searchable topics, "gone" and "kept",
# then deletes "gone" (its archives stay). This binary starts on the same data
# directory. Checks:
#   - a search of "gone" (and an all-topic search) finds none of its records,
#     while a search of "kept" finds it in full (before any sweep; topic
#     searches read archives this old, all-topic searches do not);
#   - the sweep removes "gone"'s search archives, catalogue entries and raw
#     segments, after two passes found it absent, and leaves "kept" alone;
#   - "kept" is still readable through Kafka and search afterwards.
#
# Usage: deleted_topic_archives.sh <binary> <old-binary> <label>
# Needs: KAFKA_HOME, kcat, jq. <old-binary>: v2.16.9 or earlier.
set -u
BIN=${1:?binary under test}; OLD=${2:?old binary (v2.16.9 or earlier: deletion left archives)}; LABEL=${3:?label}
old_ver=$("$OLD" version 2>/dev/null | sed -n "s/^Chronik Server v//p" | head -1)
if [ -z "$old_ver" ] || [ "$(printf "%s\n" "$old_ver" 2.16.9 | sort -V | tail -1)" != 2.16.9 ]; then
  echo "WRONG BASELINE: the old binary is v${old_ver:-unknown}; this check needs v2.16.9 or earlier (deletion left archives)"
  exit 2
fi
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/deltopic-$LABEL; LOG=tests/cluster/logs/deltopic-$LABEL
B=localhost:9092; N=3000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
start() { # binary [env...]
  local bin=$1; shift
  env "$@" CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_WAL_ROTATION_SIZE=64KB \
    "$bin" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
records() { seq 0 $((N - 1)) | awk -v w="$1" '{ printf "{\"n\":%d,\"message\":\"%s record %d\"}\n", $1, w, $1 }'; }
archived() { # topic: its search archives in the catalogue
  grep -o "\"topic\": \"$1\"" "$D/segment_index.json" 2>/dev/null | wc -l
}
hits() { # body [index] -> total hits
  local url=localhost:6092/_search; [ -n "${2:-}" ] && url=localhost:6092/$2/_search
  curl -s -m 30 -X POST "$url" -H 'Content-Type: application/json' -d "$1" | jq -r '.hits.total.value // 0'
}
# The record value: archives written by v2.16.9 have no per-field index.
q() { echo "{\"query\":{\"match\":{\"value\":\"$1\"}},\"size\":0,\"track_total_hits\":true}"; }

echo "=== $LABEL ($BIN, old $OLD)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
trap stop EXIT

start "$OLD"
for t in gone kept; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 1 --replication-factor 1 >/dev/null 2>&1
  records "zz${t}zz" | kcat -P -b $B -t $t -p 0 -X acks=1 2>/dev/null
done
for _ in $(seq 60); do [ "$(archived gone)" -gt 0 ] && [ "$(archived kept)" -gt 0 ] && break; sleep 3; done
expect "old binary archived both topics" "$([ "$(archived gone)" -gt 0 ] && [ "$(archived kept)" -gt 0 ] && echo yes)" "yes"
$K/kafka-topics.sh --bootstrap-server $B --delete --topic gone >/dev/null 2>&1
sleep 5
left=$(archived gone)
expect "the old binary's delete left gone's archives" "$([ "$left" -gt 0 ] && echo yes || echo "no: $left")" "yes"
stop

start "$BIN" CHRONIK_DELETED_TOPIC_SWEEP_DELAY_SECS=20 CHRONIK_DELETED_TOPIC_SWEEP_INTERVAL_SECS=15
sleep 5
expect "all-topic search finds none of gone's records" "$(hits "$(q zzgonezz)")" "0"
expect "a search of gone finds none" "$(hits "$(q zzgonezz)" gone)" "0"
expect "a search of kept finds it in full" "$(hits "$(q zzkeptzz)" kept)" "$N"

for _ in $(seq 40); do [ "$(archived gone)" = 0 ] && break; sleep 3; done
expect "the sweep removed gone's catalogue entries" "$(archived gone)" "0"
expect "and its search archives" "$(find "$D" -path '*tantivy_indexes/gone/*' -type f 2>/dev/null | wc -l)" "0"
expect "and its raw segments" "$(find "$D" -path '*segments/gone/*' -name '*.segment' 2>/dev/null | wc -l)" "0"
expect "kept's catalogue entries stay" "$([ "$(archived kept)" -gt 0 ] && echo yes)" "yes"
expect "kept still found in full" "$(hits "$(q zzkeptzz)" kept)" "$N"
expect "kept still readable through Kafka" \
  "$(timeout 60 kcat -C -b $B -t kept -p 0 -o beginning -c $N -q -f '%s\n' 2>/dev/null | wc -l)" "$N"
grep -q 'Deleted-topic sweep: removing' "$LOG-server.log" && echo "  ok   the sweep logged its work" || { echo "  FAIL the sweep logged nothing"; fail=1; }

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
