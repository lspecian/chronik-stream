#!/usr/bin/env bash
# Chronik on SearchBench: copy (or symlink) this directory into a searchbench
# checkout as chronik/ and run it like any other engine. See README.md.
export ENGINE_NAME="Chronik"
export ENGINE_TAGS='["Rust","Chronik","Tantivy","Kafka"]'
export SEARCHBENCH_QUERIES="${SEARCHBENCH_QUERIES:-queries.dsl}"
exec ../lib/benchmark.sh "$@"
