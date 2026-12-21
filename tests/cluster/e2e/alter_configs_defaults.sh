#!/bin/bash
# AlterConfigs through librdkafka (v2, #204) and what a config left out or
# deleted returns to (#205).
#
# librdkafka's AlterConfigs negotiates v2, a flexible version; it was decoded
# as v0/v1, so nothing changed ("Not enough bytes for string"). AlterConfigs
# replaces a topic's configs: one sent without retention.ms left the topic
# with no retention at all instead of the 7-day default, and so did an
# IncrementalAlterConfigs DELETE of retention.ms. An unparsable retention.ms
# was accepted (and ignored) by IncrementalAlterConfigs.
#
# Usage: alter_configs_defaults.sh <binary> <label>
# Needs: KAFKA_HOME and the probe: cargo build --release -p chronik-bench
#        --bin describe-configs-probe (or DESCRIBE_CONFIGS_PROBE=<path>).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
PROBE=${DESCRIBE_CONFIGS_PROBE:-$REPO/target/release/describe-configs-probe}
[ -x "$PROBE" ] || { echo "SKIP: no describe-configs-probe at $PROBE"; exit 77; }
B=localhost:9092
T=ac-retention
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
# The topic's retention.ms as librdkafka's DescribeConfigs reports it.
retention() { "$PROBE" $B $T 2>/dev/null | sed -n 's/^retention\.ms=\([^ ]*\) .*/\1/p'; }
alter() { PROBE_ALTER="$1" "$PROBE" $B $T >/dev/null 2>&1; }
jalter() { $K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T "$@" 2>&1; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1' EXIT
sleep 5
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 3 >/dev/null 2>&1
sleep 2

alter "retention.ms=259200000" && ok "librdkafka AlterConfigs accepted" || bad "librdkafka AlterConfigs accepted"
sleep 1
r=$(retention); [ "$r" = 259200000 ] && ok "librdkafka AlterConfigs set retention.ms (#204)" || bad "librdkafka AlterConfigs set retention.ms (#204): got '$r'"

# #205: a retention set, then an AlterConfigs without retention.ms.
# (librdkafka sends v2 whatever its version settings; v0/v1 decode as before.)
jalter --add-config retention.ms=3600000 >/dev/null; sleep 1
alter "cleanup.policy=delete"; sleep 1
r=$(retention); [ "$r" = 604800000 ] && ok "AlterConfigs without retention.ms: the 7-day default (#205)" \
  || bad "AlterConfigs without retention.ms: the 7-day default (#205): got '$r'"

jalter --add-config retention.ms=3600000 >/dev/null; sleep 1
r=$(retention); [ "$r" = 3600000 ] && ok "IncrementalAlterConfigs SET retention.ms" || bad "IncrementalAlterConfigs SET retention.ms: got '$r'"
jalter --delete-config retention.ms >/dev/null; sleep 1
r=$(retention); [ "$r" = 604800000 ] && ok "IncrementalAlterConfigs DELETE retention.ms: the 7-day default" \
  || bad "IncrementalAlterConfigs DELETE retention.ms: the 7-day default: got '$r'"

# A refused value changes nothing. (rust-rdkafka's alter_configs reports every
# resource as altered, so only the value itself shows the refusal.)
jalter --add-config retention.ms=3600000 >/dev/null; sleep 1
out=$(jalter --add-config retention.ms=abc)
echo "$out" | grep -qi "invalid" && ok "IncrementalAlterConfigs refuses retention.ms=abc" || bad "IncrementalAlterConfigs refuses retention.ms=abc: $(echo "$out" | tail -1)"
alter "retention.ms=-5"; sleep 1
r=$(retention); [ "$r" = 3600000 ] && ok "refused values change nothing" || bad "refused values change nothing: got '$r'"

[ $fail -eq 0 ] && echo "PASS" || echo "FAIL"
exit $fail
