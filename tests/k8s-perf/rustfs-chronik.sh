#!/bin/bash
# Set up the RustFS that Chronik tests use as their S3 tier
# (150-chronik-s3-rustfs.yaml: namespace chronik-s3, PERC volumes), create the
# `chronik` bucket and check a put/get round trip.
#
# Credentials: random keys created once into the Secret chronik-s3/rustfs-secret
# (never printed or written to disk). Chronik pods read them from a copy of that
# Secret in their own namespace (see the end of this script).
#
# Usage: rustfs-chronik.sh            (uses `microk8s kubectl` over ssh: KCTL)
# Env:   KCTL — kubectl command (default: ssh to dell-2 and run microk8s kubectl)
set -euo pipefail
KCTL=${KCTL:-"ssh ubuntu@192.168.1.32 sudo microk8s kubectl"}
HERE="$(cd "$(dirname "$0")" && pwd)"
k() { $KCTL "$@"; }

k get namespace chronik-s3 >/dev/null 2>&1 || k create namespace chronik-s3 >/dev/null
if ! k get secret rustfs-secret -n chronik-s3 >/dev/null 2>&1; then
  # Through stdin, so the keys never appear on a command line.
  printf 'RUSTFS_ACCESS_KEY=%s\nRUSTFS_SECRET_KEY=%s\n' "$(openssl rand -hex 12)" "$(openssl rand -hex 24)" \
    | k create secret generic rustfs-secret -n chronik-s3 --from-env-file=/dev/stdin >/dev/null
  echo "created Secret chronik-s3/rustfs-secret"
fi

k apply -f - < "$HERE/150-chronik-s3-rustfs.yaml"
echo "waiting for 3 RustFS pods..."
k rollout status statefulset/rustfs -n chronik-s3 --timeout=300s

# Bucket + round trip, with the keys from the Secret (inside the cluster only).
k delete job chronik-s3-bucket -n chronik-s3 --ignore-not-found >/dev/null
k apply -f - <<'EOF'
apiVersion: batch/v1
kind: Job
metadata:
  name: chronik-s3-bucket
  namespace: chronik-s3
spec:
  backoffLimit: 3
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: bucket
          image: amazon/aws-cli:2.39.6
          imagePullPolicy: IfNotPresent
          env:
            - name: ENDPOINT
              value: http://rustfs-svc.chronik-s3.svc.cluster.local:9000
            - name: AWS_DEFAULT_REGION
              value: us-east-1
            - name: AWS_ACCESS_KEY_ID
              valueFrom: { secretKeyRef: { name: rustfs-secret, key: RUSTFS_ACCESS_KEY } }
            - name: AWS_SECRET_ACCESS_KEY
              valueFrom: { secretKeyRef: { name: rustfs-secret, key: RUSTFS_SECRET_KEY } }
          command: ["sh", "-c"]
          args:
            - |
              set -e
              aws --endpoint-url "$ENDPOINT" s3api head-bucket --bucket chronik 2>/dev/null \
                || aws --endpoint-url "$ENDPOINT" s3api create-bucket --bucket chronik
              head -c 8388608 /dev/urandom > /tmp/probe
              aws --endpoint-url "$ENDPOINT" s3 cp /tmp/probe s3://chronik/_probe/probe --only-show-errors
              aws --endpoint-url "$ENDPOINT" s3 cp s3://chronik/_probe/probe /tmp/back --only-show-errors
              [ "$(md5sum < /tmp/probe)" = "$(md5sum < /tmp/back)" ] && echo "ROUND TRIP OK (8 MiB)"
              aws --endpoint-url "$ENDPOINT" s3api get-object --bucket chronik --key _probe/probe --range bytes=1048576-2097151 /tmp/range >/dev/null
              [ "$(wc -c < /tmp/range)" = 1048576 ] && echo "RANGED GET OK"
              aws --endpoint-url "$ENDPOINT" s3 rm s3://chronik/_probe/probe --only-show-errors
EOF
k wait --for=condition=complete job/chronik-s3-bucket -n chronik-s3 --timeout=180s
k logs job/chronik-s3-bucket -n chronik-s3
echo "S3 endpoint for Chronik: http://rustfs-svc.chronik-s3.svc.cluster.local:9000  bucket: chronik"
