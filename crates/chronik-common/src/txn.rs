//! What a `read_committed` consumer sees of a record batch.
//!
//! Search, SQL and vector search answer from stores derived from the log
//! (archives, Parquet, the hot indexes). They hold what such a consumer would
//! be given and nothing else, so every writer of a derived store asks this of
//! each batch before it writes it.

/// A batch's fate, as its partition's log says so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// Served: a record written outside a transaction, or inside one that
    /// committed.
    Visible,
    /// Never served: a transaction marker, or a record of an aborted
    /// transaction.
    Hidden,
    /// At or above the last stable offset: a transaction that began at or
    /// below it is still open, and a consumer is held back behind it.
    Undecided,
}
