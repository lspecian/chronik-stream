#!/bin/bash
# Every request version a broker advertises is answered in the shape Kafka's
# own schemas define, and a version it does not serve is refused the way
# Kafka refuses it.
#
# On the 3-node local cluster, wire-probe sends one well-formed request per
# advertised API version to each node and decodes the answer with the
# generated Kafka schemas (kafka-protocol): a decode error, bytes left over,
# no answer, or an answer carrying an error that means the broker failed or
# did not understand (-1, 2, 35, 42, 56) fails. Up to v2.23.5, 16 answers
# failed to decode: DescribeLogDirs v0 lacked a byte
# (kafka-log-dirs.sh died with "Buffer underflow"), ApiVersions v1-2 put the
# throttle time first, CreatePartitions v0 lacked error_message, the
# advertised broker-to-broker APIs and every failed request were answered with
# a bare 2-byte error code, an unsupported ApiVersions got 2 bytes instead of
# the supported list, and an unadvertised Produce v10 was parsed and answered.
# Behind answers in the right shape, more failed: JoinGroup v6-8 was encoded
# as non-flexible, FindCoordinator v3 parsed and answered as v2, AlterConfigs
# v2 had no flexible encoding, a JoinGroup with foreign protocol metadata or
# into a group awaiting SyncGroup failed, and Fetch v13 (topic ids, which no
# topic carries on the wire) was advertised but never parsed.
# kafka-log-dirs.sh (Java client) must describe the probe topic too.
#
# Usage: wire_schema.sh <binary> <label>
# Needs: KAFKA_HOME, and the probe: cargo build --release -p chronik-bench
#        --bin wire-probe (or WIRE_PROBE=<path>).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$REPO"
PROBE=${WIRE_PROBE:-$REPO/target/release/wire-probe}
[ -x "$PROBE" ] || { echo "SKIP: no wire-probe at $PROBE"; exit 77; }
fail=0
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }

echo "=== $LABEL ($BIN)"
tests/cluster/stop.sh >/dev/null 2>&1
CHRONIK_BIN="$BIN" tests/cluster/start.sh >/dev/null 2>&1 || { echo "FAIL: cluster did not start"; exit 1; }
trap 'tests/cluster/stop.sh >/dev/null 2>&1' EXIT
sleep 5

for port in 9092 9093 9094; do
  out=$("$PROBE" localhost:$port wire-probe 2>&1); rc=$?
  summary=$(echo "$out" | tail -1)
  if [ $rc -eq 0 ]; then
    ok "node :$port: $summary"
  else
    bad "node :$port: $summary"
    echo "$out" | grep -v ': ok' | sed 's/^/         /' | head -20
  fi
done

out=$($K/kafka-log-dirs.sh --bootstrap-server localhost:9092 --describe --topic-list wire-probe 2>&1)
echo "$out" | grep -q '"partition":"wire-probe-0"' \
  && ok "kafka-log-dirs.sh describes the topic" \
  || bad "kafka-log-dirs.sh describes the topic: $(echo "$out" | grep -iE 'exception|underflow' | head -1)"

[ $fail -eq 0 ] && echo "PASS" || echo "FAIL"
exit $fail
