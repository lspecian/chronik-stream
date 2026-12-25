#!/bin/bash
# A record without a value is NULL in /_sql; a record with an empty value is not.
#
# A Kafka record may have no value at all (a tombstone: what a compacted
# topic's delete is) or a value of zero bytes. Up to v2.23.10 /_sql read both
# as an empty value: `_value IS NULL` was false for a tombstone, and
# COUNT(_value) counted it.
#
# One node, small WAL segments, Parquet merges every few seconds. A columnar
# topic of one partition gets JSON records, a tombstone, an empty value and a
# record without a key. Asked of the topic and, once it exists, of its Parquet
# table alone:
#   - `_value IS NULL` is the tombstone, and nothing else;
#   - `_value IS NOT NULL` and COUNT(_value) are every other record;
#   - the empty value is not NULL, and zero bytes long;
#   - the column projected out of the JSON (`n`) is NULL for both;
#   - `_key IS NULL` is the record without a key;
# first while the records are only in the hot buffer, then once they are in
# Parquet and the hot buffer holds none, then after the Parquet file that
# holds them is merged with later ones, then after a restart.
#
# With OLD_BIN (a binary of v2.23.10 or earlier): a topic whose first Parquet
# file was written by it, with `_value` declared never NULL (its tombstone is
# stored as an empty value, and stays one), gets the same records from the
# binary under test on the same data directory. The new tombstone is NULL
# while hot, in Parquet beside the old file, and after both kinds of file are
# merged into one.
#
# Usage: sql_null_value.sh <binary> <label>      [OLD_BIN=<earlier binary>]
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-null-value.XXXXXX")
B=localhost:9092; METRICS=13993
PAD=$(head -c 350 /dev/zero | tr '\0' x)
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
# Column `o` of every row of an answer, joined by commas; or its error.
list() { sql "$1" | jq -r 'if .rows then ([.rows[].o | tostring] | join(",")) else "error: \(.error // "none")" end' 2>/dev/null; }
count() { list "SELECT COUNT(*) AS o FROM $1" | grep -E '^[0-9]+$' || echo 0; }
# check <what> <want> <query>
check() {
  local got=
  for _ in 1 2 3; do got=$(list "$3"); [ "$got" = "$2" ] && { ok "$1: ${got:-none}"; return; }; sleep 1; done
  bad "$1: got '${got:-none}', want '${2:-none}'"
}
metric() { curl -s -m 5 localhost:$METRICS/metrics | awk -v m="$1" '$1 == m {print $2; f = 1} END {if (!f) print 0}' | head -1; }
PID=
start() { # binary data-dir
  CHRONIK_DATA_DIR=$2 CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=$METRICS CHRONIK_WAL_ROTATION_SIZE=100KB \
  CHRONIK_COLUMNAR_MERGE_DELAY_SECS=3 CHRONIK_COLUMNAR_MERGE_INTERVAL_SECS=3 CHRONIK_COLUMNAR_MERGE_GRACE_SECS=3 \
  RUST_LOG=info "$1" start >> "$SCRATCH/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
stop() { [ -n "$PID" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null; PID=; }
trap 'stop; [ -n "${KEEP_LOG:-}" ] && cp "$SCRATCH/server.log" "$KEEP_LOG"; rm -rf "$SCRATCH"' EXIT
topic() {
  $K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
  $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
  sleep 3
}
# Files of two hours are never merged together: each part stays inside one.
within_the_hour() {
  local left=$((3600 - $(date +%s) % 3600))
  [ $left -lt "$1" ] && { echo "  ..   waiting $left s for the next hour"; sleep $((left + 2)); }
}

# What the topic holds, kept as it is produced to: the next offset, the
# offsets without a value, with an empty one, without `n`, without a key, and
# the count and sum of `n`.
reset() { OFF=0; NULLS=; EMPTIES=; NO_N=; NO_KEY=; CN=0; SN=0; }
add() { [ -n "$1" ] && echo "$1,$2" || echo "$2"; }
json() { # count: keyed records {"n": <offset>}
  awk -v from=$OFF -v n="$1" -v pad="$PAD" 'BEGIN { for (o = from; o < from + n; o++) printf "k%d\t{\"n\":%d,\"pad\":\"%s\"}\n", o, o, pad }' \
    | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
  CN=$((CN + $1)); SN=$((SN + $1 * OFF + $1 * ($1 - 1) / 2)); OFF=$((OFF + $1))
}
tombstone() { printf 'gone%d\t\n' $OFF | kcat -P -b $B -t $T -K '\t' -Z -X acks=all 2>/dev/null; NULLS=$(add "$NULLS" $OFF); NO_N=$(add "$NO_N" $OFF); OFF=$((OFF + 1)); }
empty() { printf 'empty%d\t\n' $OFF | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null; EMPTIES=$(add "$EMPTIES" $OFF); NO_N=$(add "$NO_N" $OFF); OFF=$((OFF + 1)); }
no_key() { printf '{"n":%d}\n' $OFF | kcat -P -b $B -t $T -X acks=all 2>/dev/null; NO_KEY=$(add "$NO_KEY" $OFF); CN=$((CN + 1)); SN=$((SN + OFF)); OFF=$((OFF + 1)); }
commas() { tr '\n' ',' | sed 's/,$//'; }
# The log itself, read by a consumer: lengths -1 (none) and 0 (empty).
log_holds() { # what
  local seen; seen=$(kcat -C -b $B -t $T -p 0 -o beginning -c $OFF -e -q -f '%o %K %S\n' 2>/dev/null)
  local nulls empties nokey
  nulls=$(echo "$seen" | awk '$3 == -1 {print $1}' | commas); empties=$(echo "$seen" | awk '$3 == 0 {print $1}' | commas)
  nokey=$(echo "$seen" | awk '$2 == -1 {print $1}' | commas)
  [ "$nulls" = "$1" ] && [ "$empties" = "$2" ] && [ "$nokey" = "$NO_KEY" ] \
    && ok "$3: a consumer reads no value at ${1:-none}, an empty one at ${2:-none}, no key at ${NO_KEY:-none}" \
    || bad "$3: a consumer reads no value at '$nulls' (want '$1'), an empty one at '$empties' (want '$2'), no key at '$nokey' (want '$NO_KEY')"
}
# answers <table> <when>: what /_sql says of the topic.
answers() {
  local t=$1 w=$2 valued; valued=$((OFF - $(echo "$NULLS" | awk -F, '{print NF}')))
  check "$w: _value IS NULL at" "$NULLS" "SELECT _offset AS o FROM $t WHERE _value IS NULL ORDER BY _offset"
  check "$w: _value IS NOT NULL, records" "$valued" "SELECT COUNT(*) AS o FROM $t WHERE _value IS NOT NULL"
  check "$w: COUNT(_value) of COUNT(*)" "$valued of $OFF" "SELECT CAST(COUNT(_value) AS VARCHAR) || ' of ' || CAST(COUNT(*) AS VARCHAR) AS o FROM $t"
  check "$w: an empty value, not NULL, at" "$EMPTIES" "SELECT _offset AS o FROM $t WHERE _value IS NOT NULL AND CAST(_value AS VARCHAR) = '' ORDER BY _offset"
  check "$w: the projected column n IS NULL at" "$NO_N" "SELECT _offset AS o FROM $t WHERE n IS NULL ORDER BY _offset"
  check "$w: COUNT(n), SUM(n)" "$CN, $SN" "SELECT CAST(COUNT(n) AS VARCHAR) || ', ' || CAST(SUM(n) AS VARCHAR) AS o FROM $t"
  check "$w: _key IS NULL at" "$NO_KEY" "SELECT _offset AS o FROM $t WHERE _key IS NULL ORDER BY _offset"
}
# Wait until the topic's Parquet table holds every record and its hot table none.
in_parquet() { # what
  for _ in $(seq 150); do [ "$(count ${T}_cold)" -eq $OFF ] && [ "$(count ${T}_hot)" -eq 0 ] && break; sleep 1; done
  [ "$(count ${T}_cold)" -eq $OFF ] && [ "$(count ${T}_hot)" -eq 0 ] && ok "$1: all $OFF records in Parquet, none in the hot buffer" \
    || bad "$1: Parquet holds $(count ${T}_cold) of $OFF, the hot buffer $(count ${T}_hot)"
}
# The highest offset of the merged Parquet file that starts at offset 0 (-1: none).
merged_from_start() { # data-dir
  find "$1/columnar/$T" -name '00000000000000000000-*.merged.parquet' 2>/dev/null | sed 's/.*-0*\([0-9]\)/\1/; s/\..*//' | sort -n | tail -1 | grep . || echo -1
}
# Waves of records, each a WAL segment and, at the indexer's next run, a
# Parquet file, until the file that starts at offset 0 has been merged with
# files up to offset $1 at least (the hour being written merges four files).
merge_past() { # offset data-dir what
  local before files; before=$(metric chronik_columnar_merges_total)
  for _ in 1 2 3 4 5; do
    files=$(find "$2/columnar/$T" -name '*.parquet' | wc -l)
    json 300
    for _ in $(seq 90); do
      [ "$(merged_from_start "$2")" -ge "$1" ] && break 2
      [ "$(find "$2/columnar/$T" -name '*.parquet' | wc -l)" -gt "$files" ] && break
      sleep 1
    done
  done
  for _ in $(seq 60); do [ "$(merged_from_start "$2")" -ge "$1" ] && break; sleep 1; done
  local top; top=$(merged_from_start "$2")
  [ "$top" -ge "$1" ] && ok "$3: the Parquet file from offset 0 is merged up to offset $top ($(($(metric chronik_columnar_merges_total) - before)) merges)" \
    || bad "$3: no merged Parquet file from offset 0 past offset $1 (up to $top; files: $(find "$2/columnar/$T" -name '*.parquet' | wc -l))"
}

echo "=== $LABEL ($BIN)"
within_the_hour 420
D=$SCRATCH/data; T=nullv; reset
start "$BIN" "$D" || { echo "FAIL: server did not start"; exit 1; }
topic
json 10; tombstone; empty; no_key
log_holds "$NULLS" "$EMPTIES" "produced"

# Only in the hot buffer.
for _ in $(seq 10); do [ "$(count $T)" -eq $OFF ] && break; sleep 1; done
[ "$(count ${T}_cold)" -eq 0 ] && ok "hot: no Parquet file yet" || bad "hot: Parquet already holds $(count ${T}_cold) records, the hot buffer is not what answers"
answers $T "hot"

# In Parquet, the WAL segment reclaimed.
in_parquet "parquet"
answers $T "parquet"
answers ${T}_cold "parquet, the cold table"
log_holds "$NULLS" "$EMPTIES" "archived"

# Merged with later files.
last=$((OFF - 1))
merge_past $last "$D" "merged"
in_parquet "merged"
answers $T "merged"
answers ${T}_cold "merged, the cold table"

stop; start "$BIN" "$D" || bad "server did not restart"
for _ in $(seq 60); do [ "$(count ${T}_cold)" -eq $OFF ] && break; sleep 1; done
answers $T "restarted"
answers ${T}_cold "restarted, the cold table"
stop

# A topic with Parquet from before a record without a value was NULL.
if [ -z "${OLD_BIN:-}" ]; then
  echo "SKIP: OLD_BIN not set: Parquet files written by an earlier binary were not read"
  [ $fail -eq 0 ] && { echo "RESULT $LABEL: PASS but for the skipped part"; exit 77; }
  echo "RESULT $LABEL: FAIL"; exit 1
fi
echo "  ..   Parquet written by $OLD_BIN, then records from $BIN"
within_the_hour 420
D=$SCRATCH/upgraded; T=nullold; reset
start "$OLD_BIN" "$D" || { echo "FAIL: the earlier binary did not start"; exit 1; }
topic
json 10; tombstone; empty; no_key
in_parquet "earlier binary"
old_files=$(find "$D/columnar/$T" -name '*.parquet' | wc -l)
[ "$old_files" -ge 1 ] && ok "earlier binary: wrote $old_files Parquet file(s)" || bad "earlier binary: wrote no Parquet file"
stop
# Its tombstone is in Parquet as an empty value, and stays one.
EMPTIES="$NULLS,$EMPTIES"; NULLS=
start "$BIN" "$D" || { echo "FAIL: server did not start on the earlier binary's data"; exit 1; }
for _ in $(seq 60); do [ "$(count ${T}_cold)" -eq $OFF ] && break; sleep 1; done
answers $T "upgraded, before new records"
json 3; tombstone; empty; no_key
for _ in $(seq 10); do [ "$(count $T)" -eq $OFF ] && break; sleep 1; done
answers $T "upgraded, new records hot"
in_parquet "upgraded"
answers $T "upgraded, parquet"
answers ${T}_cold "upgraded, the cold table"
last=$((OFF - 1))
merge_past $last "$D" "upgraded"
in_parquet "upgraded, merged"
answers $T "upgraded, merged"
answers ${T}_cold "upgraded, merged, the cold table"
stop; start "$BIN" "$D" || bad "server did not restart"
for _ in $(seq 60); do [ "$(count ${T}_cold)" -eq $OFF ] && break; sleep 1; done
answers $T "upgraded, restarted"

[ $fail -eq 0 ] && echo "RESULT $LABEL: PASS" || echo "RESULT $LABEL: FAIL"
exit $fail
