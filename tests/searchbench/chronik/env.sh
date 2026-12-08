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
RUN_DIR="${CHRONIK_DATA_DIR%/}.run"            # pid, log and loaded-row count; outside the data dir
BOOTSTRAP="localhost:${CHRONIK_KAFKA_PORT}"
API="http://127.0.0.1:${CHRONIK_API_PORT}"
