#!/bin/bash
# /_sql reports `truncated: true` when its 100,000-row cap cut the answer (#225).
#
# Up to v2.23.6 the query engine stopped at exactly 100,000 rows, so the
# handler never saw a row past the cap and answered `truncated: false` on a
# cut result: a client reading rows and aggregating them itself computed wrong
# numbers with no sign of it. On a single node, a columnar topic gets 150,000
# records. Checks: the count is 150,000; a query whose LIMIT (or request
# `limit`) asks for more than the cap gets 100,000 rows and `truncated: true`;
# a query whose own LIMIT is the cap or less gets what it asked for and
# `truncated: false`.
#
# Usage: sql_row_cap_truncated.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/sql-row-cap.XXXXXX")
B=localhost:9092; T=cap-test; V=cap_test; N=150000
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
sql() { # query [request limit]
  local body
  if [ -n "${2:-}" ]; then body=$(jq -cn --arg q "$1" --argjson l "$2" '{query:$q, limit:$l}')
  else body=$(jq -cn --arg q "$1" '{query:$q}'); fi
  curl -s -m 120 -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "$body"
}
shape() { jq -r '"\(.row_count // ("error: " + (.error // "none"))) truncated=\(.truncated)"'; }
PID=
trap '[ -n "$PID" ] && kill $PID 2>/dev/null; wait 2>/dev/null; rm -rf "$SCRATCH"' EXIT

echo "=== $LABEL ($BIN)"
. "$(dirname "$0")/../ports_free.sh" # exits when the ports are taken
CHRONIK_DATA_DIR=$SCRATCH/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13992 \
  RUST_LOG=info "$BIN" start > "$SCRATCH/server.log" 2>&1 &
PID=$!
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true >/dev/null 2>&1
sleep 3
awk -v n=$N 'BEGIN { for (o = 0; o < n; o++) printf "{\"n\":%d}\n", o }' | kcat -P -b $B -t $T -X acks=1 2>/dev/null
got=
for _ in $(seq 120); do
  got=$(sql "SELECT COUNT(*) AS c FROM $V WHERE random() >= 0" | jq -r '.rows[0].c // 0')
  [ "$got" = "$N" ] && break; sleep 2
done
expect "records queryable" "$got" "$N"

expect "LIMIT past the cap" "$(sql "SELECT _offset FROM $V LIMIT 500001" | shape)" "100000 truncated=true"
expect "request limit past the cap" "$(sql "SELECT _offset FROM $V" 500000 | shape)" "100000 truncated=true"
expect "LIMIT at the cap" "$(sql "SELECT _offset FROM $V LIMIT 100000" | shape)" "100000 truncated=false"
expect "LIMIT under the cap" "$(sql "SELECT _offset FROM $V LIMIT 5" | shape)" "5 truncated=false"
expect "no LIMIT: the default 1,000" "$(sql "SELECT _offset FROM $V" | shape)" "1000 truncated=true"
expect "everything fits" "$(sql "SELECT _offset FROM $V WHERE _offset < 10" 100000 | shape)" "10 truncated=false"

[ $fail = 0 ] && echo "PASS: sql_row_cap_truncated ($LABEL)" || echo "FAIL: sql_row_cap_truncated ($LABEL)"
exit $fail
