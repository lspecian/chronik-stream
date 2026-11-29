#!/bin/bash
# Kafka-native produce benchmark with the clients inside the cluster:
# chronik-bench as an indexed Job, one pod per node, against a ChronikCluster.
# Sums the pods' message rates and reports the worst p99.
#
# Usage: run-chronik-bench-job.sh <image> <namespace> <cluster> <acks> <producers-per-pod> [pods=3] [seconds=30]
#   <image> must contain /usr/local/bin/chronik-bench (and its libsasl2, libssl,
#   zlib runtime libraries).
# Env: KUBECTL (default "kubectl"), SIZE (message bytes, 256), PARTITIONS (3).
set -u
IMG=$1; NS=$2; CLUSTER=$3; ACKS=$4; C=$5; PODS=${6:-3}; SECS=${7:-30}
KUBECTL=${KUBECTL:-kubectl}
J="chronik-bench-$ACKS-$C-$RANDOM"; TOPIC="bench-$ACKS-$RANDOM"
BOOT=$(for i in $(seq 1 3); do printf '%s-%d.%s.svc.cluster.local:9092,' "$CLUSTER" "$i" "$NS"; done); BOOT=${BOOT%,}
cat <<YAML | $KUBECTL apply -f - >/dev/null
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
        - name: bench
          image: $IMG
          imagePullPolicy: IfNotPresent
          command: ["chronik-bench"]
          args: ["-b", "$BOOT", "-t", "$TOPIC", "-c", "$C", "-s", "${SIZE:-256}", "-d", "${SECS}s", "-p", "${PARTITIONS:-3}", "--acks", "$ACKS", "-m", "produce"]
          resources: {requests: {cpu: "2"}}
YAML
for _ in $(seq 120); do
  s=$($KUBECTL get job "$J" -n "$NS" -o jsonpath='{.status.succeeded}/{.status.failed}' 2>/dev/null)
  [ "${s%/*}" = "$PODS" ] && break
  if [ -n "${s#*/}" ] && [ "${s#*/}" != 0 ]; then echo "job failed: $s"; $KUBECTL logs -n "$NS" -l job="$J" --tail=5; break; fi
  sleep 5
done
rate=0; worst=0
for p in $($KUBECTL get pods -n "$NS" -l job="$J" -o name); do
  out=$($KUBECTL logs "$p" -n "$NS" | sed 's/\x1b\[[0-9;]*m//g')
  r=$(sed -n 's/.*Message rate: *\([0-9,]*\) msg\/s.*/\1/p' <<<"$out" | tail -1 | tr -d ',')
  q=$(sed -n 's/.*p99: .*(\ *\([0-9.]*\) ms).*/\1/p' <<<"$out" | tail -1)
  rate=$((rate + ${r:-0})); worst=$(awk -v a="$worst" -v b="${q:-0}" 'BEGIN{print (b>a)?b:a}')
done
echo "acks=$ACKS pods=$PODS x $C producers: $rate msg/s total, worst p99 ${worst} ms"
$KUBECTL delete job "$J" -n "$NS" >/dev/null 2>&1
