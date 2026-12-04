#!/bin/bash
# stress-bench.sh <acks> <producers-per-pod> <label> [pods=3] [seconds=30]
# Env: SIZE (256), PARTS (12), IMG (chronik-benchkit:v2.20.9), NS (chronik-stress), CLUSTER (stress)
# chronik-bench as an indexed Job, one pod per Dell, against the ChronikCluster
# (default `stress` in namespace chronik-stress). Prints the summed message rate and the
# worst p99 across pods.
. /home/ubuntu/Development/e2e-bins/roll/lib.sh
ACKS=$1; C=$2; L=$3; PODS=${4:-3}; SECS=${5:-30}
IMG=${IMG:-chronik-benchkit:v2.20.9}; SIZE=${SIZE:-256}; PARTS=${PARTS:-12}; CLUSTER=${CLUSTER:-stress}
NS=${NS:-chronik-stress}; J="cb-$(echo "$L" | tr -c 'a-z0-9\n' '-' | cut -c1-30)-$RANDOM"
TOPIC="bench-$ACKS-$RANDOM"
BOOT="$CLUSTER-1.$NS.svc.cluster.local:9092,$CLUSTER-2.$NS.svc.cluster.local:9092,$CLUSTER-3.$NS.svc.cluster.local:9092"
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
        - name: bench
          image: $IMG
          imagePullPolicy: Never
          command: ["chronik-bench"]
          args: ["-b", "$BOOT", "-t", "$TOPIC", "-c", "$C", "-s", "$SIZE", "-d", "${SECS}s", "-p", "$PARTS", "--acks", "$ACKS", "-m", "produce"]
          resources: {requests: {cpu: "2"}}
YAML
for _ in $(seq 120); do
  s=$(K get job "$J" -n $NS -o jsonpath='{.status.succeeded}/{.status.failed}' 2>/dev/null)
  [ "${s%/*}" = "$PODS" ] && break; [ -n "${s#*/}" ] && [ "${s#*/}" != 0 ] && { echo "job failed: $s"; p=$(K get pods -n $NS -l job="$J" -o name | head -1); K logs "$p" -n $NS 2>&1 | tail -8; K describe "$p" -n $NS 2>&1 | grep -iE "reason|message|error" | head -5; break; }
  sleep 5
done
rate=0; worst=0
for p in $(K get pods -n $NS -l job="$J" -o name 2>/dev/null); do
  out=$(K logs "$p" -n $NS 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g')
  r=$(sed -n 's/.*Message rate: *\([0-9,]*\) msg\/s.*/\1/p' <<<"$out" | tail -1 | tr -d ',')
  q=$(sed -n 's/.*p99: .*(\ *\([0-9.]*\) ms).*/\1/p' <<<"$out" | tail -1)
  rate=$((rate + ${r:-0})); worst=$(awk -v a="$worst" -v b="${q:-0}" 'BEGIN{print (b>a)?b:a}')
done
echo "$L acks=$ACKS size=$SIZE parts=$PARTS pods=$PODS x $C producers: $rate msg/s total ($(awk -v r=$rate -v s=$SIZE "BEGIN{printf \"%.0f\", r*s/1048576}") MB/s), worst p99 ${worst} ms"
K delete job "$J" -n $NS >/dev/null 2>&1
kafka_run "$NS" "/opt/kafka/bin/kafka-topics.sh --bootstrap-server $BOOT --delete --topic $TOPIC >/dev/null 2>&1" >/dev/null
