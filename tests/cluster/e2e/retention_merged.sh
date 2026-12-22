#!/bin/bash
# Retention and DeleteRecords on a partition whose archives and Parquet files
# have been merged (#206).
#
# Up to v2.23.5 retention lowered its cut to the start of any archive or
# Parquet file the cut fell inside, and merges make such files: once a
# partition's four oldest archives were merged into one, the cut fell to 0 and
# retention never deleted anything again. And no search or SQL read looked at
# the log start: records DeleteRecords removed stayed searchable and counted
# while they sat in a file that also held records it kept.
#
# Here, one node, two searchable columnar topics. Four bursts each, each
# archived to its own raw segment, archive and Parquet file; the merges turn
# those into one archive and one Parquet file; a fifth burst stays unmerged.
# Then:
#   - rb: retention.bytes = the size of the raw segments of bursts 3-5, so
#         bursts 1-2 go: the log start moves to burst 3, inside the merged
#         files (half of each below it);
#   - dr: DeleteRecords to the middle of burst 2 (37.5% of the merged files).
# For each: the earliest offset, records read from the beginning, search
# (counts, hits of a deleted burst's word and of a kept one's) and /_sql counts
# (twice, the second can come from the result cache; and uncached) are what
# lies at or above the log start. rb's merged files, half below the log start,
# are rewritten without it. The same after a restart.
#
# Usage: retention_merged.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/retention-merged-$LABEL; LOG=tests/cluster/logs/retention-merged-$LABEL
B=localhost:9092; PER=500; METRICS=13994
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
raw() { ls "$D"/segments/segments/"$1"/0/*.segment 2>/dev/null | sort -V; } # by offset: 500-999 before 1000-1499
archives() { find "$D" -path "*/$1/*" -name 'segment-*.tar' 2>/dev/null | sed 's|.*/segment-||; s|\.tar$||' | sort -n; }
merged_parquet() { find "$D" -path "*/$1/*" -name '*.merged.parquet' 2>/dev/null | sed 's|.*/||; s|\.merged\.parquet$||' | awk -F- '{ print $1 + 0 "-" $2 + 0 }' | sort -n; }
earliest() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" --time -2 2>/dev/null | awk -F: '{ print $3 }'; }
count_read() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o beginning -e -q -f '%o\n' 2>/dev/null | wc -l; }
search() { # topic body -> response
  curl -s -m 30 -X POST "localhost:6092/$1/_search" -H 'Content-Type: application/json' -d "$2"
}
total() { search "$1" "{\"query\":{\"match\":{\"value\":\"$2\"}},\"size\":0}" | jq -r '.hits.total.value // "error"'; }
all_total() { search "$1" '{"query":{"match_all":{}},"size":0}' | jq -r '.hits.total.value // "error"'; }
hits() { search "$1" "{\"query\":{\"match\":{\"value\":\"$2\"}},\"size\":2000}" | jq -r '.hits.hits | length'; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')" \
  | jq -r 'if .rows then (.rows[0] | to_entries[0].value | tostring) else "error: \(.error // "none")" end'; }
start() {
  CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DEFAULT_SEARCHABLE=true CHRONIK_METRICS_PORT=$METRICS \
    CHRONIK_RETENTION_DELAY_SECS=3 CHRONIK_RETENTION_CHECK_INTERVAL_SECS=3 \
    CHRONIK_ARCHIVE_MERGE_DELAY_SECS=3 CHRONIK_ARCHIVE_MERGE_INTERVAL_SECS=3 CHRONIK_ARCHIVE_MERGE_GRACE_SECS=3 \
    CHRONIK_COLUMNAR_MERGE_DELAY_SECS=3 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=3 CHRONIK_COLUMNAR_MERGE_GRACE_SECS=3 \
    CHRONIK_COLUMNAR_CATCHUP=false RUST_LOG=info \
    "$BIN" start --data-dir "$D" >> "$LOG-server.log" 2>&1 &
  pid=$!
  for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "  FAIL: server did not start"; exit 1
}
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
burst() { # topic n
  seq 1 $PER | awk -v b=$2 '{ printf "burst%dword record %d\n", b, $1 }' | kcat -P -b $B -t "$1" -p 0 -X acks=1 2>/dev/null
}

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"; : > "$LOG-server.log"
start
trap stop EXIT
TOPICS="rb dr"
for t in $TOPICS; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic "$t" --partitions 1 --replication-factor 1 \
    --config retention.ms=-1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$t" \
    --add-config columnar.enabled=true,columnar.partitioning=daily >/dev/null 2>&1
done
sleep 3
for b in 1 2 3 4; do
  for t in $TOPICS; do burst "$t" $b; done
  for _ in $(seq 40); do
    n=0; for t in $TOPICS; do [ "$(raw "$t" | wc -l)" -ge $b ] && n=$((n + 1)); done
    [ $n = 2 ] && break; sleep 2
  done
done
four="0-$((4 * PER - 1))"
for _ in $(seq 90); do
  n=0; for t in $TOPICS; do
    [ "$(archives "$t")" = "$four" ] && [ "$(merged_parquet "$t")" = "$four" ] && n=$((n + 1))
  done
  [ $n = 2 ] && break; sleep 2
done
for t in $TOPICS; do
  expect "$t: bursts 1-4 merged (archive, Parquet)" "$(archives "$t" | tr '\n' ' ')/ $(merged_parquet "$t" | tr '\n' ' ')" "$four / $four "
done
for t in $TOPICS; do burst "$t" 5; done
for _ in $(seq 40); do
  n=0; for t in $TOPICS; do [ "$(raw "$t" | wc -l)" -ge 5 ] && [ "$(sql "SELECT COUNT(*) FROM ${t}_cold WHERE random() >= 0")" = $((5 * PER)) ] && n=$((n + 1)); done
  [ $n = 2 ] && break; sleep 2
done
expect "rb: five raw segments" "$(raw rb | wc -l)" "5"

# rb: keep bursts 3-5 by size.
keep=$(raw rb | tail -3 | xargs stat -c %s | awk '{ s += $1 } END { print s }')
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name rb --add-config retention.bytes=$keep >/dev/null 2>&1
# dr: delete to the middle of burst 2.
dr_start=$((PER + PER / 2))
printf '{"partitions":[{"topic":"dr","partition":0,"offset":%d}],"version":1}\n' $dr_start > "$D/delete-records.json"
$K/kafka-delete-records.sh --bootstrap-server $B --offset-json-file "$D/delete-records.json" >/dev/null 2>&1
rb_start=$((2 * PER))
for _ in $(seq 30); do [ "$(earliest rb)" = $rb_start ] && break; sleep 2; done
sleep 4

check() { # when
  echo "$1:"
  for t in rb dr; do
    if [ $t = rb ]; then start_at=$rb_start; else start_at=$dr_start; fi
    left=$((5 * PER - start_at))
    expect "$t: earliest offset" "$(earliest $t)" "$start_at"
    expect "$t: records read" "$(count_read $t)" "$left"
    expect "$t: search count, match_all" "$(all_total $t)" "$left"
    expect "$t: search count, burst1word / burst2word / burst3word" \
      "$(total $t burst1word) $(total $t burst2word) $(total $t burst3word)" \
      "0 $(( start_at > 2 * PER ? 0 : 2 * PER - start_at > PER ? PER : 2 * PER - start_at )) $PER"
    expect "$t: search hits, burst1word / burst3word" "$(hits $t burst1word) $(hits $t burst3word)" "0 $PER"
    expect "$t: SQL COUNT(*), twice" "$(sql "SELECT COUNT(*) FROM $t") $(sql "SELECT COUNT(*) FROM $t")" "$left $left"
    expect "$t: SQL COUNT(*), uncached" "$(sql "SELECT COUNT(*) FROM $t WHERE random() >= 0")" "$left"
    expect "$t: SQL MIN(_offset)" "$(sql "SELECT MIN(_offset) FROM $t")" "$start_at"
  done
}
check "after the log start moved"
for _ in $(seq 30); do
  below=$( { archives rb; merged_parquet rb; } | awk -F- -v s=$rb_start '$1 < s' | wc -l)
  [ "$below" = 0 ] && break; sleep 2
done
expect "rb: no archive or merged Parquet file starts below the log start" \
  "$( { archives rb; merged_parquet rb; } | awk -F- -v s=$rb_start '$1 < s' | tr '\n' ' ')" ""
expect "rb: what is left of the merged files is kept" \
  "$(archives rb | head -1) $(merged_parquet rb | head -1)" "$rb_start-$((4 * PER - 1)) $rb_start-$((4 * PER - 1))"
stop; start; sleep 8
check "after a restart"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
