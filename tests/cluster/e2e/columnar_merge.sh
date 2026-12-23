#!/bin/bash
# A partition's small Parquet files are merged (#190).
#
# Every Parquet flush wrote one file and nothing merged them, so a columnar
# topic gained ~300 files an hour and a /_sql query over days ran out of file
# descriptors. On a single node with a small WAL rotation (one file per
# 100 KB), a columnar topic gets records in waves; with merges every few
# seconds:
#   - the Parquet files on disk fall to a handful, and the merge metrics move;
#   - every query asked while merges run answers the exact count, with no
#     offset twice (COUNT(*) = distinct (partition, offset) = records);
#   - a _timestamp window still answers (merged files keep their time range);
#   - after a restart the merged files are what is registered: same answers,
#     same file count;
#   - deleting the topic removes its Parquet directory.
#
# Usage: columnar_merge.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/columnar-merge.XXXXXX")
B=localhost:9092; T=merge-test; V=merge_test; P=4; WAVES=6; PER=8000; N=$((WAVES * PER))
METRICS=13992
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
# `random() >= 0` keeps the SQL result cache out of it.
counts() { sql "SELECT COUNT(*) AS c, COUNT(DISTINCT CAST(_partition AS BIGINT) * 1000000000 + _offset) AS d FROM ${V}_cold WHERE random() >= 0" \
  | jq -r 'if .rows then "\(.rows[0].c) \(.rows[0].d)" else "error: \(.error // "none")" end'; }
cold() { counts | awk '{print ($1 ~ /^[0-9]+$/) ? $1 : 0}'; }
files() { find "$SCRATCH/data/columnar/$T" -name '*.parquet' 2>/dev/null | grep -c .; }
metric() { curl -s -m 5 localhost:$METRICS/metrics | awk -v m="$1" '$1 == m {print $2}' | head -1; }
PID=
start() {
  CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS \
  CHRONIK_WAL_ROTATION_SIZE=100KB CHRONIK_COLUMNAR_MERGE_DELAY_SECS=3 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=3 \
  CHRONIK_COLUMNAR_MERGE_GRACE_SECS=3 CHRONIK_RETENTION_DELAY_SECS=3 CHRONIK_RETENTION_CHECK_INTERVAL_SECS=3 RUST_LOG=info "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=; }
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; rm -rf "$SCRATCH"' EXIT
wave() { # from n
  awk -v from="$1" -v n="$2" 'BEGIN { for (o = from; o < from + n; o++)
    printf "k%d\t{\"n\":%d,\"pad\":\"%s\"}\n", o, o, "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all -X partitioner=murmur2_random 2>/dev/null
}

echo "=== $LABEL ($BIN)"
# Files of two hours are never merged together: a load across the hour leaves
# more of them than the check allows.
left=$((3600 - $(date +%s) % 3600)); [ $left -lt 240 ] && { echo "  ..   waiting $left s for the next hour"; sleep $((left + 2)); }
start || { bad "server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions $P >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true,columnar.partitioning=hourly >/dev/null 2>&1
sleep 3

# Queries every 200 ms from the first wave to the end of the merges (answers
# before the topic's first Parquet file, "table not found", are not counted).
( while [ ! -f "$SCRATCH/stop-probe" ]; do echo "$(date +%s.%N) $(counts)" >> "$SCRATCH/probe.txt"; sleep 0.2; done ) &
PROBE=$!
for w in $(seq 0 $((WAVES - 1))); do
  wave $((w * PER)) $PER
  for _ in $(seq 120); do [ "$(cold)" -ge $(((w + 1) * PER)) ] && break; sleep 1; done
done
[ "$(cold)" -eq $N ] && ok "all $N records in Parquet" || bad "Parquet holds $(cold) of $N"
# Let merges settle: the file count stops falling and the sources' grace passes.
prev=-1
for _ in $(seq 60); do f=$(files); [ "$f" = "$prev" ] && break; prev=$f; sleep 4; done
touch "$SCRATCH/stop-probe"; wait $PROBE 2>/dev/null
after=$(files)
merges=$(metric chronik_columnar_merges_total); merged=$(metric chronik_columnar_merge_files_total)
written=$((after + ${merged:-0} - ${merges:-0}))
echo "  ..   files: $written written by the indexer, $after on disk after merges"
[ "$written" -ge 20 ] && ok "the load wrote $written files" || bad "the load wrote only $written files: the check proves nothing"
[ "$after" -le $((3 * P)) ] && [ $((after * 2)) -le "$written" ] && ok "merged down to $after file(s)" || bad "$after files after merges ($written written)"
[ "${merges:-0}" -gt 0 ] && [ "${merged:-0}" -gt "${merges:-0}" ] && ok "metrics: $merges merges, $merged files merged away" \
  || bad "metrics: merges=${merges:-none} files=${merged:-none}"

# During the load an answer may trail the producer, never exceed it or
# count an offset twice, and never fail.
sed -i "1,$(grep -n -m1 ' [0-9]' "$SCRATCH/probe.txt" | cut -d: -f1)d" "$SCRATCH/probe.txt" 2>/dev/null
errors=$(grep -c 'error' "$SCRATCH/probe.txt"); total=$(grep -c . "$SCRATCH/probe.txt")
dups=$(awk '$2 ~ /^[0-9]+$/ && $2 != $3 {n++} END {print n+0}' "$SCRATCH/probe.txt")
over=$(awk -v n=$N '$2 ~ /^[0-9]+$/ && $2 > n {k++} END {print k+0}' "$SCRATCH/probe.txt")
[ "$errors" -eq 0 ] && ok "$total queries during load and merges, none failed" || bad "$errors of $total queries failed: $(grep -m1 error "$SCRATCH/probe.txt")"
[ "$dups" -eq 0 ] && [ "$over" -eq 0 ] && ok "no answer counted an offset twice or exceeded $N" \
  || bad "$dups answers with duplicate offsets, $over above $N"
final=$(counts); [ "$final" = "$N $N" ] && ok "count and distinct (partition, offset): $final" || bad "after merges: $final"
H=$(date -u -d '-1 hour' +%Y-%m-%dT%H:%M:%SZ)
got=$(sql "SELECT COUNT(*) AS c FROM ${V}_cold WHERE _timestamp >= TIMESTAMP '$H' AND random() >= 0" | jq -r '.rows[0].c // "error"')
[ "$got" = $N ] && ok "a _timestamp window answers $N" || bad "a _timestamp window answered $got"

stop; start || bad "server did not restart"
for _ in $(seq 30); do [ "$(cold)" -ge $N ] && break; sleep 1; done
again=$(counts); [ "$again" = "$N $N" ] && ok "after a restart: $again" || bad "after a restart: $again"
[ "$(files)" -eq "$after" ] && ok "after a restart: still $after file(s)" || bad "after a restart: $(files) files (was $after)"

# Records deleted below a partition's end leave /_sql with their Parquet files,
# also files written before the restart (up to v2.23.4 retention saw only
# Parquet written since boot, and its removals never reached /_sql).
p0=$(sql "SELECT COUNT(*) AS c FROM ${V}_cold WHERE _partition = 0 AND random() >= 0" | jq -r '.rows[0].c // 0')
end0=$(sql "SELECT MAX(_offset) AS m FROM ${V}_cold WHERE _partition = 0 AND random() >= 0" | jq -r '.rows[0].m // -1')
echo "{\"partitions\":[{\"topic\":\"$T\",\"partition\":0,\"offset\":$((end0 + 1))}],\"version\":1}" > "$SCRATCH/del.json"
$K/kafka-delete-records.sh --bootstrap-server $B --offset-json-file "$SCRATCH/del.json" >/dev/null 2>&1
for _ in $(seq 30); do [ "$(cold)" -eq $((N - p0)) ] && break; sleep 1; done
[ "$(cold)" -eq $((N - p0)) ] && [ "$p0" -gt 0 ] && ok "records deleted from partition 0 ($p0) left /_sql" \
  || bad "after deleting partition 0's $p0 records /_sql counts $(cold) (want $((N - p0)))"
p0files=$(find "$SCRATCH/data/columnar/$T/partition=0" -name '*.parquet' 2>/dev/null | grep -c .)
[ "$p0files" -eq 0 ] && ok "and their Parquet files went" || bad "partition 0 still has $p0files Parquet file(s)"

$K/kafka-topics.sh --bootstrap-server $B --delete --topic $T >/dev/null 2>&1
for _ in $(seq 30); do [ -d "$SCRATCH/data/columnar/$T" ] || break; sleep 1; done
[ -d "$SCRATCH/data/columnar/$T" ] && bad "the deleted topic's Parquet directory is still there ($(files) files)" \
  || ok "deleting the topic removed its Parquet files"

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
