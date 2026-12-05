#!/bin/bash
# stress-pipe.sh <acks> <size> <records-per-producer> <producers-per-pod> <label> [pods=3]
# Pipelined produce load against the stress cluster: `kafka-producer-perf-test`
# processes (asynchronous sends, 256 KB batches, linger 10 ms, up to 5 requests
# in flight per connection — how a real high-volume client runs), N per pod,
# one pod per Dell, into a fresh 12-partition RF3 topic. stress-bench.sh's
# chronik-bench waits for every acknowledgement and measures latency-bound
# throughput instead.
#
# Prints the summed rate, MB/s and the worst p99 across producers.
# Env: NS (chronik-stress), CLUSTER (stress), PARTS (12), BATCH (262144), LINGER (10),
#      TPUT (records/s per producer, -1 = unlimited)
. /home/ubuntu/Development/e2e-bins/roll/lib.sh
ACKS=$1; SIZE=$2; N=$3; P=$4; L=$5; PODS=${6:-3}
NS=${NS:-chronik-stress}; CLUSTER=${CLUSTER:-stress}; PARTS=${PARTS:-12}
BATCH=${BATCH:-262144}; LINGER=${LINGER:-10}; TPUT=${TPUT:--1}
BOOT="$CLUSTER-1.$NS.svc.cluster.local:9092,$CLUSTER-2.$NS.svc.cluster.local:9092,$CLUSTER-3.$NS.svc.cluster.local:9092"
T0=$(date -u +%Y-%m-%dT%H:%M:%SZ); TOPIC="pipe-$ACKS-$SIZE-$RANDOM"; J="pp-$(echo "$L" | tr -c 'a-z0-9\n' '-' | cut -c1-24)-$RANDOM"
kafka_run "$NS" "/opt/kafka/bin/kafka-topics.sh --bootstrap-server $BOOT --create --topic $TOPIC --partitions $PARTS --replication-factor 3 >/dev/null 2>&1" >/dev/null
cat <<YAML | ssh -o ConnectTimeout=15 ubuntu@192.168.1.32 "sudo microk8s kubectl apply -f - >/dev/null"
apiVersion: batch/v1
kind: Job
metadata: {name: $J, namespace: $NS}
spec:
  completions: $PODS
  parallelism: $PODS
  completionMode: Indexed
  backoffLimit: 0
  ttlSecondsAfterFinished: 3600
  template:
    metadata: {labels: {job: $J}}
    spec:
      restartPolicy: Never
      topologySpreadConstraints:
        - {maxSkew: 1, topologyKey: kubernetes.io/hostname, whenUnsatisfiable: DoNotSchedule, labelSelector: {matchLabels: {job: $J}}}
      containers:
        - name: pipe
          image: apache/kafka:3.7.0
          imagePullPolicy: Never
          resources: {requests: {cpu: "2", memory: 2Gi}}
          env: [{name: KAFKA_HEAP_OPTS, value: "-Xmx1g"}]
          command: ["bash", "-c"]
          args:
            - |
              for i in \$(seq $P); do
                /opt/kafka/bin/kafka-producer-perf-test.sh --topic $TOPIC --num-records $N --record-size $SIZE --throughput $TPUT \
                  --producer-props bootstrap.servers=$BOOT acks=$ACKS linger.ms=$LINGER batch.size=$BATCH \
                  max.in.flight.requests.per.connection=5 buffer.memory=268435456 2>/dev/null | tail -1 &
              done
              wait
YAML
for _ in $(seq 240); do
  s=$(K get job "$J" -n "$NS" -o jsonpath='{.status.succeeded}/{.status.failed}' 2>/dev/null)
  [ "${s%/*}" = "$PODS" ] && break; [ -n "${s#*/}" ] && [ "${s#*/}" != 0 ] && { echo "job failed: $s"; break; }
  sleep 5
done
lines=$(for p in $(K get pods -n "$NS" -l job="$J" -o name 2>/dev/null); do K logs "$p" -n "$NS" 2>/dev/null; done)
echo "$lines" | awk -v L="$L" -v A="$ACKS" -v S="$SIZE" -v P="$P" -v PODS="$PODS" '
  /records sent/ { n++; rate += $4; mb += substr($6, 2); for (i = 1; i <= NF; i++) if ($(i+2) == "99th,") { if ($i + 0 > p99) p99 = $i + 0 } }
  END { printf "%s acks=%s size=%s producers=%d (%dx%d): %.0f msg/s total (%.0f MB/s), worst p99 %s ms\n", L, A, S, n, PODS, P, rate, mb, p99 }'
refused=0; for b in $CLUSTER-1 $CLUSTER-2 $CLUSTER-3; do r=$(K logs -n "$NS" $b --since-time=$T0 2>/dev/null | grep -c "acks=all refused"); refused=$((refused + r)); done
echo "  acks=all refusals during the run (in-sync set below min.insync): $refused"
shrinks=0; for b in $CLUSTER-1 $CLUSTER-2 $CLUSTER-3; do s=$(K logs -n "$NS" $b --since-time=$T0 2>/dev/null | grep "isr_publisher" | grep -c "in-sync set is now"); shrinks=$((shrinks + s)); done
echo "  in-sync set changes during the run: $shrinks"
# Bytes landed, not only acknowledged: the topic's end offsets against what was sent.
# An acks=0 producer finishes once it has sent; the broker may still be writing what
# it read (up to a connection's in-flight budget), so read until two reads 5 s apart agree.
ends() { kafka_run "$NS" "/opt/kafka/bin/kafka-get-offsets.sh --bootstrap-server $BOOT --topic $TOPIC 2>/dev/null" | awk -F: '{s+=$3} END {print s+0}'; }
landed=$(ends)
for _ in $(seq 24); do sleep 5; again=$(ends); [ "$again" = "$landed" ] && break; landed=$again; done
echo "  records landed (sum of end offsets): $landed of $((N * P * PODS)) sent"
K delete job "$J" -n "$NS" >/dev/null 2>&1
kafka_run "$NS" "/opt/kafka/bin/kafka-topics.sh --bootstrap-server $BOOT --delete --topic $TOPIC >/dev/null 2>&1" >/dev/null
