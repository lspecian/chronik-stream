#!/bin/bash
# DescribeConfigs through librdkafka reports an auto-created topic's
# effective feature switches (#192).
#
# On the 3-node local cluster (start.sh sets CHRONIK_DEFAULT_SEARCHABLE and
# CHRONIK_DEFAULT_COLUMNAR to true), a topic auto-created by its first
# produce stores no `searchable` or `columnar.enabled`; DescribeConfigs left
# them out, so a client could not tell it was searchable. Asked through
# librdkafka (with the version negotiation off, as chronik-signal's admin
# client runs), it must report searchable=true and columnar.enabled=true as
# defaults, and a topic created with searchable=false must report its own
# value. The Java client must agree.
#
# Usage: describe_configs_librdkafka.sh <binary> <label>
# Needs: KAFKA_HOME, kcat, and the probe: cargo build --release -p chronik-bench
#        --bin describe-configs-probe (or DESCRIBE_CONFIGS_PROBE=<path>).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
PROBE=${DESCRIBE_CONFIGS_PROBE:-$REPO/target/release/describe-configs-probe}
[ -x "$PROBE" ] || { echo "SKIP: no describe-configs-probe at $PROBE"; exit 77; }
B=localhost:9092
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
probe() { "$PROBE" $B "$1" api.version.request=false broker.version.fallback=0.10.0; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1' EXIT
sleep 5
echo hello | kcat -P -b $B -t dc-auto -X acks=all 2>/dev/null
$K/kafka-topics.sh --bootstrap-server $B --create --topic dc-explicit --partitions 1 --replication-factor 3 \
  --config retention.ms=3600000 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name dc-explicit \
  --add-config searchable=false >/dev/null 2>&1
sleep 3

out=$(probe dc-auto 2>&1); rc=$?
[ $rc -eq 0 ] && ok "librdkafka describes the auto-created topic" || bad "librdkafka describes the auto-created topic: $out"
echo "$out" | grep -qx 'searchable=true default=true source=Default' \
  && ok "auto-created: searchable=true, a default" || bad "auto-created: searchable=true, a default (got: $(echo "$out" | grep '^searchable' || echo missing))"
echo "$out" | grep -qx 'columnar.enabled=true default=true source=Default' \
  && ok "auto-created: columnar.enabled=true, a default" || bad "auto-created: columnar.enabled=true, a default"
echo "$out" | grep -q '^retention.ms=604800000 ' && ok "auto-created: Kafka keys still reported" || bad "auto-created: Kafka keys still reported"

out=$(probe dc-explicit 2>&1)
echo "$out" | grep -qx 'searchable=false default=false source=DynamicTopic' \
  && ok "explicit: the topic's searchable=false" || bad "explicit: the topic's searchable=false (got: $(echo "$out" | grep '^searchable' || echo missing))"
[ "$(echo "$out" | grep -c '^searchable=')" -eq 1 ] && ok "explicit: searchable reported once" || bad "explicit: searchable reported once"
echo "$out" | grep -q '^retention.ms=3600000 default=false' && ok "explicit: retention.ms override" || bad "explicit: retention.ms override"

j=$($K/kafka-configs.sh --bootstrap-server $B --describe --all --entity-type topics --entity-name dc-auto 2>&1)
echo "$j" | grep -q 'searchable=true' && ok "Java client agrees" || bad "Java client agrees: $(echo "$j" | tail -2)"

[ $fail -eq 0 ] && echo "PASS" || echo "FAIL"
exit $fail
