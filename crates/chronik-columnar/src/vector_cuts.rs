//! What was taken out of a topic's vector indexes while work may be in flight.
//!
//! Embedding runs outside every lock: a provider call per batch, seconds to
//! minutes for a segment. Work that read its records before a partition's log
//! was cut back (a follower discarding a divergent tail) or its topic deleted
//! finishes afterwards, holding vectors of records that no longer exist, and
//! an index skips an offset it holds: added then, they would stand in for
//! whatever is written at those offsets next.
//!
//! Each index (cold and hot) keeps the cuts made to it. Work takes the mark
//! before it reads its records and hands it back with the vectors; the index
//! drops those a cut made since then covers.

use std::collections::HashMap;

/// The cuts made to the vector indexes of each topic, in order.
#[derive(Debug, Default)]
pub(crate) struct CutLog {
    /// Per topic: (partition, or `None` for all of them; first offset removed).
    by_topic: HashMap<String, Vec<(Option<i32>, i64)>>,
}

impl CutLog {
    /// How many cuts `topic` has seen. Take it before reading records.
    pub(crate) fn mark(&self, topic: &str) -> u64 {
        self.by_topic.get(topic).map_or(0, |cuts| cuts.len() as u64)
    }

    /// Everything of `partition` (all partitions when `None`) at or above
    /// `from` was removed.
    pub(crate) fn record(&mut self, topic: &str, partition: Option<i32>, from: i64) {
        self.by_topic.entry(topic.to_string()).or_default().push((partition, from.max(0)));
    }

    /// The lowest offset removed from `(topic, partition)` since `mark`:
    /// vectors of records read before then are stale from there on.
    pub(crate) fn cut_since(&self, topic: &str, partition: i32, mark: u64) -> Option<i64> {
        self.by_topic
            .get(topic)?
            .iter()
            .skip(mark as usize)
            .filter(|(p, _)| p.is_none_or(|p| p == partition))
            .map(|(_, from)| *from)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cuts_made_since_the_mark_count() {
        let mut log = CutLog::default();
        assert_eq!(log.mark("t"), 0);
        assert_eq!(log.cut_since("t", 0, 0), None);

        log.record("t", Some(0), 100);
        let after_first = log.mark("t");
        assert_eq!(after_first, 1);
        assert_eq!(log.cut_since("t", 0, 0), Some(100));
        assert_eq!(log.cut_since("t", 0, after_first), None, "work started after the cut is not affected");

        log.record("t", Some(0), 40);
        log.record("t", Some(0), 70);
        assert_eq!(log.cut_since("t", 0, 0), Some(40), "the lowest of several");
        assert_eq!(log.cut_since("t", 0, after_first), Some(40));
    }

    #[test]
    fn a_cut_belongs_to_its_partition_and_a_deletion_to_all() {
        let mut log = CutLog::default();
        log.record("t", Some(1), 50);
        assert_eq!(log.cut_since("t", 0, 0), None);
        assert_eq!(log.cut_since("t", 1, 0), Some(50));
        assert_eq!(log.cut_since("other", 1, 0), None);

        log.record("t", None, 0);
        assert_eq!(log.cut_since("t", 0, 0), Some(0));
        assert_eq!(log.cut_since("t", 7, 1), Some(0));
        assert_eq!(log.cut_since("t", 7, log.mark("t")), None);
    }
}
