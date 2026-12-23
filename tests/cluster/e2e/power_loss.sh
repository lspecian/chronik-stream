#!/bin/bash
# A power cut loses no acknowledged record, wherever it was on its way from the
# log to the archive.
#
# The WAL is forced to disk before a produce is acknowledged; the indexer then
# writes a sealed segment to the archive and deletes it. Up to v2.23.9 the
# archive's files were not forced to disk before that: a power cut left them
# empty with the WAL segment gone (2026-12-23: 8,475 records on one broker,
# there only because two other replicas had them).
#
# The data directory is an ext4 volume in a file. Its shutdown ioctl drops
# everything not forced to disk, as a power cut does, and it commits its
# journal rarely, so a missing fsync shows. Single node, one searchable and
# columnar topic, small WAL segments, records produced throughout: after some
# segments have been archived and their WAL deleted, the volume is shut down,
# mounted again and the broker started. Three rounds. Pass: every acknowledged
# record is read back, once, by a consumer, /_sql and a search, and no archive
# file is empty.
#
# Usage: power_loss.sh <binary> <label>
# Needs: root without a password (sudo -n), mkfs.ext4, perl, KAFKA_HOME, kcat, jq.
set -u
BIN=${1:?binary under test}; LABEL=${2:?label}
K="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin"
sudo -n true 2>/dev/null || { echo "SKIP: needs sudo without a password"; exit 77; }
command -v mkfs.ext4 >/dev/null || [ -x /usr/sbin/mkfs.ext4 ] || { echo "SKIP: mkfs.ext4 not installed"; exit 77; }
D=$(mktemp -d "${TMPDIR:-/tmp}/power-loss.XXXXXX"); M=$D/mnt; B=localhost:9092; T=power; fail=0; PID=
ok() { echo "  ok   $1"; }
bad() { echo "  FAIL $1"; fail=1; }
unmount() { for _ in $(seq 20); do sudo -n umount "$M" 2>/dev/null && return; mountpoint -q "$M" || return; sleep 0.5; done; sudo -n umount -l "$M"; }
trap '[ -n "$PID" ] && kill -9 "$PID" 2>/dev/null; wait 2>/dev/null; mountpoint -q "$M" && unmount; rm -rf "$D"' EXIT
echo "=== $LABEL ($BIN)"
mkdir -p "$M"; truncate -s 2G "$D/disk"
sudo -n mkfs.ext4 -q -F "$D/disk" || { echo "SKIP: mkfs.ext4 failed"; exit 77; }
# commit=300: the journal is written when something is forced to disk, not every 5 s.
mount_disk() { sudo -n mount -o loop,commit=300 "$D/disk" "$M" && sudo -n chown "$(id -u):$(id -g)" "$M"; }
# EXT4_IOC_SHUTDOWN, EXT4_GOING_FLAGS_NOLOGFLUSH.
cut_power() { sudo -n perl -e 'open(my $d, "<", $ARGV[0]) or die; my $f = pack("L", 2); ioctl($d, 0x8004587d, $f) or die "shutdown: $!"' "$M"; }
mount_disk || { echo "SKIP: cannot mount a loop device"; exit 77; }
start() {
  CHRONIK_DATA_DIR=$M/data CHRONIK_ADVERTISED_ADDR=localhost CHRONIK_METRICS_PORT=13991 CHRONIK_WAL_ROTATION_SIZE=200KB RUST_LOG=info \
    "$BIN" start >> "$D/log" 2>&1 &
  PID=$!
  for _ in $(seq 60); do curl -sf -m 2 localhost:6092/health >/dev/null && return 0; sleep 1; done
  return 1
}
start || { echo "FAIL: server did not start"; tail -3 "$D/log"; exit 1; }
$K/kafka-topics.sh --bootstrap-server $B --create --topic $T --partitions 2 >/dev/null 2>&1
$K/kafka-configs.sh --bootstrap-server $B --alter --entity-type topics --entity-name $T --add-config columnar.enabled=true,searchable=true >/dev/null 2>&1
sleep 2
raw() { find "$M/data" -name '*.segment' 2>/dev/null | wc -l; }
sent=0
for round in 1 2 3; do
  before=$(raw); n=0
  # A record counts once kcat has its acknowledgement (it exits non-zero otherwise).
  for _ in $(seq 100); do
    if seq $sent $((sent + 999)) | awk '{printf "%d\t{\"n\":%d,\"pad\":\"%0300d\"}\n", $1, $1, $1}' | kcat -P -b $B -t $T -K '\t' -X acks=all 2>/dev/null; then sent=$((sent + 1000)); n=$((n + 1)); fi
    [ "$(raw)" -ge $((before + 4)) ] && [ $n -ge 3 ] && break
    sleep 1
  done
  archived=$(($(raw) - before)); sleep 1 # long enough for the archived WAL segments to go
  cut_power || { echo "SKIP: the volume cannot be shut down"; exit 77; }
  kill -9 $PID 2>/dev/null; wait $PID 2>/dev/null; PID=
  unmount; mount_disk || { bad "the volume does not mount again"; break; }
  empty=$(find "$M/data" \( -name '*.segment' -o -name '*.parquet' -o -name '*.tar' -o -name '*.json' \) -size 0 | wc -l)
  start || { bad "round $round: the broker did not start again: $(tail -1 "$D/log" | cut -c1-200)"; break; }
  $K/kafka-console-consumer.sh --bootstrap-server $B --topic $T --from-beginning --timeout-ms 15000 --property print.key=true --property print.value=false 2>/dev/null | sort -n > "$D/read"
  got=$(uniq "$D/read" | wc -l); twice=$(uniq -d "$D/read" | wc -l)
  echo "  ..   round $round: $sent records acknowledged, $archived segments archived since the last cut"
  [ "$archived" -ge 4 ] || bad "round $round: only $archived segments archived: the round proves nothing"
  [ "$empty" = 0 ] && ok "round $round: no empty file" || bad "round $round: $empty empty archive files"
  [ "$got" -ge $sent ] && [ "$twice" = 0 ] && ok "round $round: the consumer read all $sent" || bad "round $round: the consumer read $got of $sent ($twice twice)"
done
for _ in $(seq 60); do
  s=$(curl -s -X POST localhost:6092/_sql -H 'Content-Type: application/json' -d "{\"query\":\"SELECT COUNT(DISTINCT n) AS c FROM $T\"}" | jq -r '.rows[0].c // 0')
  f=$(curl -s -X POST localhost:6092/$T/_search -H 'Content-Type: application/json' -d '{"size":0,"track_total_hits":true,"query":{"match_all":{}}}' | jq -r '.hits.total.value // 0')
  [ "$s" -ge $sent ] && [ "$f" -ge $sent ] && break; sleep 2
done
[ "$s" -ge $sent ] && ok "/_sql counts all $sent" || bad "/_sql counts $s of $sent"
[ "$f" -ge $sent ] && ok "a search counts all $sent" || bad "a search counts $f of $sent"
[ "$(grep -c panicked "$D/log")" = 0 ] || bad "panics"
if [ $fail = 0 ]; then echo "RESULT $LABEL: PASS"; else echo "RESULT $LABEL: FAIL"; exit 1; fi
