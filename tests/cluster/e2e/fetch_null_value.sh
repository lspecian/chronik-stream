#!/bin/bash
# A record without a value (a tombstone) is fetched without one, from every
# tier, and an empty value stays empty.
#
# A fetch is served from the original batches where a tier has them (WAL, raw
# segments) and from batches rebuilt from records otherwise: the search
# archive when the raw tier lacks the records, and the parsed-records path
# (when no tier answers with batches; ListOffsets by timestamp, which reads
# the fetch buffer of acks=0 writes too). Up to v2.23.11 the parsed-records
# path turned a null value into an empty one and dropped null header values,
# its buffer decoder read compressed batches as if they were not and panicked
# on a null header value, and the search archive tier was never attached:
# records only the archive held were never served, the consumer fetched
# empty answers in a loop.
#
# One node, small WAL segments, a searchable topic of one partition: a
# tombstone, an empty value and another tombstone, then 3,000 fillers (from an
# idempotent producer: their archived batches carry its id and sequences, and
# are served as those batches again, a CRC-checking consumer reading every
# offset once), all archived and their WAL gone. A consumer must read offsets 0 and 2 as NULL
# and 1 as empty (kcat `%S`: -1 for NULL):
#   - while the records are in the WAL;
#   - from the raw segments, before and after a restart;
#   - from the search archive, the raw segments removed (and every record).
# Then acks=0 writes (the fetch buffer), uncompressed and gzip, with a record
# with a null header value: read back the same, and ListOffsets by timestamp
# over them answers the first offset (its search reads the buffer).
#
# Usage: fetch_null_value.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
command -v kcat >/dev/null || { echo "SKIP: kcat not installed"; exit 77; }
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/nullfetch-$LABEL; LOG=tests/cluster/logs/nullfetch-$LABEL
B=localhost:9092; METRICS=13998; T=nullv
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
pid=
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS CHRONIK_WAL_ROTATION_SIZE=100KB RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
# topic -> "offset:value length" of its first three records
first3() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o beginning -c 3 -Z -q -X check.crcs=true -f '%o:%S\n' 2>/dev/null | tr '\n' ' '; }
WANT="0:-1 1:0 2:-1 "
# topic [kcat -P options...]: the three records, then fillers
write() {
  local t=$1; shift
  printf 't0\t\n' | kcat -P -b $B -t "$t" -p 0 -K '\t' -Z "$@" 2>/dev/null
  printf 'e1\t\n' | kcat -P -b $B -t "$t" -p 0 -K '\t' "$@" 2>/dev/null
  printf 't2\t\n' | kcat -P -b $B -t "$t" -p 0 -K '\t' -Z "$@" 2>/dev/null
}
fillers() { # topic count
  seq 1 "$2" | awk '{ printf "f%d\tfiller record %d, long enough that a few hundred of them fill a WAL segment: %s\n", $1, $1, "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy" }' \
    | kcat -P -b $B -t "$1" -p 0 -K '\t' -X enable.idempotence=true 2>/dev/null
}
raw() { ls "$D"/segments/segments/$T/0/*.segment 2>/dev/null; }
wal_holds_start() { # does the WAL still hold offset 0? its oldest segment file is the first one written
  ls "$D"/wal/$T/0/ 2>/dev/null | grep -q '_0\.log$'
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT
"$K/kafka-topics.sh" --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
"$K/kafka-configs.sh" --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config searchable=true >/dev/null 2>&1
sleep 3
write $T -X acks=1
expect "in the WAL" "$(first3 $T)" "$WANT"

fillers $T 3000
for _ in $(seq 90); do
  [ -n "$(raw)" ] && ! wal_holds_start && find "$D"/segments/tantivy_indexes/$T -name '*.tar' 2>/dev/null | grep -q . && break
  sleep 2
done
expect "archived, the WAL gone" "$( [ -n "$(raw)" ] && ! wal_holds_start && echo yes || echo "no (raw: $(raw | wc -l), WAL: $(ls "$D"/wal/$T/0/ 2>/dev/null | head -3 | tr '\n' ' '))")" "yes"
expect "from the raw segments" "$(first3 $T)" "$WANT"

stop; start
expect "from the raw segments, after a restart" "$(first3 $T)" "$WANT"
# The raw tier loses them (removed while the node is down: a running node
# may still hold a segment it read): the search archive serves them.
stop; rm -f "$D"/segments/segments/$T/0/*.segment; start
expect "from the search archive (raw segments gone)" "$(first3 $T)" "$WANT"
expect "from the search archive: every record" "$(timeout 60 kcat -C -b $B -t $T -p 0 -o beginning -e -q -X check.crcs=true -f '%o\n' 2>/dev/null | wc -l)" "3003"
expect "from the search archive: every offset once, in order" "$(timeout 60 kcat -C -b $B -t $T -p 0 -o beginning -e -q -f '%o\n' 2>/dev/null | awk '$1 != NR - 1 { bad++ } END { print bad + 0 }')" "0"

# acks=0: the fetch buffer, uncompressed and compressed.
for z in none gzip; do
  t=nullbuf-$z
  "$K/kafka-topics.sh" --bootstrap-server $B --create --topic $t --partitions 1 >/dev/null 2>&1
  sleep 2
  before=$(($(date +%s%3N) - 1))
  write $t -X acks=0 -z $z
  # and a record with a null header value (kcat -H without "=")
  printf 'h3\tv3\n' | kcat -P -b $B -t $t -p 0 -K '\t' -H nullhdr -H h=1 -X acks=0 -z $z 2>/dev/null
  sleep 1
  expect "acks=0, $z: read back" "$(first3 $t)" "$WANT"
  expect "acks=0, $z: the record with a null header value" \
    "$(timeout 30 kcat -C -b $B -t $t -p 0 -o 3 -c 1 -Z -q -f '%o:%s:%h\n' 2>/dev/null)" "3:v3:nullhdr=NULL,h=1"
  at=$(timeout 30 "$K/kafka-get-offsets.sh" --bootstrap-server $B --topic $t --time $before 2>/dev/null | awk -F: '{ print $3 }')
  expect "acks=0, $z: ListOffsets by timestamp" "${at:-none}" "0"
done

expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
