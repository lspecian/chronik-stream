#!/bin/bash
# #230: a search range on the record timestamp is exact to the millisecond, as
# /_sql's: the same bounds give the same counts, from the hot index and from
# archives. Bounds are timestamps of the topic's own records, so they fall
# inside seconds that hold many. A sort on it orders by the millisecond too, in
# both directions, with paging (#238: by the second, so records of one second
# came back newest first whichever way they were sorted).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
D=$(mktemp -d); B=localhost:19392; API=http://localhost:16392; T=tsms; PID=; fail=0
trap '[ -n "$PID" ] && kill -9 $PID 2>/dev/null; rm -rf $D' EXIT
CHRONIK_DATA_DIR=$D/data CHRONIK_KAFKA_PORT=19392 CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13392 \
  CHRONIK_UNIFIED_API_PORT=16392 RUST_LOG=info "$BIN" start --data-dir $D/data > $D/log 2>&1 &
PID=$!
for i in $(seq 60); do $K/kafka-broker-api-versions.sh --bootstrap-server $B >/dev/null 2>&1 && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true,searchable=true >/dev/null 2>&1
echo "=== $LABEL ($BIN)"
# 2,000 records over ~4 s.
$K/kafka-producer-perf-test.sh --topic $T --num-records 2000 --record-size 60 --throughput 500 \
  --producer-props bootstrap.servers=$B acks=all linger.ms=0 >/dev/null 2>&1
sleep 3
stamps=$(kcat -C -b $B -t $T -o beginning -e -q -f '%T\n' 2>/dev/null)
at() { sed -n "$1p" <<<"$stamps"; }
sql() { curl -s $API/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(*) AS n FROM $T WHERE _timestamp >= to_timestamp_millis($1) AND _timestamp <= to_timestamp_millis($2)\"}" | jq -r '.rows[0].n // .error'; }
search() { curl -s $API/$T/_search -H 'Content-Type: application/json' -d "{\"size\":0,\"track_total_hits\":true,\"query\":{\"bool\":{\"filter\":[{\"range\":{\"timestamp\":{\"gte\":$1,\"lte\":$2}}}]}}}" | jq -r '.hits.total.value // .error'; }
check() { # <phase>
  local r a b want got s
  for r in "1 2000" "300 300" "300 301" "250 777" "1234 1999"; do
    set -- "$1" $r; a=$(at $2); b=$(at $3)
    want=$(awk -v a="$a" -v b="$b" '$1>=a && $1<=b' <<<"$stamps" | wc -l); got=$(search $a $b); s=$(sql $a $b)
    if [ "$got" = "$want" ] && [ "$s" = "$want" ]; then echo "  ok   $1: records $2 to $3: $got"
    else echo "  FAIL $1: records $2 to $3: search $got, /_sql $s, true count $want"; fail=1; fi
  done
  # Every record, in pages of 700, by timestamp and offset.
  for dir in asc desc; do
    got=$(for from in 0 700 1400; do
      curl -s $API/$T/_search -H 'Content-Type: application/json' \
        -d "{\"from\":$from,\"size\":700,\"sort\":[{\"timestamp\":\"$dir\"},{\"offset\":\"$dir\"}]}" | jq -r '.hits.hits[] | "\(.sort[0]) \(._source.offset)"'
    done)
    want=$(awk '{print $1, NR-1}' <<<"$stamps" | if [ $dir = asc ]; then sort -n -k1,1 -k2,2; else sort -nr -k1,1 -k2,2; fi)
    if [ "$got" = "$want" ]; then echo "  ok   $1: sorted by timestamp $dir, all $(wc -l <<<"$got") records"
    else echo "  FAIL $1: sort by timestamp $dir: $(diff <(echo "$got") <(echo "$want") | grep -c '^<') of $(wc -l <<<"$got") out of place; first $(head -1 <<<"$got"), want $(head -1 <<<"$want")"; fail=1; fi
  done
}
[ "$(wc -l <<<"$stamps")" = 2000 ] || { echo "FAIL: read $(wc -l <<<"$stamps") records of 2000"; exit 1; }
check hot
for i in $(seq 40); do [ -n "$(find $D/data/segments/tantivy_indexes -name '*.tar' 2>/dev/null)" ] && break; sleep 3; done
[ -n "$(find $D/data/segments/tantivy_indexes -name '*.tar')" ] || { echo "FAIL: nothing archived"; exit 1; }
kill $PID; wait $PID 2>/dev/null
CHRONIK_HOT_TEXT_ENABLED=false CHRONIK_KAFKA_PORT=19392 CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13392 \
  CHRONIK_UNIFIED_API_PORT=16392 RUST_LOG=info "$BIN" start --data-dir $D/data >> $D/log 2>&1 &
PID=$!
for i in $(seq 60); do curl -fsS -m 2 $API/health >/dev/null 2>&1 && break; sleep 1; done; sleep 3
check archived
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
