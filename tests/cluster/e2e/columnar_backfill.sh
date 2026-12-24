#!/bin/bash
# A column declared after its topic's Parquet files were written is filled
# into them once, not computed by every query (#259).
#
# Files written before `columnar.columns` named a column lack it, and a query
# that uses it computed it from each such file's messages, every time: about
# 50 ms per column and query over a small file, seconds over a day of data.
# The Parquet merge job now writes those files again with the column.
#
# One node, merges every few seconds, the SQL result cache off (it would hide
# the cost of a repeat). A columnar topic gets 120,000 JSON records; once they
# are in Parquet, two columns are declared over nested fields:
#   - at once, and at every moment while files are written again, a query on
#     the new columns answers exactly (count, sum, distinct values, and no
#     offset twice);
#   - files are written again (`chronik_columnar_backfilled_files_total`)
#     until every Parquet file of the topic names the columns in its footer,
#     and then queries on the new columns compute nothing from messages
#     (`chronik_sql_derived_file_rows_total` stands still) and take no longer
#     than three times a query on columns the files always had;
#   - records produced after the declaration join the same answers;
#   - after a restart the answers and the standing counter are the same.
#
# With `bucket` as third argument the Parquet files are kept in an S3 bucket
# (SeaweedFS in docker, CHRONIK_COLUMNAR_USE_OBJECT_STORE): a file's columns
# are then read from the last bytes of its object, and it is written again
# from and to the bucket.
#
# Usage: columnar_backfill.sh <binary> <label> [bucket]
# Needs: KAFKA_HOME, kcat, jq; docker for `bucket` (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}; WHERE=${3:-local}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/columnar-backfill.XXXXXX")
B=localhost:9092; T=backfill-test; V=backfill_test; P=2; WAVES=3; PER=40000; N=$((WAVES * PER)); LATE=20000
METRICS=13992
S3=http://127.0.0.1:8333; BUCKET=chronik-backfill; PREFIX="run-$LABEL-$(date +%s)"; SW=chronik-backfill-seaweedfs
STORE=()
if [ "$WHERE" = bucket ]; then
  command -v docker >/dev/null || { echo "SKIP: docker not installed"; exit 77; }
  STORE=(CHRONIK_COLUMNAR_USE_OBJECT_STORE=true OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX
    S3_REGION=us-east-1 S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true)
fi
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
cold() { sql "SELECT COUNT(*) AS c FROM ${V}_cold" | jq -r '.rows[0].c // 0' 2>/dev/null | grep -E '^[0-9]+$' || echo 0; }
# "count(x) sum(d) distinct(x) rows distinct(partition, offset)" of the new columns.
NEW="SELECT COUNT(x_col) AS c, SUM(d_col) AS s, COUNT(DISTINCT x_col) AS k, COUNT(*) AS n, COUNT(DISTINCT CAST(_partition AS BIGINT) * 1000000000 + _offset) AS d FROM ${V}_cold"
OLD="SELECT COUNT(level) AS c, SUM(n) AS s, COUNT(DISTINCT level) AS k, COUNT(*) AS n, COUNT(DISTINCT CAST(_partition AS BIGINT) * 1000000000 + _offset) AS d FROM ${V}_cold"
answer() { sql "$1" | jq -r 'if .rows then "\(.rows[0].c) \(.rows[0].s) \(.rows[0].k) \(.rows[0].n) \(.rows[0].d)" else "error: \(.error // "none")" end'; }
# What NEW answers over records 0..n-1: every record has both fields.
expected() { awk -v n="$1" 'BEGIN { s = 0; for (o = 0; o < n; o++) s += o % 1000; printf "%d %d 50 %d %d\n", n, s, n, n }'; }
metric() { curl -s -m 5 localhost:$METRICS/metrics | awk -v m="$1" '$1 == m {print $2; f = 1} END {if (!f) print "none"}' | head -1; }
# Fastest of five runs, in milliseconds.
fastest() {
  local best=999999 t
  for _ in 1 2 3 4 5; do
    t=$(curl -s -m 60 -o /dev/null -w '%{time_total}' -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q}')")
    t=$(awk -v t="$t" 'BEGIN { printf "%d", t * 1000 }'); [ "$t" -lt "$best" ] && best=$t
  done
  echo $best
}
# The topic's Parquet files (bucket: its objects), and how many of them lack
# the columns: a Parquet footer names its columns in plain text.
parquet_files() {
  if [ "$WHERE" = bucket ]; then
    curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/" | grep -o '<Key>[^<]*</Key>' | sed 's/<[^>]*>//g' | grep "/$T/.*\.parquet$"
  else
    find "$SCRATCH/data/columnar/$T" -name '*.parquet'
  fi
}
lacking() {
  local n=0 f
  while read -r f; do
    [ -n "$f" ] || continue
    if [ "$WHERE" = bucket ]; then curl -s "$S3/$BUCKET/$f" | grep -qa x_col || n=$((n + 1))
    else grep -qa x_col "$f" || n=$((n + 1)); fi
  done < <(parquet_files)
  echo $n
}
PID=
start() {
  env CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS \
  CHRONIK_COLUMNAR_MERGE_DELAY_SECS=3 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=3 CHRONIK_COLUMNAR_MERGE_GRACE_SECS=3 \
  CHRONIK_SQL_RESULT_CACHE_BYTES=0 RUST_LOG=${RUST_LOG:-info} "${STORE[@]}" "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=; }
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; [ -n "${KEEP_LOG:-}" ] && cp "$SCRATCH/server.log" "$KEEP_LOG"; rm -rf "$SCRATCH"; [ "$WHERE" = bucket ] && docker rm -f $SW >/dev/null 2>&1' EXIT
wave() { # from n
  awk -v from="$1" -v n="$2" 'BEGIN { split("info warn error debug", lv, " "); for (o = from; o < from + n; o++)
    printf "k%d\t{\"n\":%d,\"level\":\"%s\",\"attributes\":{\"x\":\"v%d\",\"d\":%d}}\n", o, o, lv[o % 4 + 1], o % 50, o % 1000 }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
}

echo "=== $LABEL ($BIN), Parquet files: $WHERE"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$REPO"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
# Files of two hours are never merged together, and the hour being written
# merges by other rules: keep the whole run inside one hour.
left=$((3600 - $(date +%s) % 3600)); [ $left -lt 420 ] && { echo "  ..   waiting $left s for the next hour"; sleep $((left + 2)); }
if [ "$WHERE" = bucket ]; then
  docker rm -f $SW >/dev/null 2>&1
  docker run -d --rm --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null || { echo "FAIL: could not start SeaweedFS"; exit 1; }
  for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
  curl -s -X PUT "$S3/$BUCKET" >/dev/null
fi
start || { bad "server did not start"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions $P >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true,columnar.partitioning=hourly >/dev/null 2>&1
sleep 3

for w in $(seq 0 $((WAVES - 1))); do
  wave $((w * PER)) $PER
  for _ in $(seq 120); do [ "$(cold)" -ge $(((w + 1) * PER)) ] && break; sleep 1; done
done
[ "$(cold)" -eq $N ] && ok "all $N records in Parquet" || bad "Parquet holds $(cold) of $N"
sleep 8 # merges of what the load wrote
before=$(metric chronik_columnar_backfilled_files_total)

$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config 'columnar.columns=x_col:string:/attributes/x;d_col:int64:/attributes/d' 2>&1 | grep -q "Completed" \
  && ok "two columns declared over nested fields" || bad "declaring the columns failed"
want=$(expected $N)
# The table takes the new columns within its refresh; from then on every
# answer is exact, whether a file holds the columns or its messages give them.
for _ in $(seq 30); do got=$(answer "$NEW"); [ "$got" = "$want" ] && break; sleep 0.5; done
[ "$got" = "$want" ] && ok "the new columns answer over the old files: $got" || bad "new columns: got '$got', want '$want'"
( while [ ! -f "$SCRATCH/stop-probe" ]; do echo "$(answer "$NEW")" >> "$SCRATCH/probe.txt"; sleep 0.2; done ) &
PROBE=$!

# Files are written again until none lacks the columns: the counter moves,
# then stands still.
prev=-1
for _ in $(seq 40); do b=$(metric chronik_columnar_backfilled_files_total); [ "$b" = "$prev" ] && [ "$b" != "$before" ] && break; prev=$b; sleep 4; done
after=$(metric chronik_columnar_backfilled_files_total)
if [ "$after" = none ]; then bad "no chronik_columnar_backfilled_files_total metric: nothing fills the old files"
elif [ "$after" -gt "${before/none/0}" ]; then ok "$((after - ${before/none/0})) file(s) written again with the columns"
else bad "no file was written again (chronik_columnar_backfilled_files_total $after)"; fi
sleep 5 # the sources' grace
touch "$SCRATCH/stop-probe"; wait $PROBE 2>/dev/null
all=$(parquet_files | grep -c .); without=$(lacking)
[ "$without" -eq 0 ] && [ "$all" -gt 0 ] && ok "each of the $all Parquet files holds the columns" || bad "$without of $all Parquet files lack the columns"
total=$(grep -c . "$SCRATCH/probe.txt"); wrong=$(grep -vcxF "$want" "$SCRATCH/probe.txt")
[ "$wrong" -eq 0 ] && [ "$total" -ge 10 ] && ok "$total queries while files were written again, all exact" \
  || bad "$wrong of $total queries during the rewrite were not '$want': $(grep -vxF "$want" "$SCRATCH/probe.txt" | sort | uniq -c | head -3 | tr '\n' ';')"

d0=$(metric chronik_sql_derived_file_rows_total)
for _ in 1 2 3; do got=$(answer "$NEW"); done
d1=$(metric chronik_sql_derived_file_rows_total)
[ "$got" = "$want" ] && ok "after the rewrite: $got" || bad "after the rewrite: got '$got', want '$want'"
if [ "$d1" = none ]; then bad "no chronik_sql_derived_file_rows_total metric"
elif [ "$d1" = "$d0" ]; then ok "queries on the new columns compute nothing from messages (counter stays $d1)"
else bad "queries still computed the columns for $((d1 - d0)) rows"; fi
new_ms=$(fastest "$NEW"); old_ms=$(fastest "$OLD")
[ "$new_ms" -le $((old_ms * 3 + 20)) ] && ok "a query on the new columns takes $new_ms ms, on columns the files always had $old_ms ms" \
  || bad "a query on the new columns takes $new_ms ms, on columns the files always had $old_ms ms"

# Records produced after the declaration are written with the columns.
wave $N $LATE
for _ in $(seq 120); do [ "$(cold)" -ge $((N + LATE)) ] && break; sleep 1; done
want=$(expected $((N + LATE)))
got=$(answer "$NEW"); [ "$got" = "$want" ] && ok "with records produced since: $got" || bad "with later records: got '$got', want '$want'"
groups=$(sql "SELECT x_col, COUNT(*) AS c FROM ${V}_cold GROUP BY x_col" | jq -c '[.rows[] | select(.c == '$(((N + LATE) / 50))')] | length')
[ "$groups" = 50 ] && ok "each of the 50 values of x_col has its $(((N + LATE) / 50)) records" || bad "$groups of 50 values of x_col have the right count"

stop; start || bad "server did not restart"
for _ in $(seq 30); do [ "$(cold)" -ge $((N + LATE)) ] && break; sleep 1; done
got=$(answer "$NEW"); [ "$got" = "$want" ] && ok "after a restart: $got" || bad "after a restart: got '$got', want '$want'"
d2=$(metric chronik_sql_derived_file_rows_total)
[ "$d2" = 0 ] && ok "and still nothing computed from messages" || bad "after a restart $d2 rows had the columns computed"
[ "$(grep -c panicked "$SCRATCH/server.log")" = 0 ] && ok "no panics" || bad "panics in the server log"
[ $fail -eq 0 ] || { grep -E "parquet (merge|backfill) failed" "$SCRATCH/server.log" | tail -5 | cut -c1-300; }

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
