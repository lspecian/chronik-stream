#!/bin/bash
# Files of the archive that are empty, as a power cut left them up to v2.23.9
# (power_loss.sh has the cut itself), are found and not passed over.
#
# Single node, a columnar topic archived in several segments. With the broker
# stopped, one Parquet file is emptied, and both the raw segment and the
# Parquet file of another range. After a restart:
#   - the first range is written to Parquet again: /_sql counts it;
#   - the broker says which records it lost, and counts the file in
#     chronik_log_segments_damaged;
#   - a consumer reaching them gets an error, not the records after them (up
#     to v2.23.9 it was given those, with no sign that any were missing).
#
# Usage: damaged_files.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d "${TMPDIR:-/tmp}/damaged.XXXXXX"); B=localhost:9092; T=dmg; fail=0; PID=
trap '[ -n "$PID" ] && kill "$PID" 2>/dev/null; wait 2>/dev/null; rm -rf "$D"' EXIT
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
start() {
  CHRONIK_DATA_DIR=$D/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 CHRONIK_COLUMNAR_CATCHUP_DELAY_SECS=5 \
  CHRONIK_COLUMNAR_CATCHUP_INTERVAL_SECS=5 CHRONIK_FILE_CHECK_DELAY_SECS=2 CHRONIK_COLUMNAR_MERGE=false CHRONIK_SEARCH_COVERAGE_INTERVAL_SECS=3 RUST_LOG=info \
    "$BIN" start >> "$D/log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  echo "FAIL: server did not start"; exit 1
}
cold() { curl -s -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) AS c FROM ${T}_cold WHERE random() < 2${1:-}\"}" | jq -r '.rows[0].c // 0'; }
echo "=== $LABEL ($BIN)"
start
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true >/dev/null 2>&1
sleep 2
for w in 1 2 3 4; do
  seq 1000 | awk -v w=$w '{printf "{\"w\":%d,\"n\":%d}\n", w, $1}' | kcat -P -b $B -t $T -p 0 -X acks=all 2>/dev/null
  for _ in $(seq 60); do [ "$(cold)" = $((w * 1000)) ] && break; sleep 2; done
done
[ "$(cold)" = 4000 ] || bad "only $(cold) of 4000 records archived"
sleep 3; kill $PID; wait $PID 2>/dev/null; PID=
mapfile -t raw < <(find "$D/data" -path "*/$T/0/*.segment" | sort -t/ -k99 -V)
[ "${#raw[@]}" -ge 4 ] || bad "only ${#raw[@]} raw segments: the check proves nothing"
range() { basename "$1" .segment; }
lost=$(range "${raw[2]}"); lo=${lost%-*}; hi=${lost#*-}
pq() { find "$D/data/columnar/$T" -name "$(printf '%020d-%020d' "${1%-*}" "${1#*-}")*.parquet"; }
: > "$(pq "$(range "${raw[1]}")")"
: > "$(pq "$lost")"; : > "${raw[2]}"
echo "  ..   emptied: Parquet of $(range "${raw[1]}"), Parquet and raw segment of $lost"
start
want=$((4000 - (hi - lo + 1)))
for _ in $(seq 30); do [ "$(cold)" = $want ] && break; sleep 1; done
[ "$(cold)" = $want ] && ok "Parquet written again: $want records" || bad "/_sql counts $(cold), want $want"
sed 's/\x1b\[[0-9;]*m//g' "$D/log" | grep -q "ERROR.*file of the log is damaged.*from=$lo to=$hi\|ERROR.*from=$lo to=$hi.*damaged" && ok "the broker names the lost records" || bad "the broker does not name the lost records"
for _ in $(seq 10); do m=$(curl -s localhost:13991/metrics | awk '/^chronik_log_segments_damaged /{print $2}'); [ "$m" = 1 ] && break; sleep 1; done
[ "${m:-none}" = 1 ] && ok "chronik_log_segments_damaged 1" || bad "chronik_log_segments_damaged ${m:-absent}"
timeout 20 kcat -C -b $B -t $T -p 0 -o beginning -c 4000 -f '%o\n' -X fetch.wait.max.ms=100 > "$D/read" 2> "$D/err"
last=$(tail -1 "$D/read"); n=$(wc -l < "$D/read")
[ "$last" = $((lo - 1)) ] && [ "$n" = $lo ] && ok "a consumer reads up to them ($n records) and stops" || bad "a consumer read $n records, the last $last (the lost ones start at $lo)"
n=$(timeout 20 kcat -C -b $B -t $T -p 0 -o $((hi + 1)) -c $((3999 - hi)) -f '%o\n' 2>/dev/null | wc -l)
[ "$n" = $((3999 - hi)) ] && ok "and those after them, from there" || bad "read $n of the $((3999 - hi)) records after them"
[ "$(grep -c panicked "$D/log")" = 0 ] || bad "panics"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
