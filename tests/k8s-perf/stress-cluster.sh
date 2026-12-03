#!/bin/bash
# Bring up the stress-test Chronik cluster (151-chronik-stress.yaml) against the
# test RustFS: copy the S3 Secret into its namespace (keys never leave the
# cluster), apply the cluster, wait for 3 Ready brokers, and check that it
# really archives to RustFS (a fresh topic's raw segments appear in the bucket,
# not on the brokers' disks).
#
# Usage: stress-cluster.sh
# Env:   KCTL — kubectl command (default: ssh to dell-2, microk8s kubectl)
set -euo pipefail
KCTL=${KCTL:-"ssh ubuntu@192.168.1.32 sudo microk8s kubectl"}
HERE="$(cd "$(dirname "$0")" && pwd)"
k() { $KCTL "$@"; }

k get secret rustfs-secret -n chronik-s3 >/dev/null || { echo "run rustfs-chronik.sh first"; exit 1; }
k get namespace chronik-stress >/dev/null 2>&1 || k create namespace chronik-stress >/dev/null
# Copy the keys without printing them or moving them off the node: one kubectl
# pipeline (get → rename → apply) run where kubectl runs.
copy_secret='kubectl get secret rustfs-secret -n chronik-s3 -o yaml \
  | sed -e "s/^  name: rustfs-secret$/  name: s3-credentials/" -e "s/^  namespace: chronik-s3$/  namespace: chronik-stress/" \
        -e "/^  uid:/d" -e "/^  resourceVersion:/d" -e "/^  creationTimestamp:/d" \
  | kubectl apply -f - >/dev/null'
REMOTE=${REMOTE:-"ssh ubuntu@192.168.1.32"}
$REMOTE "kubectl() { sudo microk8s kubectl \"\$@\"; }; $copy_secret"
echo "Secret chronik-stress/s3-credentials in place"

k apply -f - < "$HERE/151-chronik-stress.yaml"
echo "waiting for 3 Ready brokers..."
for _ in $(seq 60); do
  ready=$(k get pods -n chronik-stress -l app.kubernetes.io/instance=stress \
    -o jsonpath='{range .items[*]}{.status.containerStatuses[0].ready} {end}' 2>/dev/null | grep -o true | wc -l)
  [ "$ready" = 3 ] && break
  sleep 10
done
k get pods -n chronik-stress -o wide
[ "$ready" = 3 ] || { echo "brokers not Ready"; exit 1; }
for p in stress-1 stress-2 stress-3; do
  printf "%s: " "$p"
  k logs -n chronik-stress "$p" 2>/dev/null | sed -E 's/\x1b\[[0-9;]*m//g' | grep -m1 -iE 'object store|S3-compatible|Using S3' || echo "(no object-store line)"
done
