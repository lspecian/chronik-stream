#!/bin/bash
# `match` operators, `match_phrase`, exact keyword values and term patterns
# answer the right counts, from the hot index, from archives, and from
# archives alone.
#
# Up to v2.22.2 a match's `operator` and `minimum_should_match` were ignored
# (an AND search counted records holding any one word), `match_phrase`,
# `prefix`, `wildcard` and `regexp` were refused, and a `term` on a JSON
# string matched every value holding its words (`frontend` also found
# `frontend-proxy`); `x.keyword` is now the exact value. Up to v2.23.10 a
# `term` on a record field (`offset`, `partition`) returned no hits once the
# records were archived (the count was right): an archive's term filter holds
# text terms only, and the term's absence from it skipped every archive.
#
# 1,200 log-shaped JSON records over 3 partitions, RF3: record i has body
# template i%6 and service (i/6)%5. Each query's expected count is computed
# here from the templates it matches. Checked while hot, once archived, and
# after a restart with the hot index off.
#
# Usage: search_query_dsl.sh <binary> <label>
# Needs: KAFKA_HOME, kcat.
set -u
TEST_BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
C=tests/cluster; B=localhost:9092
cd "$REPO"
fail=0
up() { for _ in $(seq 120); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
expect() { # what actual expected
  if [ "$2" = "$3" ]; then echo "  ok   $1"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
WORK=$(mktemp -d)
BODIES=("failed to place order" "failed order lookup" "charge card failed cache"
        "place the order failed" "connection refused" "payment charged ok")
SERVICES=(frontend frontend-proxy payment checkout cart)
count() { # query-json -> hits.total.value
  curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' \
    -d "{\"query\":$1,\"size\":0,\"track_total_hits\":true}" \
    | grep -o '"total":{"value":[0-9]*' | grep -o '[0-9]*$'
}
page() { # query-json -> hits a page of 10 returns
  curl -s -m 60 -X POST "localhost:6092/$T/_search" -H 'Content-Type: application/json' \
    -d "{\"query\":$1,\"size\":10}" | grep -o '"_id":' | wc -l
}
# want <body templates, e.g. "0 1 3"> [service] -> records with one of those bodies (and that service)
want() { awk -v set=" $1 " -v svc="${2:-}" '
  index(set, " " $1 " ") && (svc == "" || $2 == svc) { n++ } END { print n + 0 }' "$WORK/rows"; }
# within <body templates> <first> <last> -> records with one of those bodies and index first..last
within() { awk -v set=" $1 " -v lo="$2" -v hi="$3" '
  index(set, " " $1 " ") && $3 >= lo && $3 <= hi { n++ } END { print n + 0 }' "$WORK/rows"; }

echo "=== $LABEL ($TEST_BIN)"
$C/stop.sh >/dev/null 2>&1
CHRONIK_BIN=$TEST_BIN $C/start.sh >/dev/null 2>&1 || { echo "FAIL: start.sh failed"; exit 1; }
up || { echo "FAIL: cluster did not start"; exit 1; }
T=dsl-$LABEL
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 3 --replication-factor 3 >/dev/null 2>&1
sleep 5
: > "$WORK/rows" # body-template service
for p in 0 1 2; do
  : > "$WORK/p$p"
  for i in $(seq $((p * 400)) $((p * 400 + 399))); do
    b=$((i % 6)); s=${SERVICES[$(((i / 6) % 5))]}
    # Timestamp: epoch ms, one record a second from 2025-09-23T00:00:00Z.
    printf '{"Body":"%s","ServiceName":"%s","SeverityNumber":%d,"Timestamp":%d}\n' "${BODIES[$b]}" "$s" $((i % 24)) $((1758585600000 + i * 1000)) >> "$WORK/p$p"
    echo "$b $s $i" >> "$WORK/rows"
  done
  kcat -P -b $B -t $T -p $p -X acks=all -l "$WORK/p$p" 2>/dev/null
done
sleep 5

CASES=(
  'match AND|{"match":{"Body":{"query":"failed order","operator":"and"}}}|0 1 3|'
  'match OR|{"match":{"Body":{"query":"failed charge","operator":"or"}}}|0 1 2 3 5|'
  'match minimum_should_match 2|{"match":{"Body":{"query":"charge cache order zzz","minimum_should_match":2}}}|2|'
  'match minimum_should_match 75%|{"match":{"Body":{"query":"charge card failed order","minimum_should_match":"75%"}}}|2|'
  'match_phrase|{"match_phrase":{"Body":"failed to place order"}}|0|'
  'match_phrase two words|{"match_phrase":{"Body":"place order"}}|0|'
  'match_phrase slop 1|{"match_phrase":{"Body":{"query":"place order","slop":1}}}|0 3|'
  'phrase OR term|{"bool":{"should":[{"match_phrase":{"Body":"failed to place order"}},{"match":{"Body":"charge"}}],"minimum_should_match":1}}|0 2 5|'
  'phrase AND term|{"bool":{"must":[{"match_phrase":{"Body":"failed to place order"}},{"match":{"Body":"charge"}}]}}||'
  'prefix|{"prefix":{"Body":"charg"}}|2 5|'
  'wildcard|{"wildcard":{"Body":"*nnec*"}}|4|'
  'wildcard suffix|{"wildcard":{"Body":"*rd"}}|2|'
  'wildcard leading ?|{"wildcard":{"Body":"?ach"}}|2|'
  'wildcard matching nothing|{"wildcard":{"Body":"*zzq*"}}||'
  'wildcard on another path|{"wildcard":{"ServiceName":"*rox*"}}|0 1 2 3 4 5|frontend-proxy'
  'regexp class first|{"regexp":{"Body":"[b-d]ard"}}|2|'
  'regexp|{"regexp":{"Body":"ord.*"}}|0 1 3|'
  'regexp single char|{"regexp":{"Body":"c.ch"}}|2|'
  'term on analyzed service|{"term":{"ServiceName":"frontend"}}|0 1 2 3 4 5|frontend+proxy'
  'keyword exact|{"term":{"ServiceName.keyword":"frontend"}}|0 1 2 3 4 5|frontend'
  'keyword filter beside AND|{"bool":{"must":[{"match":{"Body":{"query":"failed order","operator":"and"}}}],"filter":[{"term":{"ServiceName.keyword":"checkout"}}]}}|0 1 3|checkout'
  'negation|{"bool":{"must":[{"match":{"Body":"failed"}}],"must_not":[{"match":{"Body":"cache"}}]}}|0 1 3|'
  'date range, ISO without zone|{"range":{"Timestamp":{"gte":"2025-09-23T00:05:00","lte":"2025-09-23T00:10:00"}}}|0 1 2 3 4 5|@300-600'
  'date range filter beside match|{"bool":{"must":[{"match":{"Body":"failed"}}],"filter":[{"range":{"Timestamp":{"gte":"2025-09-23T00:00:00Z","lt":"2025-09-23T00:10:00Z"}}}]}}|0 1 2 3|@0-599'
  # Terms of record fields: one record per partition holds offset 7; offset 0 is
  # records 0, 400 and 800, of which 0 and 800 say "failed".
  'term on the offset|{"term":{"offset":7}}||=3'
  'term on the partition|{"term":{"partition":1}}||=400'
  'offset filter beside match|{"bool":{"must":[{"match":{"Body":"failed"}}],"filter":[{"term":{"offset":0}}]}}||=2'
)

round() { # label
  echo "$1:"
  for c in "${CASES[@]}"; do
    IFS='|' read -r name query bodies svc <<<"$c"
    local expected
    if [[ "$svc" == =* ]]; then
      expected=${svc#=}
    elif [[ "$svc" == @* ]]; then
      IFS=- read -r lo hi <<<"${svc#@}"
      expected=$(within "$bodies" "$lo" "$hi")
    elif [ "$svc" = frontend+proxy ]; then
      expected=$(( $(want "$bodies" frontend) + $(want "$bodies" frontend-proxy) ))
    else
      expected=$(want "$bodies" "$svc")
    fi
    expect "$name" "$(count "$query")" "$expected"
    # The page of hits takes another way than the count: it asks each
    # archive's term filter first.
    [[ "$svc" == =* ]] && expect "$name, page of hits" "$(page "$query")" "$((expected < 10 ? expected : 10))"
  done
}

round "hot"
for _ in $(seq 60); do
  [ "$(find $C/data -path "*/$T/*" \( -name '*.tar' -o -name '*.tar.gz' \) 2>/dev/null | wc -l)" -ge 9 ] && break
  sleep 5
done
echo "archives on disk: $(find $C/data -path "*/$T/*" \( -name '*.tar' -o -name '*.tar.gz' \) 2>/dev/null | wc -l)"
sleep 10
round "archived, hot index on"

CHRONIK_HOT_TEXT_ENABLED=false CHRONIK_BIN=$TEST_BIN $C/restart.sh >/dev/null 2>&1 || { echo "FAIL: restart.sh failed"; exit 1; }
up || { echo "FAIL: cluster did not restart"; exit 1; }
sleep 15
round "restarted, hot index off"

rm -rf "$WORK"
$C/stop.sh >/dev/null 2>&1
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
