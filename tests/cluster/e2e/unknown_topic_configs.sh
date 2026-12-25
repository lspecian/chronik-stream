#!/bin/bash
# A topic config name that is no topic config is refused, not stored (#262).
#
# AlterConfigs and CreateTopics accepted any name, kept it and listed it in
# DescribeConfigs as a dynamic topic config: `remote.storage.enable=false`
# answered "Completed updating config" while the topic's segments went on to
# the bucket, and a misspelt `columnar.enabeld=true` looked set.
#
# One node. Through kafka-configs.sh (IncrementalAlterConfigs), the legacy
# AlterConfigs and CreateTopics (Java AdminClient): a made-up name, a misspelt
# feature config and the tiered-storage configs are refused with
# INVALID_CONFIG and change nothing, also when sent together with a valid one;
# Kafka's own topic configs and this broker's feature configs are accepted.
#
# Usage: unknown_topic_configs.sh <binary> <label>
# Needs: KAFKA_HOME, a JDK (java runs the single-file ConfigTool).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
D=tests/cluster/data/unknown-configs-$LABEL; LOG=tests/cluster/logs/unknown-configs-$LABEL
B=localhost:9092; T=cfg
fail=0
expect() {
  if [ "$2" = "$3" ]; then echo "  ok   $1: $2"
  else echo "  FAIL $1: got '$2', want '$3'"; fail=1; fi
}
rm -rf "$D"; mkdir -p "$D" "$(dirname "$LOG")"
echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
. tests/cluster/ports_free.sh
CHRONIK_ADVERTISED_ADDR=localhost "$BIN" start --data-dir "$D/data" > "$LOG-server.log" 2>&1 &
pid=$!
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
trap stop EXIT
for _ in $(seq 60); do curl -fsS -m 2 localhost:6092/health >/dev/null 2>&1 && break; sleep 1; done
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 1 --replication-factor 1 >/dev/null 2>&1
sleep 2

# "refused" or "accepted", by what kafka-configs.sh prints.
add() {
  local out; out=$($K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config "$1" 2>&1)
  if grep -q "Completed updating config" <<< "$out"; then echo accepted
  elif grep -qi "InvalidConfig\|Invalid config\|Unknown topic config\|Unsupported topic config" <<< "$out"; then echo refused
  else echo "other: $(head -c 200 <<< "$out")"; fi
}
# The topic's dynamic configs as DescribeConfigs lists them, "k=v k=v" sorted.
listed() {
  $K/kafka-configs.sh --bootstrap-server $B --describe --entity-type topics --entity-name ${1:-$T} 2>/dev/null \
    | grep -oE '^ +[a-z0-9._]+=[^ ]*' | tr -d ' ' | sort | tr '\n' ' ' | sed 's/ $//'
}
has() { listed "${2:-$T}" | tr ' ' '\n' | grep -c "^$1="; }
tool() { java -cp "$KAFKA_HOME/libs/*" "$REPO/tests/cluster/e2e/ConfigTool.java" "$@" 2>/dev/null; }
val() { printf '%s\n' "$2" | grep "^$1=" | tail -1 | cut -d= -f2-; }

echo "-- IncrementalAlterConfigs (kafka-configs.sh)"
expect "a made-up name" "$(add made.up.key=1)" "refused"
expect "a misspelt feature config" "$(add columnar.enabeld=true)" "refused"
expect "remote.storage.enable" "$(add remote.storage.enable=false)" "refused"
expect "remote.log.copy.disable" "$(add remote.log.copy.disable=true)" "refused"
expect "a valid config sent with an unknown one" "$(add retention.ms=12345678,made.up.key=1)" "refused"
expect "none of them is listed" "$(listed | tr ' ' '\n' | grep -cE '^(made\.up\.key|columnar\.enabeld|remote\.storage\.enable|remote\.log\.copy\.disable)=')" "0"
expect "retention.ms unchanged by the refused request" "$(listed | tr ' ' '\n' | grep -c '^retention\.ms=12345678$')" "0"
expect "this broker's feature configs" "$(add columnar.enabled=true,columnar.compression=zstd,searchable.value.index=false)" "accepted"
expect "Kafka topic configs that change nothing here" "$(add segment.ms=600000,message.timestamp.type=CreateTime,min.cleanable.dirty.ratio=0.5)" "accepted"
expect "retention.ms" "$(add retention.ms=7200000)" "accepted"
expect "local.retention.ms (the local window, #261)" "$(add local.retention.ms=3600000)" "accepted"
sleep 1
expect "columnar.enabled is listed" "$(has columnar.enabled)" "1"
expect "segment.ms is listed" "$(has segment.ms)" "1"

echo "-- AlterConfigs (legacy)"
out=$(tool alter $B $T retention.ms=3600000,made.up.key=1)
expect "an unknown name" "$(val error "$out")" "InvalidConfigurationException"
expect "names the config" "$(val message "$out" | grep -c 'made.up.key')" "1"
expect "the topic keeps its configs" "$(has columnar.enabled)" "1"
expect "known names" "$(val error "$(tool alter $B $T retention.ms=3600000,columnar.enabled=true)")" "NONE"

echo "-- CreateTopics"
out=$(tool create $B cfg-bad retention.ms=3600000,remote.storage.enable=true)
expect "a tiered-storage config" "$(val error "$out")" "InvalidConfigurationException"
expect "names the config" "$(val message "$out" | grep -c 'remote.storage.enable')" "1"
expect "an unknown name" "$(val error "$(tool create $B cfg-bad2 made.up.key=1)")" "InvalidConfigurationException"
expect "the refused topics do not exist" "$($K/kafka-topics.sh --bootstrap-server $B --list 2>/dev/null | grep -c '^cfg-bad')" "0"
expect "known names" "$(val error "$(tool create $B cfg-good columnar.enabled=true,cleanup.policy=delete,segment.ms=600000)")" "NONE"
sleep 1
expect "the topic has its config" "$(has columnar.enabled cfg-good)" "1"
expect "panics" "$(grep -c panicked "$LOG-server.log")" "0"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
