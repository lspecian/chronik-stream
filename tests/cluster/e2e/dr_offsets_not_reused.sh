#!/bin/bash
# A node restored from the object store never hands out an offset twice (#263).
#
# Records acknowledged but not yet archived are lost with the disk: that is
# what a backup an interval old means. What must not happen is the next record
# taking a lost record's offset, so that a consumer that read offset N before
# the loss finds another record there after it.
#
#   1. One node archives to SeaweedFS (S3). 5,000 records "a", archived.
#   2. 3,000 records "b", read back by a consumer (offsets 5000..7999), and
#      the node is killed (-9) at once: "b" is in the WAL only.
#   3. The data directory is deleted and the node restored. It says which
#      offsets went with the disk, its log ends at 8000 or above, and 100 new
#      records "c" all get offsets from there on. Reading from the start gives
#      every "a", every "c" and no offset twice; a reader placed at 6000 gets
#      the "c" records. A restart keeps it.
#   4. The object store stops answering: after CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS
#      produce goes on (chronik_offset_reserve_unprotected 1), and the reserve
#      is stored again once the store is back (0).
#
# Usage: dr_offsets_not_reused.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, docker (pulls chrislusf/seaweedfs).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
command -v kcat >/dev/null || { echo "SKIP: kcat not installed"; exit 77; }
command -v docker >/dev/null || { echo "SKIP: docker not installed"; exit 77; }
D=tests/cluster/data/dro-$LABEL; LOG=tests/cluster/logs/dro-$LABEL
B=localhost:9092
S3=http://127.0.0.1:8333; BUCKET=chronik-dro
PREFIX="run-$LABEL-$(date +%s)" # fresh per run
SW=chronik-dro-seaweedfs
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
keys() { curl -s "$S3/$BUCKET?list-type=2&max-keys=1000&prefix=$PREFIX/$1" | grep -o '<Key>[^<]*</Key>' | sed 's/<[^>]*>//g'; }
gen() { seq 0 $(($2 - 1)) | awk -v k="$1" '{ printf "%s%06d-%064d\n", k, $1, $1 }'; } # <letter> <count>
end_of() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic "$1" 2>/dev/null | awk -F: '{s+=$3} END {print s+0}'; }
metric() { curl -s -m 5 localhost:13092/metrics | awk -v m="$1" '$1 == m { print $2 }'; }
# "<offset> <first letter>" of every record from an offset on.
dump() { timeout 60 kcat -C -b $B -t "$1" -p 0 -o "$2" -e -q -f '%o %s\n' 2>/dev/null | cut -c1-12 | awk '{ print $1, substr($2, 1, 1) }'; }
wipe() { [ -n "$D" ] && rm -rf "$REPO/$D" && mkdir -p "$REPO/$D"; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh # exits when the ports are taken
docker rm -f $SW >/dev/null 2>&1
docker run -d --name $SW -p 8333:8333 chrislusf/seaweedfs server -s3 >/dev/null \
  || { echo "FAIL: could not start SeaweedFS"; exit 1; }
for _ in $(seq 60); do curl -s -o /dev/null -m 2 "$S3" && break; sleep 1; done
curl -s -X PUT "$S3/$BUCKET" >/dev/null

mkdir -p "$(dirname "$LOG")"; wipe
pid=
start_node() { # <log suffix> [env...]
  env CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_DR_UPLOAD_INTERVAL_SECS=2 CHRONIK_OFFSET_RESERVE_MAX_WAIT_MS=3000 \
    CHRONIK_OFFSET_RESERVE_SETTLE_SECS=5 \
    OBJECT_STORE_BACKEND=s3 S3_ENDPOINT=$S3 S3_BUCKET=$BUCKET S3_PREFIX=$PREFIX \
    S3_REGION=us-east-1 S3_ACCESS_KEY=any S3_SECRET_KEY=any S3_PATH_STYLE=true S3_DISABLE_SSL=true \
    "${@:2}" "$BIN" start --data-dir "$D" > "$LOG-$1.log" 2>&1 &
  pid=$!
  for _ in $(seq 120); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "FAIL: node did not come up ($LOG-$1.log)"; exit 1
}
stop_node() { kill $pid 2>/dev/null; wait $pid 2>/dev/null; pid=; }
trap 'stop_node; docker rm -f $SW >/dev/null 2>&1' EXIT

start_node first
$K/kafka-topics.sh --bootstrap-server $B --create --topic dro --partitions 1 --replication-factor 1 >/dev/null 2>&1
$K/kafka-topics.sh --bootstrap-server $B --create --topic dro-quiet --partitions 1 --replication-factor 1 >/dev/null 2>&1
gen a 5000 | kcat -P -b $B -t dro -p 0 -X acks=all 2>/dev/null
gen q 500 | kcat -P -b $B -t dro-quiet -p 0 -X acks=all 2>/dev/null
expect "before: records" "$(end_of dro)" "5000"
# Archived: the idle segment is sealed after 30 s and the indexer takes it.
for _ in $(seq 40); do
  [ "$(keys segments/dro/ | wc -l)" -ge 1 ] && [ "$(keys segments/dro-quiet/ | wc -l)" -ge 1 ] && break
  sleep 5
done
expect "before: 'a' is archived" "$([ "$(keys segments/dro/ | wc -l)" -ge 1 ] && echo yes || echo no)" "yes"
sleep 6 # two upload intervals: the images hold the archived state

echo "-- 3,000 records acknowledged, read, and lost with the disk before they are archived"
gen b 3000 | kcat -P -b $B -t dro -p 0 -X acks=all 2>/dev/null
expect "before the loss: a reader saw 'b' at 5000..7999" "$(dump dro 5000 | awk '$2 == "b"' | wc -l)" "3000"
kill -9 $pid; wait $pid 2>/dev/null; pid=

wipe
start_node restored
grep -E 'Restored from the object store' "$LOG-restored.log" | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-260 | sed 's/^/  /'
grep -E 'dro-0: restored from the object store' "$LOG-restored.log" | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-400 | sed 's/^/  /'
expect "restored: the lost offsets of dro-0 are named" \
  "$(grep -c 'dro-0: restored from the object store, which holds its records up to offset 5000' "$LOG-restored.log")" "1"
expect "restored: nothing is said about a partition that lost nothing" \
  "$(grep -c 'dro-quiet-0: restored from the object store' "$LOG-restored.log")" "0"
end=$(end_of dro)
expect "restored: the log ends above every offset handed out" "$([ "${end:-0}" -ge 8000 ] && echo yes || echo "no ($end)")" "yes"
expect "restored: dro-quiet ends where it did" "$(end_of dro-quiet)" "500"
expect "restored: the gap is a reserve step, not more" "$([ "${end:-0}" -le 508000 ] && echo yes || echo "no ($end)")" "yes"

gen c 100 | kcat -P -b $B -t dro -p 0 -X acks=all 2>/dev/null
all=$(dump dro beginning)
first_c=$(echo "$all" | awk '$2 == "c" { print $1; exit }')
expect "restored: new records start above the lost ones" "$([ "${first_c:-0}" -ge 8000 ] && echo yes || echo "no ($first_c)")" "yes"
expect "restored: every 'a' is there" "$(echo "$all" | awk '$2 == "a"' | wc -l)" "5000"
expect "restored: every 'c' is there" "$(echo "$all" | awk '$2 == "c"' | wc -l)" "100"
expect "restored: no offset below 8000 holds anything but 'a'" "$(echo "$all" | awk '$1 < 8000 && $2 != "a"' | wc -l)" "0"
expect "restored: no offset twice" "$(echo "$all" | awk '{ print $1 }' | sort -n | uniq -d | wc -l)" "0"
expect "restored: a reader placed at 6000 gets the new records" "$(dump dro 6000 | awk '$2 == "c"' | wc -l)" "100"
gen r 10 | kcat -P -b $B -t dro-quiet -p 0 -X acks=all 2>/dev/null
expect "restored: dro-quiet continues without a gap" "$(dump dro-quiet 500 | head -1)" "500 r"
expect "restored: reserves are stored" "$([ "$(metric chronik_offset_reserve_uploads_total)" -ge 1 ] 2>/dev/null && echo yes || echo no)" "yes"
expect "restored: reserve object in the bucket" "$(keys dr/offsets/ | grep -c 'node-1.img')" "1"
after=$(end_of dro)
stop_node

echo "-- restart, disk intact"
start_node again
expect "again: the log ends where it did" "$(end_of dro)" "$after"
gen d 10 | kcat -P -b $B -t dro -p 0 -X acks=all 2>/dev/null
expect "again: new records follow on" "$(dump dro "$after" | head -1)" "$after d"
expect "again: nothing reported lost" "$(grep -c 'restored from the object store, which holds' "$LOG-again.log")" "0"

echo "-- the object store stops answering"
expect "store up: protected" "$(metric chronik_offset_reserve_unprotected)" "0"
docker pause $SW >/dev/null
before=$(end_of dro)
# More than a reserve step (100,000 offsets): the reserve must be raised.
timeout 120 "$K/kafka-producer-perf-test.sh" --topic dro --num-records 300000 --record-size 64 --throughput -1 \
  --producer-props bootstrap.servers=$B acks=1 >/dev/null 2>&1
expect "store down: produce went on" "$(end_of dro)" "$((before + 300000))"
expect "store down: unprotected" "$(metric chronik_offset_reserve_unprotected)" "1"
expect "store down: said at ERROR" "$(grep -c 'Offset reserve: the object store took no offset reserve' "$LOG-again.log")" "1"
docker unpause $SW >/dev/null
for _ in $(seq 60); do [ "$(metric chronik_offset_reserve_unprotected)" = "0" ] && break; sleep 2; done
expect "store back: protected again" "$(metric chronik_offset_reserve_unprotected)" "0"
expect "panics" "$(cat "$LOG"-*.log | grep -c panicked)" "0"

if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
