#!/bin/bash
# perf_ab_single.sh <old-bin> <new-bin> [rounds]: single-node chronik-bench (ACKS, default 0),
# same command as perf_matrix.sh, alternating which binary goes first each round.
set -u
OLD=$1; NEW=$2; ROUNDS=${3:-3}
R="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"; BENCH=$R/target/release/chronik-bench; D=$R/tests/cluster/data/perf-ab
cd "$R"; mkdir -p "$R/tests/cluster/logs"
one() { # $1=bin $2=acks
  rm -rf "$D"; mkdir -p "$D"
  CHRONIK_UNIFIED_API_PORT=6492 CHRONIK_ADVERTISED_ADDR=localhost RUST_LOG=warn "$1" start --data-dir "$D" > "$R/tests/cluster/logs/perf-ab.log" 2>&1 &
  local pid=$!
  for _ in $(seq 60); do (exec 3<>/dev/tcp/127.0.0.1/9092) 2>/dev/null && break; sleep 1; done
  sleep 6
  "$BENCH" -b localhost:9092 -t "ab-$RANDOM" -c 1024 -s 256 -d 30s -p 3 --acks "$2" -m produce 2>&1 \
    | sed -n 's/.*Message rate: *\([0-9,]*\) msg\/s.*/\1/p' | tail -1 | tr -d ','
  kill -9 $pid 2>/dev/null; wait $pid 2>/dev/null; sleep 2
}
for r in $(seq "$ROUNDS"); do
  if [ $((r % 2)) = 1 ]; then order="old new"; else order="new old"; fi
  for w in $order; do
    b=$OLD; [ $w = new ] && b=$NEW
    echo "round $r $w acks=${ACKS:-0} $(one "$b" "${ACKS:-0}")"
  done
done
