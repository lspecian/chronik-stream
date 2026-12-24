#!/bin/bash
# A topic's Parquet files are written with its `columnar.*` settings (#271).
#
# The indexer read only the codec, the row group size and the partitioning:
# `columnar.compression.level`, `.page_size`, `.dictionary`, `.statistics` and
# the bloom filter settings were checked, stored, listed by DescribeConfigs,
# and changed nothing. `columnar.format=arrow` was accepted and written as
# Parquet.
#
# One node, five one-partition topics that get the same 60,000 JSON records
# (a random hex id, a text, a few fields) and differ in one thing each:
#   plain    columnar.enabled=true
#   level    + columnar.compression.level=19
#   none     + columnar.compression=none
#   bloom    + columnar.bloom_filter.columns=trace_id;span_id
#   tuned    + row_group_size=5000, page_size=8192, dictionary=false, statistics=none
# Once all are in Parquet:
#   - every topic answers the same count, sum, groups and point lookup;
#   - level 19 is at least 5% smaller than level 3, uncompressed is larger;
#   - the bloom filters are in the files (about 1 byte a row and column);
#   - the tuned topic's files differ from the plain one's;
#   - a value a setting cannot take is refused by IncrementalAlterConfigs,
#     AlterConfigs and CreateTopics, and is not listed: a level of 99,
#     `columnar.format=arrow`, a page of 10 bytes, statistics `all`.
#
# Usage: columnar_settings.sh <binary> <label>
# Needs: KAFKA_HOME, a JDK (java runs the single-file ConfigTool), kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
for tool in jq kcat java; do command -v $tool >/dev/null || { echo "SKIP: $tool not installed"; exit 77; }; done
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/columnar-settings.XXXXXX")
B=localhost:9092; N=60000
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
expect() { [ "$2" = "$3" ] && ok "$1: $2" || bad "$1: got '$2', want '$3'"; }
sql() { curl -s -m 60 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$(jq -cn --arg q "$1" '{query:$q, limit:10000}')"; }
view() { echo "settings_${1}"; }
cold() { sql "SELECT COUNT(*) AS c FROM $(view $1)_cold" | jq -r '.rows[0].c // 0' 2>/dev/null | grep -E '^[0-9]+$' || echo 0; }
bytes() { find "$SCRATCH/data/columnar/settings-$1" -name '*.parquet' -printf '%s\n' 2>/dev/null | awk '{s += $1} END {print s + 0}'; }
# One line that depends on every row: count, sum, distinct ids, the groups, and one id's row.
answer() {
  local v; v=$(view $1)_cold
  echo "$(sql "SELECT COUNT(*) AS c, SUM(n) AS s, COUNT(DISTINCT trace_id) AS k FROM $v" | jq -r '.rows[0] | "\(.c) \(.s) \(.k)"') \
$(sql "SELECT level, COUNT(*) AS c FROM $v GROUP BY level ORDER BY level" | jq -c '[.rows[] | [.level, .c]]') \
$(sql "SELECT n FROM $v WHERE trace_id = '$ID'" | jq -c '[.rows[].n]')"
}
add() { # topic configs: "accepted", "refused" or what else kafka-configs.sh said
  local out; out=$($K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name "$1" --add-config "$2" 2>&1)
  if grep -q "Completed updating config" <<< "$out"; then echo accepted
  elif grep -qi "InvalidConfig\|Invalid config\|Invalid value" <<< "$out"; then echo refused
  else echo "other: $(head -c 200 <<< "$out")"; fi
}
listed() {
  $K/kafka-configs.sh --bootstrap-server $B --describe --entity-type topics --entity-name "$1" 2>/dev/null \
    | grep -oE '^ +[a-z0-9._]+=[^ ]*' | tr -d ' ' | sort | tr '\n' ' ' | sed 's/ $//'
}
tool() { java -cp "$KAFKA_HOME/libs/*" "$REPO/tests/cluster/e2e/ConfigTool.java" "$@" 2>/dev/null; }
val() { printf '%s\n' "$2" | grep "^$1=" | tail -1 | cut -d= -f2-; }
PID=
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; rm -rf "$SCRATCH"' EXIT

echo "=== $LABEL ($BIN)"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$REPO"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
env CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13993 \
  CHRONIK_COLUMNAR_MERGE=false CHRONIK_SQL_RESULT_CACHE_BYTES=0 RUST_LOG=info "$BIN" start >> "$SCRATCH/server.log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { bad "server did not start"; exit 1; }

# The same records for every topic: a seeded random id, so nothing but the
# settings differs between the topics' files (and the records' timestamps).
awk -v n=$N 'BEGIN { srand(7); split("info warn error debug", lv, " "); hex = "0123456789abcdef"
  for (o = 0; o < n; o++) {
    t = ""; for (i = 0; i < 32; i++) t = t substr(hex, int(rand() * 16) + 1, 1)
    s = ""; for (i = 0; i < 16; i++) s = s substr(hex, int(rand() * 16) + 1, 1)
    printf "{\"n\":%d,\"level\":\"%s\",\"trace_id\":\"%s\",\"span_id\":\"%s\",\"service\":\"svc-%d\",\"body\":\"POST /api/item/%d answered %d in %d ms for user-%d\"}\n",
      o, lv[o % 4 + 1], t, s, o % 7, int(rand() * 5000), 200 + (o % 9 == 0) * 300, int(rand() * 900), int(rand() * 400)
  } }' > "$SCRATCH/records.jsonl"
ID=$(sed -n 30000p "$SCRATCH/records.jsonl" | jq -r .trace_id)

declare -A SET=(
  [plain]="columnar.enabled=true"
  [level]="columnar.enabled=true,columnar.compression.level=19"
  [none]="columnar.enabled=true,columnar.compression=none"
  [bloom]="columnar.enabled=true,columnar.bloom_filter.columns=trace_id;span_id"
  [tuned]="columnar.enabled=true,columnar.row_group_size=5000,columnar.page_size=8192,columnar.dictionary=false,columnar.statistics=none"
)
ORDER="plain level none bloom tuned"
for t in $ORDER; do
  $K/kafka-topics.sh --bootstrap-server $B --create --topic settings-$t --partitions 1 >/dev/null 2>&1
  expect "settings of '$t'" "$(add settings-$t "${SET[$t]}")" "accepted"
done
sleep 2
for t in $ORDER; do kcat -P -b $B -t settings-$t -X acks=all < "$SCRATCH/records.jsonl" 2>/dev/null; done
for t in $ORDER; do
  for _ in $(seq 180); do [ "$(cold $t)" -ge $N ] && break; sleep 1; done
  [ "$(cold $t)" -eq $N ] && ok "'$t': all $N records in Parquet ($(bytes $t) bytes)" || bad "'$t': Parquet holds $(cold $t) of $N"
done

echo "-- the same answers whatever the settings"
want=$(answer plain)
grep -q "^$N [0-9]* $N .*\[29999\]$" <<< "$want" && ok "plain: $want" || bad "plain answers '$want'"
for t in level none bloom tuned; do expect "'$t' answers as 'plain'" "$(answer $t)" "$want"; done

echo "-- the files follow the settings"
plain=$(bytes plain); level=$(bytes level); none=$(bytes none); bloom=$(bytes bloom); tuned=$(bytes tuned)
[ "$plain" -gt 0 ] && [ $((level * 100)) -lt $((plain * 95)) ] \
  && ok "level 19 is $(( (plain - level) * 100 / plain ))% smaller than level 3 ($level against $plain bytes)" \
  || bad "level 19 wrote $level bytes, level 3 $plain: the level is not used"
[ "$none" -gt $((plain * 12 / 10)) ] && ok "uncompressed is larger ($none bytes)" || bad "uncompressed wrote $none bytes, zstd $plain"
[ $((bloom - plain)) -gt $N ] && [ $((bloom - plain)) -lt $((N * 8)) ] \
  && ok "bloom filters for two columns add $((bloom - plain)) bytes" \
  || bad "the bloom topic wrote $bloom bytes, plain $plain: no bloom filter for the listed columns"
d=$((tuned - plain)); [ ${d#-} -gt $((plain / 50)) ] && ok "the tuned topic's files differ ($tuned bytes)" \
  || bad "the tuned topic wrote $tuned bytes, plain $plain: its settings are not used"

echo "-- a value a setting cannot take is refused"
for bad_value in columnar.compression.level=99 columnar.compression.level=0 columnar.format=arrow \
                 columnar.page_size=10 columnar.statistics=all columnar.dictionary=maybe columnar.row_group_size=0; do
  expect "IncrementalAlterConfigs $bad_value" "$(add settings-plain $bad_value)" "refused"
done
expect "a valid setting sent with a bad one changes nothing" "$(add settings-plain columnar.page_size=65536,columnar.compression.level=99)" "refused"
expect "none of them is listed" "$(listed settings-plain | tr ' ' '\n' | grep -cE '^columnar\.(compression\.level|format|page_size|statistics|dictionary|row_group_size)=')" "0"
out=$(tool alter $B settings-level columnar.enabled=true,columnar.compression.level=40)
expect "AlterConfigs with a level of 40" "$(val error "$out")" "InvalidConfigurationException"
expect "names the config" "$(val message "$out" | grep -c 'columnar.compression.level')" "1"
expect "the topic keeps its level" "$(listed settings-level | tr ' ' '\n' | grep -c '^columnar\.compression\.level=19$')" "1"
out=$(tool create $B settings-refused columnar.enabled=true,columnar.statistics=all)
expect "CreateTopics with statistics 'all'" "$(val error "$out")" "InvalidConfigurationException"
expect "no topic was created" "$($K/kafka-topics.sh --bootstrap-server $B --list 2>/dev/null | grep -c '^settings-refused$')" "0"
out=$(tool create $B settings-created columnar.enabled=true,columnar.compression.level=9,columnar.dictionary.columns=level)
expect "CreateTopics with a level and dictionary columns" "$(val error "$out")" "NONE"

kill $PID 2>/dev/null; wait $PID 2>/dev/null; PID=
grep -c " ERROR " "$SCRATCH/server.log" | { read -r e; echo "  ..   $e ERROR lines in the server log"; }
[ $fail -eq 0 ] && echo "PASS: $LABEL" || echo "FAIL: $LABEL"
exit $fail
