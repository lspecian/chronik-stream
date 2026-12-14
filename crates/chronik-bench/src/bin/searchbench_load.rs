//! Load the SearchBench OTel-logs corpus (`part_*.parquet`) into a Kafka topic.
//!
//! SearchBench (github.com/quickwit-oss/searchbench) ships Python loaders; this
//! one reads the same Parquet files and produces one JSON record per log row
//! with the fields its queries use:
//!
//! ```json
//! {"Timestamp":1758585600123,"ServiceName":"cart","SeverityText":"INFO",
//!  "SeverityNumber":9,"ScopeName":"cart.cartstore","Body":"..."}
//! ```
//!
//! `Timestamp` is epoch milliseconds (also the Kafka record timestamp), as the
//! Elasticsearch adapter stores it. `--limit` loads only the first rows of the
//! files, which is how the smoke scales (100M of the 1B part) are made.
//! Row groups are read on `--threads` threads; a record counts as loaded only
//! once the broker acknowledged it, and the run fails if any was refused.

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use arrow::array::{Array, Int64Array, RecordBatch, StringArray};
use arrow::compute::cast;
use arrow::datatypes::{DataType, TimeUnit};
use clap::Parser;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use rdkafka::config::ClientConfig;
use rdkafka::error::{KafkaError, RDKafkaErrorCode};
use rdkafka::message::DeliveryResult;
use rdkafka::producer::{BaseRecord, Producer, ProducerContext, ThreadedProducer};
use rdkafka::ClientContext;
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(about = "Load SearchBench part_*.parquet files into a Kafka topic")]
struct Args {
    /// Kafka bootstrap servers.
    #[arg(long, default_value = "localhost:9092")]
    bootstrap: String,
    /// Topic to produce to (create it first: partitions, searchable=true).
    #[arg(long, default_value = "otel_logs")]
    topic: String,
    /// Load at most this many rows (first rows of the files, in order).
    #[arg(long)]
    limit: Option<u64>,
    /// Reader threads (row groups are spread over them).
    #[arg(long, default_value_t = 8)]
    threads: usize,
    /// Rows per Arrow batch.
    #[arg(long, default_value_t = 8192)]
    batch_rows: usize,
    /// Producer compression.
    #[arg(long, default_value = "lz4")]
    compression: String,
    /// Producer acks.
    #[arg(long, default_value = "1")]
    acks: String,
    /// Parquet files, loaded in the order given.
    #[arg(required = true)]
    files: Vec<PathBuf>,
}

/// The columns the queries use, by Parquet name (lowercase) and record name.
const COLUMNS: [(&str, &str); 6] = [
    ("timestamp", "Timestamp"),
    ("servicename", "ServiceName"),
    ("severitytext", "SeverityText"),
    ("severitynumber", "SeverityNumber"),
    ("scopename", "ScopeName"),
    ("body", "Body"),
];

#[derive(Serialize)]
struct LogRecord<'a> {
    #[serde(rename = "Timestamp", skip_serializing_if = "Option::is_none")]
    timestamp: Option<i64>,
    #[serde(rename = "ServiceName", skip_serializing_if = "Option::is_none")]
    service_name: Option<&'a str>,
    #[serde(rename = "SeverityText", skip_serializing_if = "Option::is_none")]
    severity_text: Option<&'a str>,
    #[serde(rename = "SeverityNumber", skip_serializing_if = "Option::is_none")]
    severity_number: Option<i64>,
    #[serde(rename = "ScopeName", skip_serializing_if = "Option::is_none")]
    scope_name: Option<&'a str>,
    #[serde(rename = "Body", skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
}

#[derive(Default)]
struct Counters {
    sent: AtomicU64,
    acked: AtomicU64,
    failed: AtomicU64,
    bytes: AtomicU64,
}

struct DeliveryCounter(Arc<Counters>);

impl ClientContext for DeliveryCounter {}

impl ProducerContext for DeliveryCounter {
    type DeliveryOpaque = ();

    fn delivery(&self, result: &DeliveryResult<'_>, _: Self::DeliveryOpaque) {
        match result {
            Ok(_) => self.0.acked.fetch_add(1, Ordering::Relaxed),
            Err((e, _)) => {
                if self.0.failed.fetch_add(1, Ordering::Relaxed) < 5 {
                    eprintln!("delivery failed: {e}");
                }
                0
            }
        };
    }
}

/// One unit of reading: a row group of a file, possibly cut short by `--limit`.
#[derive(Clone)]
struct Work {
    file: PathBuf,
    row_group: usize,
    rows: u64,
}

fn plan(files: &[PathBuf], limit: Option<u64>) -> Result<Vec<Work>> {
    let mut work = Vec::new();
    let mut remaining = limit.unwrap_or(u64::MAX);
    'files: for path in files {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
        for (i, rg) in builder.metadata().row_groups().iter().enumerate() {
            if remaining == 0 {
                break 'files;
            }
            let rows = (rg.num_rows() as u64).min(remaining);
            remaining -= rows;
            work.push(Work { file: path.clone(), row_group: i, rows });
        }
    }
    Ok(work)
}

fn string_column(batch: &RecordBatch, name: &str) -> Result<Option<StringArray>> {
    let Some(col) = batch.column_by_name(name) else { return Ok(None) };
    let col = cast(col, &DataType::Utf8)?;
    Ok(Some(col.as_any().downcast_ref::<StringArray>().unwrap().clone()))
}

fn int_column(batch: &RecordBatch, name: &str) -> Result<Option<Int64Array>> {
    let Some(col) = batch.column_by_name(name) else { return Ok(None) };
    let col = match col.data_type() {
        DataType::Timestamp(_, _) => {
            let ms = cast(col, &DataType::Timestamp(TimeUnit::Millisecond, None))?;
            cast(&ms, &DataType::Int64)?
        }
        _ => cast(col, &DataType::Int64)?,
    };
    Ok(Some(col.as_any().downcast_ref::<Int64Array>().unwrap().clone()))
}

fn opt_str(a: &Option<StringArray>, i: usize) -> Option<&str> {
    a.as_ref().filter(|a| a.is_valid(i)).map(|a| a.value(i))
}

fn opt_i64(a: &Option<Int64Array>, i: usize) -> Option<i64> {
    a.as_ref().filter(|a| a.is_valid(i)).map(|a| a.value(i))
}

fn send(
    producer: &ThreadedProducer<DeliveryCounter>,
    topic: &str,
    payload: &[u8],
    timestamp: Option<i64>,
) -> Result<()> {
    loop {
        let mut record = BaseRecord::<(), [u8]>::to(topic).payload(payload);
        if let Some(ts) = timestamp {
            record = record.timestamp(ts);
        }
        match producer.send(record) {
            Ok(()) => return Ok(()),
            Err((KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull), _)) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err((e, _)) => bail!("produce: {e}"),
        }
    }
}

fn load(
    work: &Work,
    args: &Args,
    producer: &ThreadedProducer<DeliveryCounter>,
    counters: &Counters,
) -> Result<()> {
    let file = File::open(&work.file)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let schema = builder.parquet_schema();
    let wanted: Vec<usize> = (0..schema.num_columns())
        .filter(|&i| {
            let name = schema.column(i).name().to_ascii_lowercase();
            COLUMNS.iter().any(|(c, _)| *c == name)
        })
        .collect();
    let mask = ProjectionMask::leaves(schema, wanted);
    let reader = builder
        .with_projection(mask)
        .with_row_groups(vec![work.row_group])
        .with_batch_size(args.batch_rows)
        .build()?;

    let mut left = work.rows;
    let mut buf = Vec::with_capacity(1024);
    for batch in reader {
        if left == 0 {
            break;
        }
        let batch = batch?;
        // Column names in the files are lowercase; match case-insensitively.
        let lower = |n: &str| {
            batch
                .schema()
                .fields()
                .iter()
                .find(|f| f.name().eq_ignore_ascii_case(n))
                .map(|f| f.name().clone())
                .unwrap_or_default()
        };
        let ts = int_column(&batch, &lower("timestamp"))?;
        let service = string_column(&batch, &lower("servicename"))?;
        let sev_text = string_column(&batch, &lower("severitytext"))?;
        let sev_num = int_column(&batch, &lower("severitynumber"))?;
        let scope = string_column(&batch, &lower("scopename"))?;
        let body = string_column(&batch, &lower("body"))?;
        let n = (batch.num_rows() as u64).min(left) as usize;
        for i in 0..n {
            let record = LogRecord {
                timestamp: opt_i64(&ts, i),
                service_name: opt_str(&service, i),
                severity_text: opt_str(&sev_text, i),
                severity_number: opt_i64(&sev_num, i),
                scope_name: opt_str(&scope, i),
                body: opt_str(&body, i),
            };
            buf.clear();
            serde_json::to_writer(&mut buf, &record)?;
            send(producer, &args.topic, &buf, record.timestamp)?;
            counters.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        }
        counters.sent.fetch_add(n as u64, Ordering::Relaxed);
        left -= n as u64;
    }
    if left != 0 {
        bail!("{} row group {}: {} rows short", work.file.display(), work.row_group, left);
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    let work = plan(&args.files, args.limit)?;
    let total: u64 = work.iter().map(|w| w.rows).sum();
    eprintln!(
        "loading {total} rows from {} row groups into {} on {} threads",
        work.len(),
        args.topic,
        args.threads
    );

    let counters = Arc::new(Counters::default());
    let producer: ThreadedProducer<DeliveryCounter> = ClientConfig::new()
        .set("bootstrap.servers", &args.bootstrap)
        .set("acks", &args.acks)
        .set("compression.type", &args.compression)
        .set("linger.ms", "20")
        .set("batch.size", "1000000")
        .set("message.max.bytes", "10000000")
        .set("queue.buffering.max.messages", "2000000")
        .set("queue.buffering.max.kbytes", "2097152")
        .set("message.timeout.ms", "300000")
        .create_with_context(DeliveryCounter(counters.clone()))
        .context("create producer")?;

    let start = Instant::now();
    let next = AtomicU64::new(0);
    let result: Result<()> = std::thread::scope(|s| {
        let progress = s.spawn(|| {
            let mut last = 0u64;
            while counters.acked.load(Ordering::Relaxed) + counters.failed.load(Ordering::Relaxed)
                < total
                && next.load(Ordering::Relaxed) != u64::MAX
            {
                std::thread::sleep(Duration::from_secs(10));
                let acked = counters.acked.load(Ordering::Relaxed);
                eprintln!(
                    "{:>6.0}s acked {acked}/{total} ({:.0} rec/s last 10s), failed {}, {:.1} GB sent",
                    start.elapsed().as_secs_f64(),
                    (acked - last) as f64 / 10.0,
                    counters.failed.load(Ordering::Relaxed),
                    counters.bytes.load(Ordering::Relaxed) as f64 / 1e9
                );
                last = acked;
            }
        });
        let handles: Vec<_> = (0..args.threads.max(1))
            .map(|_| {
                s.spawn(|| -> Result<()> {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                        let Some(w) = work.get(i) else { return Ok(()) };
                        load(w, &args, &producer, &counters)?;
                    }
                })
            })
            .collect();
        let mut out = Ok(());
        for h in handles {
            if let Err(e) = h.join().expect("reader thread panicked") {
                out = Err(e);
            }
        }
        producer.flush(Duration::from_secs(600))?;
        next.store(u64::MAX, Ordering::Relaxed);
        progress.join().expect("progress thread panicked");
        out
    });
    result?;

    let secs = start.elapsed().as_secs_f64();
    let acked = counters.acked.load(Ordering::Relaxed);
    let failed = counters.failed.load(Ordering::Relaxed);
    eprintln!(
        "done: {acked} acked, {failed} failed of {total} in {secs:.0}s ({:.0} rec/s, {:.1} GB)",
        acked as f64 / secs,
        counters.bytes.load(Ordering::Relaxed) as f64 / 1e9
    );
    if failed > 0 || acked != total {
        bail!("{} of {total} rows not acknowledged", total - acked);
    }
    Ok(())
}
