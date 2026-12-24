//! Columnar storage configuration.
//!
//! What a topic's Parquet files are written with: its `columnar.*` configs
//! over the defaults ([`ColumnarConfig::for_topic`]). Flushes, early writes,
//! catch-up, merges and backfills all write with it.

use anyhow::{anyhow, Result};
use chronik_common::metadata::column_list;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Columnar storage configuration for a topic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnarConfig {
    /// Whether columnar storage is enabled for this topic.
    pub enabled: bool,


    /// Compression codec.
    pub compression: CompressionCodec,

    /// Compression level (1-22 for zstd).
    pub compression_level: u8,

    /// Number of rows per row group.
    pub row_group_size: usize,

    /// Page size in bytes.
    pub page_size: usize,

    /// Enable bloom filters.
    pub bloom_filter_enabled: bool,

    /// Columns written with a bloom filter (about 13 bits a row): ID-like
    /// columns looked up by `=` or `IN`, which row-group min/max cannot
    /// prune. None by default: `_offset` and `_timestamp` are in order,
    /// so their statistics already decide.
    pub bloom_filter_columns: Vec<String>,

    /// Enable dictionary encoding.
    pub dictionary_enabled: bool,

    /// When not empty, only these columns are dictionary-encoded.
    pub dictionary_columns: Vec<String>,

    /// Statistics collection level.
    pub statistics: StatisticsLevel,

    /// Time-based partitioning strategy.
    pub partitioning: PartitioningStrategy,
}

impl Default for ColumnarConfig {
    fn default() -> Self {
        Self {
            enabled: false,

            compression: CompressionCodec::Zstd,
            compression_level: 3,
            row_group_size: 65_536,
            page_size: 1_048_576, // 1MB
            bloom_filter_enabled: true,
            bloom_filter_columns: Vec::new(),
            dictionary_enabled: true,
            dictionary_columns: Vec::new(),
            statistics: StatisticsLevel::Full,
            partitioning: PartitioningStrategy::Hourly,
        }
    }
}

impl ColumnarConfig {
    /// The settings a topic's Parquet files are written with: its
    /// `columnar.*` configs over the defaults. Values are checked when they
    /// are set (`check_topic_config_value` in chronik-common); one that does
    /// not parse here was stored before that check and leaves its default.
    ///
    /// Up to v2.23.10 the indexer read only the codec, the row group size
    /// and the partitioning: the level, page size, dictionary, statistics
    /// and bloom filter settings were stored, listed, and ignored (#271).
    pub fn for_topic(config: &HashMap<String, String>) -> Self {
        let mut result = Self::default();
        let get = |name: &str| config.get(name).map(|value| value.trim());
        let flag = |name: &str, into: &mut bool| {
            match get(name) {
                Some("true") => *into = true,
                Some("false") => *into = false,
                _ => {}
            }
        };
        fn parsed<T: std::str::FromStr>(value: Option<&str>, into: &mut T) {
            if let Some(Ok(value)) = value.map(str::parse) {
                *into = value;
            }
        }

        flag("columnar.enabled", &mut result.enabled);

        parsed(get("columnar.compression"), &mut result.compression);
        if let Some(Ok(level @ 1..=22)) = get("columnar.compression.level").map(str::parse::<u8>) {
            result.compression_level = level;
        }
        if let Some(Ok(rows @ 1..)) = get("columnar.row_group_size").map(str::parse::<usize>) {
            result.row_group_size = rows;
        }
        if let Some(Ok(bytes @ 1024..)) = get("columnar.page_size").map(str::parse::<usize>) {
            result.page_size = bytes;
        }
        flag("columnar.bloom_filter", &mut result.bloom_filter_enabled);
        if let Some(columns) = get("columnar.bloom_filter.columns") {
            result.bloom_filter_columns = column_list(columns);
        }
        flag("columnar.dictionary", &mut result.dictionary_enabled);
        if let Some(columns) = get("columnar.dictionary.columns") {
            result.dictionary_columns = column_list(columns);
        }
        parsed(get("columnar.statistics"), &mut result.statistics);
        parsed(get("columnar.partitioning"), &mut result.partitioning);
        result
    }
}

/// Compression codec for columnar files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CompressionCodec {
    None,
    Snappy,
    Gzip,
    Lz4,
    #[default]
    Zstd,
}

impl std::str::FromStr for CompressionCodec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "none" => Ok(Self::None),
            "snappy" => Ok(Self::Snappy),
            "gzip" => Ok(Self::Gzip),
            "lz4" => Ok(Self::Lz4),
            "zstd" => Ok(Self::Zstd),
            _ => Err(anyhow!("Invalid compression: {}. Valid: none, snappy, gzip, lz4, zstd", s)),
        }
    }
}

impl std::fmt::Display for CompressionCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::Snappy => write!(f, "snappy"),
            Self::Gzip => write!(f, "gzip"),
            Self::Lz4 => write!(f, "lz4"),
            Self::Zstd => write!(f, "zstd"),
        }
    }
}

/// Statistics collection level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatisticsLevel {
    /// No statistics.
    None,
    /// Statistics per chunk/page.
    Chunk,
    /// Full statistics including column-level.
    #[default]
    Full,
}

impl std::str::FromStr for StatisticsLevel {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "none" => Ok(Self::None),
            "chunk" => Ok(Self::Chunk),
            "full" => Ok(Self::Full),
            _ => Err(anyhow!("Invalid statistics level: {}. Valid: none, chunk, full", s)),
        }
    }
}

/// Time-based partitioning strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PartitioningStrategy {
    /// No time-based partitioning.
    #[default]
    None,
    /// Partition by hour.
    Hourly,
    /// Partition by day.
    Daily,
}

impl std::str::FromStr for PartitioningStrategy {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "none" => Ok(Self::None),
            "hourly" => Ok(Self::Hourly),
            "daily" => Ok(Self::Daily),
            _ => Err(anyhow!("Invalid partitioning: {}. Valid: none, hourly, daily", s)),
        }
    }
}

impl std::fmt::Display for PartitioningStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::Hourly => write!(f, "hourly"),
            Self::Daily => write!(f, "daily"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topic(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    /// The defaults are what a topic with no `columnar.*` setting is
    /// written with.
    #[test]
    fn a_topic_without_settings_gets_the_defaults() {
        let config = ColumnarConfig::for_topic(&HashMap::new());
        assert!(!config.enabled);

        assert_eq!(config.compression, CompressionCodec::Zstd);
        assert_eq!(config.compression_level, 3);
        assert_eq!(config.row_group_size, 65_536);
        assert_eq!(config.page_size, 1_048_576);
        assert_eq!(config.partitioning, PartitioningStrategy::Hourly);
        assert_eq!(config.statistics, StatisticsLevel::Full);
        assert!(config.dictionary_enabled && config.dictionary_columns.is_empty());
        assert!(config.bloom_filter_enabled && config.bloom_filter_columns.is_empty());
    }

    /// Every writer setting a topic can be given reaches the config (#271:
    /// all but three were stored and ignored).
    #[test]
    fn every_setting_of_a_topic_is_read() {
        let config = ColumnarConfig::for_topic(&topic(&[
            ("columnar.enabled", "true"),
            ("columnar.compression", "snappy"),
            ("columnar.compression.level", "19"),
            ("columnar.row_group_size", "50000"),
            ("columnar.page_size", "65536"),
            ("columnar.bloom_filter", "false"),
            ("columnar.bloom_filter.columns", "trace_id; span_id,key"),
            ("columnar.dictionary", "false"),
            ("columnar.dictionary.columns", "service"),
            ("columnar.statistics", "chunk"),
            ("columnar.partitioning", "daily"),
        ]));
        assert!(config.enabled);
        assert_eq!(config.compression, CompressionCodec::Snappy);
        assert_eq!(config.compression_level, 19);
        assert_eq!(config.row_group_size, 50_000);
        assert_eq!(config.page_size, 65_536);
        assert!(!config.bloom_filter_enabled);
        assert_eq!(config.bloom_filter_columns, vec!["trace_id", "span_id", "key"]);
        assert!(!config.dictionary_enabled);
        assert_eq!(config.dictionary_columns, vec!["service"]);
        assert_eq!(config.statistics, StatisticsLevel::Chunk);
        assert_eq!(config.partitioning, PartitioningStrategy::Daily);
    }

    /// The values a topic may be given (`check_topic_config_value`) are the
    /// ones read here, and a value it refuses changes nothing.
    #[test]
    fn the_values_accepted_are_the_values_read() {
        use chronik_common::metadata::check_topic_config_value as check;
        let defaults = format!("{:?}", ColumnarConfig::default());
        for (name, good, bad) in [
            ("columnar.enabled", vec!["true"], vec!["yes", "1", ""]),
            ("columnar.format", vec![], vec!["arrow", "csv"]),
            ("columnar.compression", vec!["none", "snappy", "gzip", "lz4"], vec!["bzip2", ""]),
            ("columnar.compression.level", vec!["1", "9", "22"], vec!["0", "23", "-1", "high"]),
            ("columnar.row_group_size", vec!["1000", "1000000"], vec!["0", "-5", "many"]),
            ("columnar.page_size", vec!["1024", "65536"], vec!["0", "1023", "big"]),
            ("columnar.bloom_filter", vec!["false"], vec!["off"]),
            ("columnar.bloom_filter.columns", vec!["trace_id", "a;b", "a, b"], vec!["", " ; ,"]),
            ("columnar.dictionary", vec!["false"], vec!["no"]),
            ("columnar.dictionary.columns", vec!["service"], vec![""]),
            ("columnar.statistics", vec!["none", "chunk"], vec!["page", ""]),
            ("columnar.partitioning", vec!["none", "daily"], vec!["weekly"]),
        ] {
            for value in good {
                assert!(check(name, value).is_ok(), "{name}={value} is refused");
                let read = format!("{:?}", ColumnarConfig::for_topic(&topic(&[(name, value)])));
                assert_ne!(read, defaults, "{name}={value} is accepted and changes nothing");
            }
            for value in bad {
                assert!(check(name, value).is_err(), "{name}={value:?} is accepted");
                let read = format!("{:?}", ColumnarConfig::for_topic(&topic(&[(name, value)])));
                assert_eq!(read, defaults, "{name}={value:?} is refused and still read");
            }
        }
        assert!(check("columnar.format", "parquet").is_ok());
    }

    #[test]
    fn test_compression_parsing() {
        assert_eq!("zstd".parse::<CompressionCodec>().unwrap(), CompressionCodec::Zstd);
        assert_eq!("snappy".parse::<CompressionCodec>().unwrap(), CompressionCodec::Snappy);
        assert_eq!("none".parse::<CompressionCodec>().unwrap(), CompressionCodec::None);
    }

    #[test]
    fn test_partitioning_parsing() {
        assert_eq!("none".parse::<PartitioningStrategy>().unwrap(), PartitioningStrategy::None);
        assert_eq!("hourly".parse::<PartitioningStrategy>().unwrap(), PartitioningStrategy::Hourly);
        assert_eq!("daily".parse::<PartitioningStrategy>().unwrap(), PartitioningStrategy::Daily);
    }
}
