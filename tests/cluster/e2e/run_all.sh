#!/bin/bash
# Every end-to-end cluster check, against one binary. One line per check.
#
# Usage: run_all.sh <binary> <label>
# Needs: KAFKA_HOME (a Kafka distribution), kcat and a JDK, passwordless sudo
# (wal_write_failure mounts a tmpfs).
# OLD_BIN=<a v2.23.10 binary> lets sql_null_value also read Parquet written before
# its fix; without it that part is left out.
# Logs go to tests/cluster/data/e2e/<label>/.
# Each check starts and stops the local 3-node cluster (tests/cluster/), so
# nothing else may use it meanwhile.
# E2E_FROM=<check> resumes an interrupted run at that check, skipping the ones
# before it.
set -u
BIN=${1:?binary}; LABEL=${2:?label}
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
E2E="$REPO/tests/cluster/e2e"
export KAFKA_BIN="${KAFKA_HOME:?set KAFKA_HOME to a Kafka distribution}/bin" CHRONIK_BIN=$BIN
OUT="$REPO/tests/cluster/data/e2e/$LABEL"; mkdir -p "$OUT"
cd "$REPO"
failed=0
run() { # name, command...
  local name=$1; shift
  if [ -n "${E2E_FROM:-}" ]; then
    [ "$name" = "$E2E_FROM" ] || return 0
    E2E_FROM=
  fi
  local start=$SECONDS
  "$@" > "$OUT/$name.log" 2>&1; local rc=$?
  ./tests/cluster/stop.sh >/dev/null 2>&1
  # Some checks exit 0 when a prerequisite is missing; a skip is not a pass.
  grep -q 'SKIP:' "$OUT/$name.log" && rc=skip
  [ "$rc" = 0 ] || failed=$((failed + 1))
  printf '%-28s rc=%-4s %4ss  %s\n' "$name" "$rc" "$((SECONDS-start))" \
    "$(sed 's/\x1b\[[0-9;]*m//g' "$OUT/$name.log" | grep -E 'RESULT|== PASS|== FAIL|^PASS|^FAIL|PASS:|FAIL:|SKIP:|WRONG BASELINE' | tail -1 | cut -c1-100)"
}
run divergence_archived env DIVERGE_ARCHIVED=1 ./tests/cluster/local_divergence.sh
run divergence_plain ./tests/cluster/local_divergence.sh
run planted_archive "$E2E/planted_archive.sh" "$BIN" "$LABEL"
run recreate "$E2E/recreate.sh" "$BIN" "$LABEL"
run deleted_topic_archives "$E2E/deleted_topic_archives.sh" "$BIN" "$LABEL"
run reclaim_restart "$E2E/reclaim_restart.sh" "$BIN" "$LABEL"
run leftover_wal_segment "$E2E/leftover_wal_segment.sh" "$BIN" "$LABEL"
run power_loss "$E2E/power_loss.sh" "$BIN" "$LABEL"
run damaged_files "$E2E/damaged_files.sh" "$BIN" "$LABEL"
run rearchived_segment "$E2E/rearchived_segment.sh" "$BIN" "$LABEL"
run single_copy "$E2E/single_copy.sh" "$BIN" "$LABEL"
run straddle "$E2E/straddle.sh" "$BIN" "$LABEL"
run produce_order "$E2E/produce_order.sh" "$BIN" "$LABEL"
run search_after_archive "$E2E/search_after_archive.sh" "$BIN" "$LABEL"
run search_many_segments "$E2E/search_many_segments.sh" "$BIN" "$LABEL"
run search_pagination "$E2E/search_pagination.sh" "$BIN" "$LABEL"
run archive_merge "$E2E/archive_merge.sh" "$BIN" "$LABEL"
run archive_merge_crash "$E2E/archive_merge_crash.sh" "$BIN" "$LABEL"
run archive_merge_tiers "$E2E/archive_merge_tiers.sh" "$BIN" "$LABEL"
run raw_segment_chunks "$E2E/raw_segment_chunks.sh" "$BIN" "$LABEL"
run raw_segment_one_copy "$E2E/raw_segment_one_copy.sh" "$BIN" "$LABEL"
run epoch_without_history "$E2E/epoch_without_history.sh" "$BIN" "$LABEL"
run epoch_trim "$E2E/epoch_trim.sh" "$BIN" "$LABEL"
run replica_missing_history "$E2E/replica_missing_history.sh" "$BIN" "$LABEL"
run acks0_no_response "$E2E/acks0_no_response.sh" "$BIN" "$LABEL"
run compression_codecs "$E2E/compression_codecs.sh" "$BIN" "$LABEL"
run metadata_v0 "$E2E/metadata_v0.sh" "$BIN" "$LABEL"
run wal_write_failure "$E2E/wal_write_failure.sh" "$BIN" "$LABEL"
run wal_write_failure_acks1 env ACKS=1 "$E2E/wal_write_failure.sh" "$BIN" "$LABEL-acks1"
run hot_buffer_limit "$E2E/hot_buffer_limit.sh" "$BIN" "$LABEL"
run ingest_memory_limit "$E2E/ingest_memory_limit.sh" "$BIN" "$LABEL"
run search_coverage "$E2E/search_coverage.sh" "$BIN" "$LABEL"
run search_aggregations "$E2E/search_aggregations.sh" "$BIN" "$LABEL"
run search_sort "$E2E/search_sort.sh" "$BIN" "$LABEL"
run search_sort_recent "$E2E/search_sort_recent.sh" "$BIN" "$LABEL"
run search_timestamp_ms "$E2E/search_timestamp_ms.sh" "$BIN" "$LABEL"
run search_query_dsl "$E2E/search_query_dsl.sh" "$BIN" "$LABEL"
run search_all_json "$E2E/search_all_json.sh" "$BIN" "$LABEL"
run reindex "$E2E/reindex.sh" "$BIN" "$LABEL"
run archive_damage "$E2E/archive_damage.sh" "$BIN" "$LABEL"
run search_coverage_metric "$E2E/search_coverage_metric.sh" "$BIN" "$LABEL"
run search_count_once "$E2E/search_count_once.sh" "$BIN" "$LABEL"
run archive_from_hot "$E2E/archive_from_hot.sh" "$BIN" "$LABEL"
run search_throttle "$E2E/search_throttle.sh" "$BIN" "$LABEL"
run retention "$E2E/retention.sh" "$BIN" "$LABEL"
run retention_cluster "$E2E/retention_cluster.sh" "$BIN" "$LABEL"
run retention_merged "$E2E/retention_merged.sh" "$BIN" "$LABEL"
run segment_metadata_cleanup "$E2E/segment_metadata_cleanup.sh" "$BIN" "$LABEL"
run segment_metadata_truncation "$E2E/segment_metadata_truncation.sh" "$BIN" "$LABEL"
run recreated_topic_restart "$E2E/recreated_topic_restart.sh" "$BIN" "$LABEL"
run storage_stats "$E2E/storage_stats.sh" "$BIN" "$LABEL"
run log_dirs_real_sizes "$E2E/log_dirs_real_sizes.sh" "$BIN" "$LABEL"
run memory_gauges "$E2E/memory_gauges.sh" "$BIN" "$LABEL"
run projected_columns "$E2E/projected_columns.sh" "$BIN" "$LABEL"
run sql_column_types "$E2E/sql_column_types.sh" "$BIN" "$LABEL"
run sql_column_widening "$E2E/sql_column_widening.sh" "$BIN" "$LABEL"
run sql_json_functions "$E2E/sql_json_functions.sh" "$BIN" "$LABEL"
run sql_order_by "$E2E/sql_order_by.sh" "$BIN" "$LABEL"
run columnar_catchup "$E2E/columnar_catchup.sh" "$BIN" "$LABEL"
run vector_catchup "$E2E/vector_catchup.sh" "$BIN" "$LABEL"
run vector_truncation "$E2E/vector_truncation.sh" "$BIN" "$LABEL"
run vector_hot_index "$E2E/vector_hot_index.sh" "$BIN" "$LABEL"
run vector_hot_settings "$E2E/vector_hot_settings.sh" "$BIN" "$LABEL"
run create_race "$E2E/create_race.sh" "$BIN" "$LABEL"
run txn_acl "$E2E/txn_acl.sh" "$BIN" "$LABEL"
run txn_eos "$E2E/txn_eos.sh" "$BIN" "$LABEL"
run txn_aborted_after_archive "$E2E/txn_aborted_after_archive.sh" "$BIN" "$LABEL"
run txn_derived_stores "$E2E/txn_derived_stores.sh" "$BIN" "$LABEL"
run txn_derived_stores_cluster "$E2E/txn_derived_stores_cluster.sh" "$BIN" "$LABEL"
run txn_eos_cluster "$E2E/txn_eos_cluster.sh" "$BIN" "$LABEL"
run idem_producer_failover "$E2E/idem_producer_failover.sh" "$BIN" "$LABEL"
run leader_failover_time "$E2E/leader_failover_time.sh" "$BIN" "$LABEL"
run query_fanout "$E2E/query_fanout.sh" "$BIN" "$LABEL"
run sql_distributed_shapes "$E2E/sql_distributed_shapes.sh" "$BIN" "$LABEL"
run partition_reassignment "$E2E/partition_reassignment.sh" "$BIN" "$LABEL"
run dropped_replica_cleanup "$E2E/dropped_replica_cleanup.sh" "$BIN" "$LABEL"
run query_text_archived "$E2E/query_text_archived.sh" "$BIN" "$LABEL"
run sql_result_cache "$E2E/sql_result_cache.sh" "$BIN" "$LABEL"
run sql_cache_fill_off_request "$E2E/sql_cache_fill_off_request.sh" "$BIN" "$LABEL"
run sql_cache_fill_off_request_few "$E2E/sql_cache_fill_off_request.sh" "$BIN" "$LABEL-few" few
run sql_cache_handoff "$E2E/sql_cache_handoff.sh" "$BIN" "$LABEL"
run query_text_not_logged "$E2E/query_text_not_logged.sh" "$BIN" "$LABEL"
run describe_configs_librdkafka "$E2E/describe_configs_librdkafka.sh" "$BIN" "$LABEL"
run alter_configs_defaults "$E2E/alter_configs_defaults.sh" "$BIN" "$LABEL"
run unknown_topic_configs "$E2E/unknown_topic_configs.sh" "$BIN" "$LABEL"
run wire_schema "$E2E/wire_schema.sh" "$BIN" "$LABEL"
run old_client_groups "$E2E/old_client_groups.sh" "$BIN" "$LABEL"
run sql_time_file_pruning "$E2E/sql_time_file_pruning.sh" "$BIN" "$LABEL"
run sql_handoff_no_gap "$E2E/sql_handoff_no_gap.sh" "$BIN" "$LABEL"
run sql_view_race "$E2E/sql_view_race.sh" "$BIN" "$LABEL"
run sql_offsets_in_order "$E2E/sql_offsets_in_order.sh" "$BIN" "$LABEL"
run sql_query_isolated "$E2E/sql_query_isolated.sh" "$BIN" "$LABEL"
run sql_row_cap_truncated "$E2E/sql_row_cap_truncated.sh" "$BIN" "$LABEL"
run sql_null_value "$E2E/sql_null_value.sh" "$BIN" "$LABEL"
run fetch_null_value "$E2E/fetch_null_value.sh" "$BIN" "$LABEL"
run columnar_merge "$E2E/columnar_merge.sh" "$BIN" "$LABEL"
run columnar_backfill "$E2E/columnar_backfill.sh" "$BIN" "$LABEL"
run columnar_settings "$E2E/columnar_settings.sh" "$BIN" "$LABEL"
run columnar_backfill_bucket "$E2E/columnar_backfill.sh" "$BIN" "$LABEL-bucket" bucket
run sql_bucket_requests "$E2E/sql_bucket_requests.sh" "$BIN" "$LABEL"
run sql_bucket_mixed_files "$E2E/sql_bucket_mixed_files.sh" "$BIN" "$LABEL"
run local_window "$E2E/local_window.sh" "$BIN" "$LABEL"
run s3_roundtrip "$E2E/s3_roundtrip.sh" "$BIN" "$LABEL"
run dr_restore "$E2E/dr_restore.sh" "$BIN" "$LABEL"
run dr_restore_queryable "$E2E/dr_restore_queryable.sh" "$BIN" "$LABEL"
run dr_offsets_not_reused "$E2E/dr_offsets_not_reused.sh" "$BIN" "$LABEL"
run dr_cluster_restore "$E2E/dr_cluster_restore.sh" "$BIN" "$LABEL"
run cluster_shared_bucket "$E2E/cluster_shared_bucket.sh" "$BIN" "$LABEL"
run group_coordination "$E2E/group_coordination.sh" "$BIN" "$LABEL"
run node_removal "$E2E/node_removal.sh" "$BIN" "$LABEL"
run metadata_compaction "$E2E/metadata_compaction.sh" "$BIN" "$LABEL"
run unified_api_routes "$E2E/unified_api_routes.sh" "$BIN" "$LABEL"
run operator_kafka_admin "$E2E/operator_kafka_admin.sh" "$BIN" "$LABEL"
run tls_cluster "$E2E/tls_cluster.sh" "$BIN" "$LABEL"
run regression_replication ./tests/cluster/regression_replication.sh
run follower_catchup ./tests/cluster/follower_catchup.sh
run concurrent_produce_order ./tests/test_concurrent_produce_order.sh
run retry_offset_gaps ./tests/test_retry_offset_gaps.sh
run legacy_format_replication ./tests/test_legacy_format_replication.sh
run preferred_leader_return ./tests/test_preferred_leader_return.sh
run tantivy_index_archive ./tests/test_tantivy_index_archive.sh
echo "failed: $failed"
[ $failed = 0 ]
