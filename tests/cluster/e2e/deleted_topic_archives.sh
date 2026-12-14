#!/bin/bash
# A deleted topic's archives are never served, and archives of a topic the
# catalog does not know are removed by the deleted-topic sweep.
#
# The sweep is for what a deletion can miss: a node that installs a catalog
# snapshot taken after the delete never sees the delete itself. Here the
# leftovers are planted: one data directory archives "gone", another archives
# "kept", and gone's archives, raw segments and catalogue entries are copied
# into the second. One node then starts on it. Checks:
#   - a search of "gone" (and an all-topic search) finds none of its records,
#     while a search of "kept" finds it in full (before any sweep);
#   - the sweep removes "gone"'s search archives, catalogue entries and raw
#     segments, after two passes found it absent, and leaves "kept" alone;
#   - "kept" is still readable through Kafka and search afterwards.
#
# Usage: deleted_topic_archives.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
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
    "$bin" start --data-dir "$DIR" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
records() { seq 0 $((N - 1)) | awk -v w="$1" '{ printf "{\"n\":%d,\"message\":\"%s record %d\"}\n", $1, w, $1 }'; }
archived() { # topic [dir]: its search archives in the catalogue
  grep -o "\"topic\": \"$1\"" "${2:-$D}/segment_index.json" 2>/dev/null | wc -l
}
hits() { # body [index] -> total hits
  local url=localhost:6092/_search; [ -n "${2:-}" ] && url=localhost:6092/$2/_search
  curl -s -m 30 -X POST "$url" -H 'Content-Type: application/json' -d "$1" | jq -r '.hits.total.value // 0'
}
q() { echo "{\"query\":{\"match\":{\"value\":\"$1\"}},\"size\":0,\"track_total_hits\":true}"; }
archive_one() { # dir topic: archive N records of the topic in that data directory
  DIR=$1; start "$BIN"
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $2 --partitions 1 --replication-factor 1 >/dev/null 2>&1
  records "zz${2}zz" | kcat -P -b $B -t $2 -p 0 -X acks=1 2>/dev/null
  for _ in $(seq 60); do [ "$(archived $2 $1)" -gt 0 ] && break; sleep 3; done
  stop
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
OTHER=$D-other
rm -rf "$D" "$OTHER"; mkdir -p "$D" "$OTHER" "$(dirname "$LOG")"; : > "$LOG-server.log"
trap stop EXIT

archive_one "$OTHER" gone
archive_one "$D" kept
expect "both topics archived" "$([ "$(archived gone "$OTHER")" -gt 0 ] && [ "$(archived kept)" -gt 0 ] && echo yes)" "yes"
# Plant gone's catalogue entries, search archives and raw segments in $D.
jq -s '.[0] + {"gone-0": .[1]["gone-0"]}' "$D/segment_index.json" "$OTHER/segment_index.json" > "$D/segment_index.json.new" \
  && mv "$D/segment_index.json.new" "$D/segment_index.json"
(cd "$OTHER" && find . -type d -name gone \( -path '*tantivy_indexes*' -o -path '*segments*' \)) | while read -r dir; do
  mkdir -p "$D/$(dirname "$dir")"; cp -r "$OTHER/$dir" "$D/$dir"
done
expect "gone planted" "$([ "$(archived gone)" -gt 0 ] \
  && [ "$(find "$D" -path '*tantivy_indexes/gone/*' -type f | wc -l)" -gt 0 ] \
  && [ "$(find "$D" -path '*segments/gone/*' -name '*.segment' | wc -l)" -gt 0 ] && echo yes)" "yes"

DIR=$D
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
