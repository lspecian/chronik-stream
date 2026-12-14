//! `x.keyword`: documents whose JSON string at `x` is exactly a value.
//!
//! The value's analyzed words narrow the documents through the inverted
//! index, and the JSON field's raw column decides exactness (the words of
//! `frontend` also match `frontend-proxy`). Checking the column costs a lookup
//! per candidate: on SearchBench's Q31 (`failed` and service `frontend`,
//! 10.8M of 100M records) half the CPU went to it, while no candidate failed
//! it: in most segments no other service holds the word `frontend`.
//!
//! So each segment decides from its column's dictionary, the distinct values
//! (a few dozen for a service name): when the value is not among them,
//! nothing matches; when no other value holds all of its words, every
//! document holding the words has exactly this value and the words alone are
//! the answer (a single word is then counted from its document frequency);
//! otherwise the column is checked. A column with several values per document
//! (a JSON array, whose words may come from different elements) or more
//! distinct values than are worth analyzing is always checked.

use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::tokenizer::TextAnalyzer;
use tantivy::{DocId, Score, SegmentReader};

/// Distinct values a segment's column may hold for its dictionary to be
/// analyzed instead of checking each candidate.
const MAX_VALUES: usize = 1024;

pub struct KeywordQuery {
    /// The JSON path's column (`_json.a.b`).
    column: String,
    value: String,
    /// The value's analyzed words, sorted.
    words: Vec<String>,
    analyzer: TextAnalyzer,
    /// Documents holding every word.
    by_words: Box<dyn Query>,
    /// Documents holding every word, with the column checked.
    checked: Box<dyn Query>,
}

impl Clone for KeywordQuery {
    fn clone(&self) -> Self {
        Self {
            column: self.column.clone(),
            value: self.value.clone(),
            words: self.words.clone(),
            analyzer: self.analyzer.clone(),
            by_words: self.by_words.box_clone(),
            checked: self.checked.box_clone(),
        }
    }
}

impl std::fmt::Debug for KeywordQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeywordQuery").field("column", &self.column).field("value", &self.value).finish()
    }
}

impl KeywordQuery {
    /// `words` are `value`'s analyzed words, `by_words` the documents holding
    /// them all, and `checked` those with the column checked as well.
    pub fn new(
        column: String,
        value: String,
        words: Vec<String>,
        analyzer: TextAnalyzer,
        by_words: Box<dyn Query>,
        checked: Box<dyn Query>,
    ) -> Self {
        let mut words = words;
        words.sort();
        words.dedup();
        Self { column, value, words, analyzer, by_words, checked }
    }
}

impl Query for KeywordQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(KeywordWeight {
            column: self.column.clone(),
            value: self.value.clone(),
            words: self.words.clone(),
            analyzer: self.analyzer.clone(),
            by_words: self.by_words.weight(scoring)?,
            checked: self.checked.weight(scoring)?,
        }))
    }

    /// The words' terms (both plans read their postings), so a warm-up of an
    /// archive read by range fetches them ahead (`crate::warmup`).
    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a tantivy::Term, bool)) {
        self.by_words.query_terms(visitor);
    }
}

struct KeywordWeight {
    column: String,
    value: String,
    words: Vec<String>,
    analyzer: TextAnalyzer,
    by_words: Box<dyn Weight>,
    checked: Box<dyn Weight>,
}

/// How a segment answers.
#[derive(Debug, PartialEq)]
enum Plan {
    Nothing,
    Words,
    Checked,
}

impl KeywordWeight {
    fn plan(&self, reader: &SegmentReader) -> tantivy::Result<Plan> {
        if self.words.is_empty() {
            return Ok(Plan::Checked);
        }
        let Some(column) = reader.fast_fields().str(&self.column)? else {
            return Ok(Plan::Nothing); // no string at this path in the segment
        };
        if column.ords().get_cardinality() == tantivy::columnar::Cardinality::Multivalued
            || column.dictionary().num_terms() > MAX_VALUES
        {
            return Ok(Plan::Checked);
        }
        let mut analyzer = self.analyzer.clone();
        let mut stream = column.dictionary().stream()?;
        let (mut present, mut other) = (false, false);
        while stream.advance() && !(present && other) {
            let value = stream.key();
            if value == self.value.as_bytes() {
                present = true;
            } else if !other {
                other = std::str::from_utf8(value).map_or(true, |text| holds_all(&mut analyzer, text, &self.words));
            }
        }
        let plan = match (present, other) {
            (false, _) => Plan::Nothing,
            (true, false) => Plan::Words,
            (true, true) => Plan::Checked,
        };
        #[cfg(test)]
        tests::PLANS.with(|p| p.borrow_mut().push(format!("{plan:?}")));
        Ok(plan)
    }

    fn effective(&self, reader: &SegmentReader) -> tantivy::Result<Option<&dyn Weight>> {
        Ok(match self.plan(reader)? {
            Plan::Nothing => None,
            Plan::Words => Some(self.by_words.as_ref()),
            Plan::Checked => Some(self.checked.as_ref()),
        })
    }
}

/// Whether `text`'s analyzed words include every one of `words` (sorted).
fn holds_all(analyzer: &mut TextAnalyzer, text: &str, words: &[String]) -> bool {
    let mut found = vec![false; words.len()];
    let mut stream = analyzer.token_stream(text);
    while let Some(token) = stream.next() {
        if let Ok(i) = words.binary_search(&token.text) {
            found[i] = true;
        }
    }
    found.iter().all(|&f| f)
}

impl Weight for KeywordWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        match self.effective(reader)? {
            Some(weight) => weight.scorer(reader, boost),
            None => Ok(Box::new(EmptyScorer)),
        }
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        match self.effective(reader)? {
            Some(weight) => weight.count(reader),
            None => Ok(0),
        }
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match self.effective(reader)? {
            Some(weight) => weight.explain(reader, doc),
            None => Err(tantivy::TantivyError::InvalidArgument("Document does not match".to_string())),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// Plans this thread's keyword queries chose.
        pub(crate) static PLANS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[test]
    fn holds_all_words() {
        let index = tantivy::Index::create_in_ram(tantivy::schema::Schema::builder().build());
        chronik_storage::register_analyzer(&index);
        let mut a = index.tokenizers().get(chronik_storage::text_analysis::ANALYZER_NAME).unwrap();
        let w = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(holds_all(&mut a, "frontend-proxy", &w(&["frontend"])));
        assert!(holds_all(&mut a, "Frontend", &w(&["frontend"])));
        assert!(!holds_all(&mut a, "front", &w(&["frontend"])));
        assert!(holds_all(&mut a, "cart service", &w(&["cart", "servic"])));
        assert!(!holds_all(&mut a, "cart", &w(&["cart", "servic"])));
    }
}
