#!/bin/bash
# A partition whose leader dies and stays down has a new leader within
# seconds (#260).
#
# The catalog leader moves a partition off a broker it has not heard from for
# the liveness window. The window was 30 s: with acks=all, produces to the
# partition timed out for about 28 s whenever the broker did not come back
# (a drained Kubernetes node, a dead disk), against about 5 s when it
# restarted at once.
#
#   1. Three nodes, topic fo with 3 partitions, replication 3.
#   2. Healthy for 20 s: no leader changes (a short window must not take
#      live brokers for dead).
#   3. The leader of a partition, not the catalog leader, is killed (kill -9)
#      and stays down: one acks=all record to that partition is delivered
#      within 15 s. The node is started again.
#   4. The catalog leader is killed and stays down: the new catalog leader
#      must watch for a full window before it decides, so a record to a
#      partition the dead node led is delivered within 20 s.
#   5. Every acknowledged record is in the log.
#
# Usage: leader_failover_time.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, jq.
set -u
export CHRONIK_BIN=${1:?binary under test}; LABEL=${2:?label}
source "$(dirname "$0")/../catalog/lib.sh"
T=fo
bad=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; bad=1; fi
}
# "<partition> <leader>" per partition, as a live node sees it.
leaders() { kcat -L -b "localhost:$(port_of "$1")" -t $T -J 2>/dev/null | jq -r '.topics[] | select(.topic == "'$T'") | .partitions[] | "\(.partition) \(.leader)"' | sort -n; }
# Milliseconds until one acks=all record to a partition is delivered.
deliver() { # partition, bootstrap node
  local t0; t0=$(date +%s%3N)
  echo "after-kill-$1-$t0" | kcat -P -b "localhost:$(port_of "$2")" -t $T -p "$1" -X acks=all -X message.timeout.ms=90000 2>/dev/null \
    || { echo 999999; return; }
  echo $(( $(date +%s%3N) - t0 ))
}
within() { [ "$2" -le "$3" ] && echo "  ok   $1: $2 ms" || { echo "  FAIL $1: $2 ms, limit $3 ms"; bad=1; }; }

echo "=== $LABEL ($CHRONIK_BIN)"
cluster_start || { echo "FAIL: cluster did not start"; exit 1; }
trap cluster_stop EXIT
"$K"/kafka-topics.sh --bootstrap-server "$BOOTS" --create --topic $T --partitions 3 --replication-factor 3 >/dev/null 2>&1
sleep 5
sent=0
for p in 0 1 2; do
  seq 100 | kcat -P -b "$BOOTS" -t $T -p $p -X acks=all 2>/dev/null && sent=$((sent + 100))
done

echo "-- healthy cluster"
before=$(leaders 1); sleep 20
expect "leaders unchanged while every broker is up" "$(leaders 1 | tr '\n' ' ')" "$(tr '\n' ' ' <<< "$before")"

echo "-- a partition leader dies and stays down"
cat_leader=$(wait_leader 20)
read -r part victim <<< "$(awk -v c="$cat_leader" '$2 != c { print; exit }' <<< "$before")"
other=$(for n in 1 2 3; do [ "$n" != "$victim" ] && { echo "$n"; break; }; done)
echo "   catalog leader: node $cat_leader; killing node $victim, the leader of $T-$part"
node_kill "$victim"
ms=$(deliver "$part" "$other"); [ "$ms" != 999999 ] && sent=$((sent + 1))
within "record delivered to $T-$part after its leader died" "$ms" 15000
new=$(leaders "$other" | awk -v p="$part" '$1 == p { print $2 }')
expect "$T-$part has another leader" "$([ -n "$new" ] && [ "$new" != "$victim" ] && echo yes || echo "no ($new)")" "yes"
node_start "$victim" >/dev/null || echo "  (node $victim did not restart)"
sleep 20

echo "-- the catalog leader dies and stays down"
cat_leader=$(wait_leader 20)
other=$(for n in 1 2 3; do [ "$n" != "$cat_leader" ] && { echo "$n"; break; }; done)
part=$(leaders "$other" | awk -v c="$cat_leader" '$2 == c { print $1; exit }')
if [ -z "$part" ]; then
  # Leadership has not returned to it yet: any partition shows the catalog
  # leader's change-over, none shows a partition failover.
  echo "   node $cat_leader leads no partition of $T; this step needs one"; bad=1
else
  echo "   killing node $cat_leader, the catalog leader and the leader of $T-$part"
  node_kill "$cat_leader"
  ms=$(deliver "$part" "$other"); [ "$ms" != 999999 ] && sent=$((sent + 1))
  within "record delivered to $T-$part after the catalog leader died" "$ms" 20000
fi
node_start "$cat_leader" >/dev/null || echo "  (node $cat_leader did not restart)"
sleep 15

echo "-- nothing lost"
ends=$("$K"/kafka-get-offsets.sh --bootstrap-server "$BOOTS" --topic $T 2>/dev/null | awk -F: '{ s += $3 } END { print s + 0 }')
expect "records in the log" "$ends" "$sent"
expect "panics" "$(panics)" "0"
if [ $bad = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
