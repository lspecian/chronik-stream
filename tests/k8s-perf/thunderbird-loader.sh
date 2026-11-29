#!/usr/bin/env bash
# Thunderbird log loader (SV-2a): Loghub-2.0 Thunderbird lines -> JSON -> kcat.
# One awk pass and one kcat producer (the previous version ran ~8 processes per
# line, days for the 16.6M-line file).
# Env: BOOTSTRAP_SERVERS, TOPIC (thunderbird), MAX_LINES (0 = all), LOG_FILE, KCAT.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
LOG_FILE="${LOG_FILE:-${SCRIPT_DIR}/../../datasets/thunderbird/Thunderbird/Thunderbird_full.log}"
BOOTSTRAP="${BOOTSTRAP_SERVERS:-localhost:9092}"
TOPIC="${TOPIC:-thunderbird}"
MAX_LINES="${MAX_LINES:-0}"
KCAT="${KCAT:-$(command -v kcat || command -v kafkacat)}"
[ -f "$LOG_FILE" ] || { echo "ERROR: log file not found: $LOG_FILE"; exit 1; }
[ -n "$KCAT" ] || { echo "ERROR: kcat not installed"; exit 1; }
src() { if [ "$MAX_LINES" -gt 0 ]; then head -n "$MAX_LINES" "$LOG_FILE"; else cat "$LOG_FILE"; fi; }
start=$(date +%s)
# Key = hostname (spreads partitions). Fields as before: label, timestamp,
# date, hostname, time, source, component, message.
src | awk -v errfile=/tmp/tb-loader-errors '
  function esc(s) { gsub(/\\/, "\\\\", s); gsub(/"/, "\\\"", s); gsub(/\t/, "\\t", s); gsub(/\r/, "", s); return s }
  $2 !~ /^[0-9]+$/ { errors++; next }
  {
    rest = ""; for (i = 9; i <= NF; i++) rest = rest (i > 9 ? " " : "") $i
    c = rest; sub(/\[.*$/, "", c); sub(/:.*/, "", c)
    m = rest; sub(/^[^:]*: */, "", m)
    printf "%s\t{\"label\":\"%s\",\"timestamp\":%s,\"date\":\"%s\",\"hostname\":\"%s\",\"time\":\"%s %s %s\",\"source\":\"%s\",\"component\":\"%s\",\"message\":\"%s\"}\n",
      $4, esc($1), $2, esc($3), esc($4), $5, $6, $7, esc($8), esc(c), esc(m)
  }
  END { print errors + 0 > errfile }' \
  | "$KCAT" -P -b "$BOOTSTRAP" -t "$TOPIC" -K $'\t' -X queue.buffering.max.messages=2000000 -X linger.ms=20 -X batch.num.messages=10000
secs=$(( $(date +%s) - start ))
echo "loaded $TOPIC from $LOG_FILE in ${secs}s (parse errors: $(cat /tmp/tb-loader-errors))"
