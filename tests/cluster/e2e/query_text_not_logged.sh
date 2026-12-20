#!/bin/bash
# Query text stays out of INFO and WARN logs (#194).
#
# On the 3-node local cluster (default RUST_LOG=info), a columnar, searchable
# topic gets a few records, then every Unified API query endpoint is asked a
# query holding a word that appears nowhere else: /_sql (fanned out to the
# peers), /_sql/explain, /{topic}/_search, /_search, /_vector/{topic}/search
# and /_vector/{topic}/hybrid. No node's log may contain that word: a node
# whose logs are collected into a searchable topic would otherwise find each
# search's words in the line the search itself wrote. INFO must still say a
# query ran, by fingerprint (`query_fp`).
#
# Usage: query_text_not_logged.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
B=localhost:9092; T=logtext-test; V=logtext_test
LOGS=tests/cluster/logs
WORD="zqxcanary$$x"
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
post() { curl -s -m 60 -o /dev/null -w '%{http_code}' -X POST "localhost:6092$1" -H 'Content-Type: application/json' -d "$2"; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1' EXIT
sleep 5
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 --replication-factor 3 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T \
  --add-config columnar.enabled=true,searchable=true,vector.enabled=true >/dev/null 2>&1
sleep 3
for i in $(seq 100); do printf 'k%d\t{"msg":"ordinary record %d"}\n' $i $i; done \
  | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null
sleep 5

q="SELECT COUNT(*) AS c FROM $V WHERE CAST(_value AS VARCHAR) LIKE '%$WORD%'"
c=$(post /_sql "$(jq -cn --arg q "$q" '{query:$q}')")
[ "$c" = 200 ] && ok "/_sql answered" || bad "/_sql answered (HTTP $c)"
post /_sql/explain "$(jq -cn --arg q "$q" '{query:$q}')" >/dev/null
post "/$T/_search" "$(jq -cn --arg w "$WORD" '{query:{match:{msg:$w}}}')" >/dev/null
post /_search "$(jq -cn --arg w "$WORD" '{query:{match:{msg:$w}}}')" >/dev/null
post "/_vector/$T/search" "$(jq -cn --arg w "$WORD" '{query:$w, k:5}')" >/dev/null
post "/_vector/$T/hybrid" "$(jq -cn --arg w "$WORD" '{query:$w, k:5}')" >/dev/null
sleep 2

n=$(cat $LOGS/node1.log $LOGS/node2.log $LOGS/node3.log | grep -c "$WORD")
if [ "$n" -eq 0 ]; then ok "query text in no node's log"
else
  bad "query text in no node's log ($n lines carry it)"
  grep -h "$WORD" $LOGS/node*.log | cut -c1-220 | head -5 | sed 's/^/       /'
fi
sed 's/\x1b\[[0-9;]*m//g' $LOGS/node1.log | grep -q 'SQL query.*query_fp=' && ok "INFO names the SQL query by fingerprint" \
  || bad "INFO names the SQL query by fingerprint"

[ $fail -eq 0 ] && echo "PASS" || echo "FAIL"
exit $fail
