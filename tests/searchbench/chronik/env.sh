# Shared settings for the Chronik SearchBench adapter (sourced by every verb).
: "${CHRONIK_BIN:?CHRONIK_BIN must point to a chronik-server binary}"
: "${CHRONIK_DATA_DIR:?CHRONIK_DATA_DIR must be set (wiped by ./install)}"
: "${KAFKA_HOME:?KAFKA_HOME must point to a Kafka distribution (topic creation)}"
: "${SEARCHBENCH_LOADER:=searchbench-load}"   # cargo build --release -p chronik-bench --bin searchbench-load
: "${CHRONIK_PARTITIONS:=16}"
: "${CHRONIK_KAFKA_PORT:=9092}"
: "${CHRONIK_API_PORT:=6092}"
: "${CHRONIK_TOPIC:=otel_logs}"
: "${CHRONIK_SEARCH_COVERAGE_INTERVAL_SECS:=5}"  # wait-covered polls it; the server default is 60
: "${CHRONIK_SEARCH_RESULT_CACHE_BYTES:=0}"     # result caches off, as the other adapters run (ES request_cache=false, Quickwit partial_request/predicate caches 0)
: "${CHRONIK_METRICS_PORT:=13092}"
: "${CHRONIK_SEARCH_TIMEOUT_MS:=$(( ${SEARCHBENCH_QUERY_TIMEOUT:-60} * 1000 + 10000 ))}"  # past the driver's cap, so a slow query is the driver's timeout, not a partial answer
: "${CHRONIK_ARCHIVE_MERGE_TARGET_BYTES:=8GB}"   # one archive per partition at 1B (~63M rows, ~5.9 GB each); the 1 GB default leaves ~6
: "${CHRONIK_ARCHIVE_MERGE_INTERVAL_SECS:=60}"  # a pass a minute, so load returns soon after merges settle (server default 900)
: "${CHRONIK_SLICE:=}"   # cgroup to move the node into (needs sudo), e.g. searchbench.slice, so the driver counts its load CPU
RUN_DIR="${CHRONIK_DATA_DIR%/}.run"            # pid, log and loaded-row count; outside the data dir
BOOTSTRAP="localhost:${CHRONIK_KAFKA_PORT}"
API="http://127.0.0.1:${CHRONIK_API_PORT}"
