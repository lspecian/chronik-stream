#!/bin/bash
# #274/#275: a full-speed load does not get a broker under a memory limit
# killed, and every record it acknowledged becomes countable by /_sql.
#
# Single node as a user systemd service with MemoryMax (3 GB by default), two
# columnar topics of three partitions (logs also searchable), compressible
# JSON produced as fast as two producers go. Up to v2.23.11 the indexer
# decoded every partition's whole WAL segment at once, a few copies each, and
# produce queued every batch for the hot search index without a bound: 12M
# records took 23–25 GB, and a broker under 8 GB was killed by the kernel.
#
# Usage: ingest_memory_limit.sh <binary> <label>
# Needs: KAFKA_HOME, jq, systemd-run --user with the memory controller
# (exit 77 without). Env: MEMORY_LIMIT (3G), RECORDS (3000000).
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
LIMIT=${MEMORY_LIMIT:-3G}; N=${RECORDS:-3000000}
B=localhost:9092; fail=0
U=chronik-memtest-$$
systemd-run --user --scope -q -p MemoryMax=64M true 2>/dev/null || { echo "SKIP: no systemd user scope with a memory limit"; exit 77; }
D=$(mktemp -d "${TMPDIR:-/tmp}/ingest-mem.XXXXXX")
trap 'systemctl --user stop $U 2>/dev/null; systemctl --user reset-failed $U 2>/dev/null; pkill -f "bootstrap.servers=$B " 2>/dev/null; rm -rf "$D"' EXIT
echo "=== $LABEL ($BIN), limit $LIMIT, $N records"

# Payloads: JSON log records and spans of ~500–700 bytes, words repeating as
# in real logs (zstd takes them to a tenth or less of their size).
awk 'BEGIN { srand(7); split("alpha beta gamma delta connection timeout refused retry upstream cache miss hit user order payment queue worker shard replica leader commit",w," ");
  split("INFO WARN ERROR DEBUG",lv," "); split("api checkout cart auth search billing",sv," ");
  for (i = 0; i < 3000; i++) { m = ""; for (j = 0; j < 40; j++) m = m w[int(rand()*20)+1] " ";
    printf "{\"timestamp\":\"2026-12-27T12:%02d:%02d.%03dZ\",\"level\":\"%s\",\"service\":\"%s\",\"trace_id\":\"%08x%08x\",\"span_id\":\"%08x\",\"body\":\"%s\",\"attributes\":{\"host\":\"node-%d\",\"pod\":\"%s-%d\",\"region\":\"eu-%d\"}}\n",
      int(rand()*60), int(rand()*60), int(rand()*1000), lv[int(rand()*4)+1], sv[int(rand()*6)+1], int(rand()*2^31), int(rand()*2^31), int(rand()*2^31), m, int(rand()*40), sv[int(rand()*6)+1], int(rand()*9), int(rand()*3) } }' > "$D/logs.jsonl"
awk 'BEGIN { srand(11); split("GET POST PUT DELETE",mv," "); split("/api/orders /api/cart /api/users /api/search /api/pay /health",pv," ");
  for (i = 0; i < 3000; i++)
    printf "{\"trace_id\":\"%08x%08x\",\"span_id\":\"%08x\",\"parent_span_id\":\"%08x\",\"name\":\"%s %s\",\"service\":\"svc-%d\",\"duration_ms\":%.3f,\"status\":%d,\"start\":\"2026-12-27T12:%02d:%02d.%03dZ\",\"attributes\":{\"http.method\":\"%s\",\"http.route\":\"%s\",\"http.status_code\":%d,\"net.peer\":\"10.0.%d.%d\",\"db.statement\":\"SELECT * FROM orders WHERE id = %d AND user_id = %d\"}}\n",
      int(rand()*2^31), int(rand()*2^31), int(rand()*2^31), int(rand()*2^31), mv[int(rand()*4)+1], pv[int(rand()*6)+1], int(rand()*12), rand()*900, (rand()<0.95?0:2),
      int(rand()*60), int(rand()*60), int(rand()*1000), mv[int(rand()*4)+1], pv[int(rand()*6)+1], (rand()<0.9?200:500), int(rand()*255), int(rand()*255), int(rand()*1e6), int(rand()*1e5) }' > "$D/traces.jsonl"

systemd-run --user -q --unit=$U -p MemoryMax=$LIMIT -p MemorySwapMax=0 -p LimitNOFILE=1048576 \
  -p StandardOutput=file:$D/log -p StandardError=file:$D/log --working-directory=$D \
  -E CHRONIK_DATA_DIR=$D/data -E CHRONIK_ADVERTISED_ADDR=localhost -E CHRONIK_METRICS_PORT=13991 \
  -E CHRONIK_DEFAULT_PARTITIONS=3 -E RUST_LOG=info "$BIN" start || { echo "FAIL: could not start the service"; exit 1; }
for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && break; sleep 1; done
curl -sf -m 2 localhost:6092/health >/dev/null || { echo "FAIL: server did not start"; tail -5 "$D/log"; exit 1; }
col=columnar.enabled=true
for t in mem-logs mem-traces; do $K/kafka-topics.sh --bootstrap-server $B --create --topic $t --partitions 3 >/dev/null 2>&1; done
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name mem-logs --add-config $col,searchable=true >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name mem-traces --add-config $col >/dev/null 2>&1
sleep 2

cg=$(systemctl --user show -p ControlGroup --value $U); peak=0
# The peak so far, read while the service is alive (its cgroup goes with it).
alive() {
  local p; p=$(cat /sys/fs/cgroup$cg/memory.peak 2>/dev/null) && [ "$((p / 1048576))" -gt $peak ] && peak=$((p / 1048576))
  curl -s -m 2 localhost:13991/metrics 2>/dev/null \
    | sed -nE 's/^chronik_memory_bytes\{part="([a-z_]+)"\} ([0-9.e+]+)/\1 \2/p' \
    | awk -v t="$(date +%T)" -v anon="$(awk '$1 == "anon" {print int($2 / 1048576)}' /sys/fs/cgroup$cg/memory.stat 2>/dev/null)" 'BEGIN {printf "%s anon=%sMB ", t, anon} $2 > 1048576 {printf "%s=%dMB ", $1, $2 / 1048576} END {print ""}' >> "$D/gauges"
  systemctl --user is-active --quiet $U
}
for t in logs traces; do
  KAFKA_HEAP_OPTS=-Xmx512m $K/kafka-producer-perf-test.sh --topic mem-$t --num-records $((N / 2)) --throughput -1 \
    --payload-file "$D/$t.jsonl" --producer-props bootstrap.servers=$B acks=all linger.ms=50 batch.size=1000000 \
    compression.type=zstd > "$D/load-$t" 2>&1 &
done
t0=$(date +%s); died=0
while pgrep -f "bootstrap.servers=$B " >/dev/null; do sleep 2; alive || { died=1; break; }; done
wait 2>/dev/null
echo "  load took $(( $(date +%s) - t0 )) s"

end() { $K/kafka-get-offsets.sh --bootstrap-server $B --topic $1 2>/dev/null | awk -F: '{s += $3} END {print s + 0}'; }
count() { curl -s -m 30 -X POST localhost:6092/_sql -H 'Content-Type: application/json' \
  -d "{\"query\":\"SELECT COUNT(*) AS c FROM $1 WHERE random() < 2\"}" | jq -r '.rows[0].c // "err"'; }
if [ $died = 0 ]; then
  el=$(end mem-logs); et=$(end mem-traces)
  for _ in $(seq 200); do
    alive || { died=1; break; }
    cl=$(count mem_logs); ct=$(count mem_traces)
    [ "$cl" = "$el" ] && [ "$ct" = "$et" ] && break
    sleep 3
  done
  echo "  catch-up done $(( $(date +%s) - t0 )) s after the load began"
fi
alive >/dev/null
echo "  peak memory ${peak} MB of $LIMIT"

if [ $died = 0 ] && alive; then echo "  ok   the broker was not killed"; else
  echo "  FAIL the broker stopped: $(systemctl --user show -p Result,ExecMainStatus $U | tr '\n' ' ')"; fail=1
  echo "  last memory gauges:"; tail -4 "$D/gauges" | sed "s/^/    /"; fi
if [ $died = 0 ]; then
  [ "$el" -ge $((N / 2)) ] && [ "$et" -ge $((N / 2)) ] && echo "  ok   every record acknowledged ($el + $et)" \
    || { echo "  FAIL acknowledged only $el + $et of $N"; fail=1; }
  [ "$cl" = "$el" ] && [ "$ct" = "$et" ] && echo "  ok   every record countable by /_sql" \
    || { echo "  FAIL /_sql counts $cl/$el and $ct/$et"; fail=1; }
fi
sort -t= -k2 -n "$D/gauges" >/dev/null; echo "  highest anon: $(grep -o "anon=[0-9]*" "$D/gauges" | cut -d= -f2 | sort -n | tail -1) MB"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
