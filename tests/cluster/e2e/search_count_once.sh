#!/bin/bash
# A count or aggregation counts every record once, also at the moment its
# archive appears (#257).
#
# Records are in the hot index until an archive covers them. A search counted
# the archives listed in the catalogue and, from the hot index, the offsets
# above its own note of what is archived: a note made a moment after the
# catalogue entry. A search in between counted the new archive's records in
# both, for some tens of milliseconds, once per archive.
#
# One node, small WAL segments (many archives per indexer run), a 3-partition
# searchable topic written at 5,000 records/s for 100 s. Meanwhile, as fast as
# it goes: per partition, doc_count must be max(offset) + 1 (offsets start at
# 0 without gaps), never more (counted twice) and never less (left out).
#
# Usage: search_count_once.sh <binary> <label>
# Needs: KAFKA_HOME, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
command -v jq >/dev/null || { echo "SKIP: jq not installed"; exit 77; }
D=tests/cluster/data/count-once-$LABEL; LOG=tests/cluster/logs/count-once-$LABEL
B=localhost:9092; T=cnt; N=${COUNT_ONCE_N:-500000}; RATE=${COUNT_ONCE_RATE:-5000}
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_WAL_ROTATION_SIZE=200KB \
  CHRONIK_HOT_TEXT_MAX_DOCS=2000 \
  "$BIN" start --data-dir "$D/data" > "$LOG-server.log" 2>&1 &
pid=$!
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
trap stop EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 --replication-factor 1 >/dev/null 2>&1
sleep 2

Q='{"query":{"match_all":{}},"size":0,"track_total_hits":true,"aggs":{"p":{"terms":{"field":"partition"},"aggs":{"mx":{"max":{"field":"offset"}}}}}}'
# "<partition> <doc_count> <max offset>" per partition, and the total.
poll() {
  curl -s -m 30 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' -d "$Q" \
    | jq -r '(.aggregations.p.buckets[] | "\(.key) \(.doc_count) \(.mx.value | floor)"), "total \(.hits.total.value) \([.aggregations.p.buckets[].doc_count] | add // 0)"'
}

"$K/kafka-producer-perf-test.sh" --topic $T --num-records $N --record-size 100 --throughput $RATE \
  --producer-props bootstrap.servers=$B acks=1 > "$LOG-produce.log" 2>&1 &
producer=$!
polls=0; over=0; under=0; totals=0
: > "$LOG-bad.txt"; : > "$LOG-polls.txt"
declare -A short
# The offsets missing among a partition's newest 400 hits, as "from..to".
holes() {
  curl -s -m 30 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' \
    -d "{\"query\":{\"term\":{\"partition\":$1}},\"size\":400,\"sort\":[{\"offset\":\"desc\"}],\"_source\":false}" \
    | jq -r '[.hits.hits[].sort[0] | floor] | sort | . as $o
        | [range(1; length) | select($o[.] != $o[. - 1] + 1) | "\($o[. - 1] + 1)..\($o[.] - 1)"]
        | "newest \($o | length) hits \($o[0])..\($o[-1]), missing: \(if length == 0 then "none" else join(" ") end)"'
}
while kill -0 $producer 2>/dev/null; do
  out=$(poll); polls=$((polls + 1)); now=$(date +%s%3N)
  while read -r a b c; do
    [ -z "$a" ] && continue
    if [ "$a" = total ]; then
      [ "$b" = "$c" ] || { totals=$((totals + 1)); echo "poll $polls: hits.total $b, buckets $c" >> "$LOG-bad.txt"; }
      continue
    fi
    echo "$polls $now $a $b $c" >> "$LOG-polls.txt"
    if [ "$b" -gt $((c + 1)) ]; then
      over=$((over + 1)); echo "poll $polls: partition $a doc_count $b, max offset $c" >> "$LOG-bad.txt"
    elif [ "$b" -lt $((c + 1)) ]; then
      under=$((under + 1))
      # Once per episode: which offsets are missing.
      [ -z "${short[$a]:-}" ] && echo "poll $polls: partition $a doc_count $b, max offset $c; $(holes "$a")" >> "$LOG-bad.txt"
      short[$a]=1
    else
      short[$a]=
    fi
  done <<< "$out"
done
wait $producer
archives=$(curl -s -m 5 localhost:13092/metrics | awk '$1 ~ /^chronik_archive_builds_total/ { s += $2 } END { print s + 0 }')
echo "  $polls polls while $N records were written; $archives archives built"
head -5 "$LOG-bad.txt" | sed 's/^/  /'
expect "enough polls to mean something" "$([ $polls -ge 500 ] && echo yes || echo "no ($polls)")" "yes"
expect "archives appeared meanwhile" "$([ "$archives" -ge 20 ] && echo yes || echo "no ($archives)")" "yes"
expect "partitions counted twice" "$over" "0"
expect "partitions with records left out" "$under" "0"
expect "hits.total differing from the buckets" "$totals" "0"
sleep 3
expect "every record counted at the end" "$(poll | awk '$1 == "total" { print $2 }')" "$N"
expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
