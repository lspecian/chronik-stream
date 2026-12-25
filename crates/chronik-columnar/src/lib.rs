//! Chronik Columnar Storage
//!
//! This crate provides optional per-topic columnar storage using Apache Arrow and Parquet,
//! enabling SQL queries via DataFusion and high-performance analytics.
//!
//! ## Features
//!
//! - **Per-topic opt-in**: Enable columnar storage via topic configuration
//! - **Arrow/Parquet format**: Industry-standard columnar format
//! - **SQL queries**: Full SQL support via DataFusion
//! - **Predicate pushdown**: Efficient filtering at storage level
//! - **Arrow Flight**: High-performance streaming (optional feature)
//!
//! ## Topic Configuration
//!
//! Enable columnar storage for a topic:
//!
//! ```bash
//! kafka-topics.sh --create --topic orders \
//!   --config columnar.enabled=true \
//!   --config columnar.format=parquet \
//!   --config columnar.compression=zstd
//! ```
//!
//! ## Architecture
//!
//! Columnar processing happens in the background WalIndexer pipeline,
//! NOT during produce. This ensures zero impact on produce performance.
//!
//! ```text
//! Producer → WAL (fsync) → Response
//!                │
//!                ▼ (background, async)
//!           WalIndexer → Parquet files → Object Store
//! ```

pub mod config;
pub mod schema;
pub mod converter;
pub mod writer;
pub mod reader;
pub mod query_engine;
pub mod udfs;
pub mod topic_query;
pub mod vector_index;
pub mod vector_cache;
mod vector_cuts;
pub mod hot_buffer;
pub mod live_parquet;
mod derived;
mod topk_keys_first;
pub mod hot_cold_view;
pub mod hot_vector_index;
pub mod hot_vector_batcher;
pub mod json_schema;
pub mod projection;
pub mod merge;
pub mod partial_agg;

// Re-exports
pub use config::{ColumnarConfig, CompressionCodec, PartitioningStrategy};
pub use schema::{kafka_message_schema, with_nullable_value, KafkaSchemaBuilder};
pub use writer::ParquetSegmentWriter;
pub use reader::ParquetSegmentReader;
pub use query_engine::{ColumnarQueryEngine, QueryEngineConfig, QueryResult};
pub use topic_query::{TopicQueryService, QueryFilters, SegmentIndexProvider};
pub use vector_index::{
    VectorIndexManager, VectorIndexConfig, HnswIndexConfig, DistanceMetric,
    VectorEntry, EmbeddingPipeline, ProcessingStats, TopicIndexStats, PartitionIndexStats,
    VectorSearchService, VectorSearchResult, VectorSearchFilters,
    ScalarQuantizer,
};
pub use vector_cache::QueryEmbeddingCache;
pub use hot_buffer::{HotDataBuffer, CommittedBatches, EarlyFlush, HotBufferConfig, WalBatchDecoder, WalRow, LiveHotTableProvider, PartitionOwnership, PartitionedMemTable, TopicHotSnapshot};
pub use hot_cold_view::HotColdView;
pub use live_parquet::{
    bounded_read, timestamp_bounds_ms, BoundedRead, LiveParquetTableProvider, LogStartSource, ParquetFile, ParquetPathSource, StaticParquetPaths,
    DEFAULT_PARQUET_REFRESH_MS,
};
pub use json_schema::InferredJsonSchema;

// v2.2.22: Re-export datafusion for unified API
pub use datafusion;
