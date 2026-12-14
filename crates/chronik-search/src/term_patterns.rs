//! Queries that match indexed terms by pattern: `prefix`, `wildcard` and
//! `regexp`, on a schema text field or on a path of the record's JSON value.
//!
//! As in Elasticsearch, a pattern is matched against the field's indexed
//! terms, not its original text, and is not analyzed. Chronik's analyzer
//! lowercases and stems, so a pattern sees `charg` for "charge" and "charging";
//! a pattern that only the unstemmed word would match (`*tion` against
//! "connection", indexed as `connect`) does not match.
//!
//! Tantivy's `RegexQuery` runs on a whole field. Every path of a JSON field
//! shares one term dictionary, each term being `path, end-of-path, type, text`,
//! so a pattern on a JSON path is run behind that fixed prefix
//! ([`PrefixedAutomaton`]) over the dictionary range holding that path.
//!
//! A pattern with no fixed start (`*tion`) prunes nothing in the dictionary,
//! so walking it decodes every term at the path. On an archive that carries
//! pattern term lists (`chronik_storage::pattern_terms`) such a pattern on a
//! JSON path is matched against the list instead ([`PatternListWeight`]):
//! terms containing a literal the pattern requires are found by substring
//! search, run through the automaton, and their postings looked up by ordinal.
//! Same matches, a fraction of the time; without a list, or with one that does
//! not fit the segment, the dictionary is walked as before.

use std::sync::Arc;

use chronik_storage::pattern_terms::{self, PatternList};
use tantivy::directory::ManagedDirectory;
use tantivy::index::SegmentReader;
use tantivy::query::{AutomatonWeight, BitSetDocSet, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{BitSet, DocId, Score, TantivyError, Term};
use tantivy_fst::{Automaton, Regex};

use crate::warmup::WarmedAutomatonWeight;

use chronik_common::{Error, Result};

/// Characters with a meaning in the regex syntax the term automaton accepts.
const REGEX_META: &[char] = &[
    '\\', '.', '+', '*', '?', '(', ')', '|', '[', ']', '{', '}', '^', '$', '#', '&', '-', '~',
];

/// `text` as a regex matching exactly itself.
pub fn escape_regex(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for c in text.chars() {
        if REGEX_META.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The regex of a `prefix` query: terms starting with `prefix`.
pub fn prefix_regex(prefix: &str) -> String {
    format!("{}.*", escape_regex(prefix))
}

/// The regex of a `wildcard` query: `*` is any run of characters, `?` one
/// character, everything else literal.
pub fn wildcard_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() * 2);
    for c in pattern.chars() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            c if REGEX_META.contains(&c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Accepts `prefix` followed by a string `inner` accepts.
#[derive(Debug)]
pub struct PrefixedAutomaton<A> {
    prefix: Box<[u8]>,
    inner: A,
}

/// Where a [`PrefixedAutomaton`] is: still in the prefix (bytes matched so
/// far), past it (the inner state), or off it for good.
#[derive(Clone, Debug)]
pub enum PrefixedState<S> {
    Prefix(usize),
    Inner(S),
    Dead,
}

impl<A: Automaton> Automaton for PrefixedAutomaton<A>
where
    A::State: Clone,
{
    type State = PrefixedState<A::State>;

    fn start(&self) -> Self::State {
        if self.prefix.is_empty() {
            PrefixedState::Inner(self.inner.start())
        } else {
            PrefixedState::Prefix(0)
        }
    }

    fn is_match(&self, state: &Self::State) -> bool {
        match state {
            PrefixedState::Inner(s) => self.inner.is_match(s),
            _ => false,
        }
    }

    fn can_match(&self, state: &Self::State) -> bool {
        match state {
            PrefixedState::Prefix(_) => true,
            PrefixedState::Inner(s) => self.inner.can_match(s),
            PrefixedState::Dead => false,
        }
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        match state {
            PrefixedState::Prefix(i) => {
                if self.prefix[*i] != byte {
                    PrefixedState::Dead
                } else if i + 1 == self.prefix.len() {
                    PrefixedState::Inner(self.inner.start())
                } else {
                    PrefixedState::Prefix(i + 1)
                }
            }
            PrefixedState::Inner(s) => PrefixedState::Inner(self.inner.accept(s, byte)),
            PrefixedState::Dead => PrefixedState::Dead,
        }
    }
}

/// A term-pattern query on one field, or on one string path of a JSON field.
#[derive(Clone, Debug)]
pub struct TermPatternQuery {
    field: Field,
    regex: Arc<Regex>,
    /// For a JSON path: the term-dictionary bytes every string term at that
    /// path starts with.
    json_prefix: Option<Box<[u8]>>,
    /// For a pattern on a JSON path that the lists prune better than the
    /// walk ([`list_needle`]): the longest literal every match contains
    /// (possibly empty), to match it against an archive's pattern term lists
    /// instead of walking the dictionary.
    list_needle: Option<Box<[u8]>>,
    /// The pattern has a fixed start, so the walk prunes too: on an archive
    /// read by range, where the list is fetched whole and the walk reads a
    /// few dictionary blocks, it walks.
    fixed_start: bool,
}

impl TermPatternQuery {
    fn compile(pattern: &str) -> Result<Arc<Regex>> {
        Regex::new(pattern)
            .map(Arc::new)
            .map_err(|e| Error::InvalidInput(format!("Invalid pattern {:?}: {}", pattern, e)))
    }

    /// `pattern` against the terms of a schema field.
    pub fn on_field(field: Field, pattern: &str) -> Result<Self> {
        Ok(Self { field, regex: Self::compile(pattern)?, json_prefix: None, list_needle: None, fixed_start: false })
    }

    /// `pattern` against the string terms at `path` of a JSON field.
    pub fn on_json_path(json_field: Field, path: &str, pattern: &str) -> Result<Self> {
        let mut term = Term::from_field_json_path(json_field, path, true);
        term.append_type_and_str("");
        Ok(Self {
            field: json_field,
            regex: Self::compile(pattern)?,
            json_prefix: Some(term.serialized_value_bytes().into()),
            list_needle: list_needle(pattern),
            fixed_start: !fixed_start(pattern).is_empty(),
        })
    }
}

/// The literal to match `pattern` against an archive's pattern term lists
/// with, when that prunes more than walking the dictionary: the walk prunes
/// by the pattern's fixed start (`c` of `c.che`: every term from `c`), the
/// list by the longest literal every match contains (`che`). A pattern with
/// no fixed start always takes the list (the walk would decode every term at
/// the path); one whose fixed start is that literal (`conn.*`) walks. Only a
/// matter of speed: both give the same terms.
fn list_needle(pattern: &str) -> Option<Box<[u8]>> {
    let start = fixed_start(pattern).chars().count();
    let needle = required_literal(pattern);
    (start == 0 || needle.chars().count() > start).then(|| needle.into_bytes().into())
}

/// The literal characters every match of the regex starts with (`c` of
/// `c.che`, `ab` of `ab+c`, `a` of `ab*c`), `""` when it starts otherwise.
fn fixed_start(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut start = String::new();
    let mut i = 0;
    while i < chars.len() {
        let (c, next) = match chars[i] {
            '\\' => match chars.get(i + 1) {
                Some(&c) if REGEX_META.contains(&c) => (c, i + 2),
                _ => break,
            },
            c if REGEX_META.contains(&c) => break,
            c => (c, i + 1),
        };
        match chars.get(next) {
            Some('*') | Some('?') | Some('{') => break,
            Some('+') => {
                start.push(c);
                break;
            }
            _ => {
                start.push(c);
                i = next;
            }
        }
    }
    start
}

/// The longest run of literal characters every match of the regex contains,
/// or `""` when none is known. Patterns with groups, alternatives, classes or
/// counted repeats are not analyzed (`""`): the answer is a filter, so it may
/// say less than it could but never more.
fn required_literal(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut best, mut run) = (String::new(), String::new());
    let flush = |run: &mut String, best: &mut String| {
        if run.len() > best.len() {
            *best = std::mem::take(run);
        }
        run.clear();
    };
    let mut i = 0;
    while i < chars.len() {
        // One unit of the pattern: a literal character or something else.
        let (literal, next) = match chars[i] {
            '|' | '(' | ')' | '[' | ']' | '{' | '}' => return String::new(),
            '\\' => match chars.get(i + 1) {
                Some(&c) if REGEX_META.contains(&c) => (Some(c), i + 2),
                _ => return String::new(), // a class escape (`\d`) or a dangling one
            },
            c if REGEX_META.contains(&c) => (None, i + 1),
            c => (Some(c), i + 1),
        };
        match (chars.get(next), literal) {
            // Optional: the run cannot continue through it.
            (Some('*') | Some('?'), _) => {
                flush(&mut run, &mut best);
                i = next + 1;
            }
            // Repeated: present, but the run ends with it.
            (Some('+'), Some(c)) => {
                run.push(c);
                flush(&mut run, &mut best);
                i = next + 1;
            }
            (_, Some(c)) => {
                run.push(c);
                i = next;
            }
            (_, None) => {
                flush(&mut run, &mut best);
                i = next;
            }
        }
    }
    flush(&mut run, &mut best);
    best
}

impl Query for TermPatternQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let Some(prefix) = &self.json_prefix else {
            return Ok(Box::new(WarmedAutomatonWeight::new(self.field, AutomatonWeight::<Regex>::new(self.field, self.regex.clone()))));
        };
        let walk = WarmedAutomatonWeight::new(self.field, AutomatonWeight::new_for_json_path(
            self.field,
            PrefixedAutomaton { prefix: prefix.clone(), inner: RegexRef(self.regex.clone()) },
            prefix,
        ));
        Ok(match (&self.list_needle, scoring.searcher()) {
            (Some(needle), Some(searcher)) => Box::new(PatternListWeight {
                field: self.field,
                prefix: prefix.clone(),
                needle: needle.clone(),
                fixed_start: self.fixed_start,
                regex: self.regex.clone(),
                directory: searcher.index().directory().clone(),
                walk,
            }),
            _ => Box::new(walk),
        })
    }
}

/// A pattern on a JSON path matched against each segment's pattern term list
/// when it has one, by walking the term dictionary when not.
struct PatternListWeight {
    field: Field,
    prefix: Box<[u8]>,
    needle: Box<[u8]>,
    /// See [`TermPatternQuery::fixed_start`].
    fixed_start: bool,
    regex: Arc<Regex>,
    /// The index's files, where the segments' lists are.
    directory: ManagedDirectory,
    walk: WarmedAutomatonWeight<PrefixedAutomaton<RegexRef>>,
}

impl PatternListWeight {
    /// The segment's matching documents from its list; `None` when it has no
    /// usable list.
    fn from_list(&self, reader: &SegmentReader) -> tantivy::Result<Option<BitSet>> {
        let remote = chronik_storage::tantivy_segment::is_remote_segment(reader.segment_id());
        let Some(file) = chronik_storage::segment_files::open(&self.directory, reader.segment_id(), pattern_terms::EXTENSION) else {
            return Ok(None);
        };
        let Ok(list) = PatternList::open(file) else { return Ok(None) };
        let inverted = reader.inverted_index(self.field)?;
        let dict = inverted.terms();
        if list.dictionary_terms != dict.num_terms() as u64 || list.max_doc != reader.max_doc() {
            return Ok(None);
        }
        let mut docs = BitSet::with_max_value(reader.max_doc());
        let Some(section) = list.section(&self.prefix) else {
            return Ok(Some(docs)); // no string term at this path
        };
        if section.first_ord + section.terms as u64 > list.dictionary_terms {
            return Ok(None);
        }
        // Through the list's trigram index when the needle has an indexed
        // trigram. Otherwise the whole section is scanned, except on an
        // archive read by range for a pattern with a fixed start: there the
        // section would be fetched whole and the walk reads a few dictionary
        // blocks, so it walks.
        let scan = !(remote && self.fixed_start);
        let found = chronik_storage::remote_archive::block_on_reads(list.matching(section, &self.needle, scan, |text| matches(&self.regex, text)));
        let matched = match found {
            Ok(Some(matched)) => matched,
            Ok(None) | Err(_) => return Ok(None),
        };
        // Each match is looked up by its term (Tantivy's dictionary wrapper
        // does not offer lookup by ordinal), which also proves the list agrees
        // with the dictionary: a term it does not hold sends the segment back
        // to the walk.
        if remote {
            // Looked up and fetched at once first: one after another, each
            // lookup and posting list waited for its own GET (`*tion` matches
            // thousands of terms per archive; 16 archives of 62M records did
            // not finish in 10 s, at under half a core).
            use futures::stream::{self, StreamExt};
            let terms: Vec<Term> = matched
                .iter()
                .map(|text| Term::from_field_bytes(self.field, &[&self.prefix[..], &text[..]].concat()))
                .collect();
            chronik_storage::remote_archive::block_on_reads(
                stream::iter(&terms).map(|t| inverted.warm_postings(t, false)).buffer_unordered(32).for_each(|_| async {}),
            );
        }
        let mut term = self.prefix.to_vec();
        for text in matched {
            term.truncate(self.prefix.len());
            term.extend_from_slice(&text);
            let Some(info) = dict.get(&term)? else { return Ok(None) };
            let mut postings = inverted.read_block_postings_from_terminfo(&info, IndexRecordOption::Basic)?;
            loop {
                let block = postings.docs();
                if block.is_empty() {
                    break;
                }
                for &doc in block {
                    docs.insert(doc);
                }
                postings.advance();
            }
        }
        Ok(Some(docs))
    }
}

/// Whether the regex matches the whole of `text`.
fn matches(regex: &Regex, text: &[u8]) -> bool {
    let mut state = regex.start();
    for &b in text {
        state = regex.accept(&state, b);
        if !regex.can_match(&state) {
            return false;
        }
    }
    regex.is_match(&state)
}

impl Weight for PatternListWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        match self.from_list(reader)? {
            Some(docs) => {
                #[cfg(test)]
                tests::LIST_SEGMENTS.with(|n| n.set(n.get() + 1));
                Ok(Box::new(ConstScorer::new(BitSetDocSet::from(docs), boost)))
            }
            None => self.walk.scorer(reader, boost),
        }
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) == doc {
            Ok(Explanation::new("AutomatonScorer", 1.0))
        } else {
            Err(TantivyError::InvalidArgument("Document does not exist".to_string()))
        }
    }
}

/// A shared regex as an automaton (the weight needs to own its automaton).
#[derive(Debug)]
struct RegexRef(Arc<Regex>);

impl Automaton for RegexRef {
    type State = <Regex as Automaton>::State;

    fn start(&self) -> Self::State {
        self.0.start()
    }
    fn is_match(&self, state: &Self::State) -> bool {
        self.0.is_match(state)
    }
    fn can_match(&self, state: &Self::State) -> bool {
        self.0.can_match(state)
    }
    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        self.0.accept(state, byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::Count;
    use tantivy::schema::{Schema, STORED, TEXT};
    use tantivy::{doc, Index, IndexWriter, TantivyDocument};

    fn index() -> (Index, Field, Field) {
        let mut sb = Schema::builder();
        let text = sb.add_text_field("value", TEXT | STORED);
        let json = sb.add_json_field("_json", chronik_storage::json_index::json_field_options());
        let index = Index::create_in_ram(sb.build());
        chronik_storage::register_analyzer(&index);
        let mut w: IndexWriter = index.writer(15_000_000).unwrap();
        for (body, svc) in [
            ("charge card failed", "payment"),
            ("charging customer", "payment"),
            ("connection refused", "frontend"),
            ("cache miss", "frontend-proxy"),
            ("order placed", "checkout"),
        ] {
            let mut d = TantivyDocument::default();
            d.add_text(text, body);
            let obj: serde_json::Map<String, serde_json::Value> =
                serde_json::from_value(serde_json::json!({"Body": body, "svc": svc, "n": {"Body": body}})).unwrap();
            let obj: std::collections::BTreeMap<String, tantivy::schema::OwnedValue> =
                obj.into_iter().map(|(k, v)| (k, v.into())).collect();
            d.add_object(json, obj);
            w.add_document(d).unwrap();
        }
        w.add_document(doc!(text => "unrelated")).unwrap();
        w.commit().unwrap();
        (index, text, json)
    }

    fn count(index: &Index, q: &dyn Query) -> usize {
        index.reader().unwrap().searcher().search(q, &Count).unwrap()
    }

    #[test]
    fn escape_and_translate() {
        assert_eq!(escape_regex("a.b*c"), r"a\.b\*c");
        assert_eq!(prefix_regex("con.n"), r"con\.n.*");
        assert_eq!(wildcard_regex("c?n*n.x"), r"c.n.*n\.x");
    }

    #[test]
    fn patterns_on_a_schema_field() {
        let (index, text, _) = index();
        // "charge" and "charging" both index as the stem `charg`.
        assert_eq!(count(&index, &TermPatternQuery::on_field(text, &prefix_regex("charg")).unwrap()), 2);
        assert_eq!(count(&index, &TermPatternQuery::on_field(text, "conn.*").unwrap()), 1);
        assert_eq!(count(&index, &TermPatternQuery::on_field(text, &wildcard_regex("*nnec*")).unwrap()), 1);
        assert_eq!(count(&index, &TermPatternQuery::on_field(text, "zzz.*").unwrap()), 0);
    }

    #[test]
    fn patterns_on_a_json_path_stay_on_that_path() {
        let (index, _, json) = index();
        let on = |path: &str, pattern: &str| TermPatternQuery::on_json_path(json, path, pattern).unwrap();
        assert_eq!(count(&index, &on("Body", &prefix_regex("charg"))), 2);
        assert_eq!(count(&index, &on("Body", "c.ch")), 1); // "cache" indexes as `cach`
        assert_eq!(count(&index, &on("Body", &wildcard_regex("*nnec*"))), 1);
        // The same words under another path, and another path's words, do not match.
        assert_eq!(count(&index, &on("svc", &prefix_regex("charg"))), 0);
        assert_eq!(count(&index, &on("Body", &prefix_regex("pay"))), 0);
        assert_eq!(count(&index, &on("svc", &prefix_regex("front"))), 2);
        // A nested path is its own path.
        assert_eq!(count(&index, &on("n.Body", &prefix_regex("charg"))), 2);
        assert_eq!(count(&index, &on("missing", ".*")), 0);
    }

    #[test]
    fn invalid_pattern_is_refused() {
        let (_, text, json) = index();
        assert!(TermPatternQuery::on_field(text, "(unclosed").is_err());
        assert!(TermPatternQuery::on_json_path(json, "Body", "[a-").is_err());
    }

    thread_local! {
        /// Segments this thread matched from a pattern term list.
        pub(super) static LIST_SEGMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn required_literals_and_fixed_starts() {
        for (pattern, want) in [
            (".*tion", "tion"),
            (".*nnec.*", "nnec"),
            (&wildcard_regex("*a?bcd*ef"), "bcd"),
            ("ab*cdef", "cdef"),   // `b` is optional
            ("x+yz", "yz"),        // the run ends at a repeat: `x`, then `yz`
            (r".*a\.b.*", "a.b"),
            (".*(ab|cd).*", ""),
            ("[a-z]+tion", ""),
            (r"\d+tion", ""),
            ("a{2}bc", ""),
            (".*", ""),
        ] {
            assert_eq!(required_literal(pattern), want, "{pattern}");
        }
        for (pattern, want) in [
            ("conn.*", "conn"),
            (r"\.x.*", ".x"),
            ("c.che", "c"),
            ("ab+c", "ab"),
            ("ab*c", "a"),
            ("ab{2}", "a"),
            ("abc", "abc"),
            (".*tion", ""),
            ("[ab]c", ""),
            (r"\d", ""),
            ("", ""),
        ] {
            assert_eq!(fixed_start(pattern), want, "{pattern}");
        }
        // The list where the literal every match holds is longer than the
        // fixed start.
        assert!(list_needle("c.che").is_some());
        assert!(list_needle(".*tion").is_some());
        assert!(list_needle(".*").is_some());
        assert!(list_needle("conn.*").is_none());
        assert!(list_needle("ord.*").is_none());
    }

    /// Archives whose JSON `Body` holds many distinct terms.
    fn archives() -> (tempfile::TempDir, Vec<chronik_storage::TantivySegmentReader>) {
        crate::test_archives::archives(3, 3000, |o| {
            let body = format!(
                "id{o:06}x connection{} refused tion{} {} reconnecting",
                o % 13,
                o % 5,
                ["alpha", "beta", "gamma", "delta"][o as usize % 4]
            );
            serde_json::json!({"Body": body, "svc": format!("svc{}", o % 3)})
        })
    }

    fn docs(searcher: &tantivy::Searcher, q: &dyn Query) -> std::collections::HashSet<tantivy::DocAddress> {
        searcher.search(q, &tantivy::collector::DocSetCollector).unwrap()
    }

    #[test]
    fn leading_wildcards_on_archives_use_their_lists_and_match_the_walk() {
        let (_dir, readers) = archives();
        for (s, reader) in readers.iter().enumerate() {
            let searcher = reader.searcher();
            let json = searcher.schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
            for (path, pattern, listed) in [
                ("Body", wildcard_regex("*tion"), true),
                ("Body", wildcard_regex("*nnec*"), true),
                ("Body", wildcard_regex("*0012*"), true),
                ("Body", wildcard_regex("?onnect*"), true),
                ("Body", wildcard_regex("*x"), true),
                ("Body", wildcard_regex("*zzz*"), true),
                ("Body", wildcard_regex("*"), true),
                ("Body", ".*(alpha|delta)".to_string(), true),
                ("Body", "[a-c].*".to_string(), true),
                ("svc", wildcard_regex("*1"), true),
                ("missing", wildcard_regex("*a*"), true),
                // A fixed start shorter than the literal every match holds:
                // the list prunes more.
                ("Body", "c.nnection.*".to_string(), true),
                ("Body", "r.*used".to_string(), true),
                ("Body", wildcard_regex("i?0012*"), true),
                // A fixed start that is that literal walks the dictionary,
                // which prunes as much.
                ("Body", wildcard_regex("conn*"), false),
                ("Body", "refused".to_string(), false),
            ] {
                let query = TermPatternQuery::on_json_path(json, path, &pattern).unwrap();
                let walk = TermPatternQuery { list_needle: None, ..query.clone() };
                LIST_SEGMENTS.with(|n| n.set(0));
                let got = docs(&searcher, &query);
                let used = LIST_SEGMENTS.with(|n| n.get());
                let want = docs(&searcher, &walk);
                assert_eq!(got, want, "{path} {pattern}");
                assert_eq!(used == searcher.segment_readers().len(), listed, "{path} {pattern}: {used} segments from lists");
                assert_eq!(LIST_SEGMENTS.with(|n| n.get()), used, "the walk used a list");
            }
            // Sanity: the patterns found what they should.
            let count = |pattern: &str| docs(&searcher, &TermPatternQuery::on_json_path(json, "Body", &wildcard_regex(pattern)).unwrap()).len();
            assert_eq!(count("*nnec*"), 3000);
            assert_eq!(count("*zzz*"), 0);
            let base = s as i64 * 3000;
            let ids = (base..base + 3000).filter(|o| format!("id{o:06}x").contains("0012")).count();
            assert_eq!(count("*0012*"), ids);
        }
    }

    /// On an archive read by range a pattern with a fixed start takes the list
    /// when its literal has indexed trigrams (a few blocks of the list), and
    /// walks the dictionary (a few blocks) when not, instead of fetching the
    /// whole list; one with no fixed start always takes the list. Same answers
    /// as the local archive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_archives_walk_fixed_start_patterns_trigrams_cannot_narrow() {
        use chronik_storage::object_store::{ObjectStore, ObjectStoreConfig, ObjectStoreFactory, StorageBackend};
        use chronik_storage::remote_archive::{self, RangeCache};
        let (dir, tars) = crate::test_archives::archive_files_stamped(1, 3000, |o| 1_700_000_000_000 + o, true, |o| {
            // Three "connection" terms: their trigrams are among the rarest, well
            // inside the trigram budget (at 13 they sat on its edge).
            serde_json::json!({"Body": format!("id{o:06}x connection{} refused tion{}", o % 3, o % 5)})
        });
        let config = ObjectStoreConfig {
            backend: StorageBackend::Local { path: dir.path().join("store").to_string_lossy().to_string() },
            bucket: "test".to_string(),
            prefix: None,
            connection: Default::default(),
            performance: Default::default(),
            retry: Default::default(),
            auth: Default::default(),
            default_metadata: None,
            encryption: None,
        };
        let store: Arc<dyn ObjectStore> = Arc::from(ObjectStoreFactory::create(config).await.unwrap());
        store.put("a.tar", bytes::Bytes::from(std::fs::read(&tars[0]).unwrap())).await.unwrap();
        let files = remote_archive::open(store, "a.tar", Arc::new(RangeCache::new(1 << 30))).await.unwrap().expect("a hotcache");
        let local = chronik_storage::TantivySegmentReader::open_tar_file(&tars[0]).unwrap();
        tokio::task::spawn_blocking(move || {
            // The same archive: its segment ids are the same, so the local
            // reader is queried before the remote one opens (a node reads an
            // archive one way only).
            let patterns = [("c.nnection.*", true), ("c.nn.*", false), (".*nnec.*", true), (".*nn.*", true)];
            let mut answers = Vec::new();
            let mut run = |reader: &chronik_storage::TantivySegmentReader, remote: bool| {
                for (pattern, listed_remotely) in patterns {
                    let searcher = reader.searcher();
                    let json = searcher.schema().get_field(chronik_storage::json_index::JSON_FIELD).unwrap();
                    let query = TermPatternQuery::on_json_path(json, "Body", pattern).unwrap();
                    LIST_SEGMENTS.with(|n| n.set(0));
                    let found = docs(&searcher, &query).len();
                    let listed = LIST_SEGMENTS.with(|n| n.get()) == searcher.segment_readers().len();
                    assert_eq!(listed, !remote || listed_remotely, "{pattern}, remote {remote}");
                    assert!(found > 0, "{pattern}");
                    answers.push(found);
                }
            };
            run(&local, false);
            let remote = chronik_storage::TantivySegmentReader::open_remote(&files).unwrap();
            run(&remote, true);
            assert_eq!(answers[..patterns.len()], answers[patterns.len()..], "remote answers as local");
            // Closed, its segments are no longer counted as remote.
            let ids = remote.index().searchable_segment_ids().unwrap();
            drop(remote);
            assert!(ids.iter().all(|id| !chronik_storage::tantivy_segment::is_remote_segment(*id)));
        })
        .await
        .unwrap();
    }

    #[test]
    fn an_index_without_lists_is_walked() {
        // The hot index (in memory, no list files) and archives written before
        // lists existed take the walk, with the same answers.
        let (index, _, json) = index();
        let searcher = index.reader().unwrap().searcher();
        LIST_SEGMENTS.with(|n| n.set(0));
        assert_eq!(docs(&searcher, &TermPatternQuery::on_json_path(json, "Body", &wildcard_regex("*nnec*")).unwrap()).len(), 1);
        assert_eq!(LIST_SEGMENTS.with(|n| n.get()), 0);
    }
}
