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

use std::sync::Arc;

use tantivy::query::{AutomatonWeight, EnableScoring, Query, Weight};
use tantivy::schema::Field;
use tantivy::Term;
use tantivy_fst::{Automaton, Regex};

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
}

impl TermPatternQuery {
    fn compile(pattern: &str) -> Result<Arc<Regex>> {
        Regex::new(pattern)
            .map(Arc::new)
            .map_err(|e| Error::InvalidInput(format!("Invalid pattern {:?}: {}", pattern, e)))
    }

    /// `pattern` against the terms of a schema field.
    pub fn on_field(field: Field, pattern: &str) -> Result<Self> {
        Ok(Self { field, regex: Self::compile(pattern)?, json_prefix: None })
    }

    /// `pattern` against the string terms at `path` of a JSON field.
    pub fn on_json_path(json_field: Field, path: &str, pattern: &str) -> Result<Self> {
        let mut term = Term::from_field_json_path(json_field, path, true);
        term.append_type_and_str("");
        Ok(Self {
            field: json_field,
            regex: Self::compile(pattern)?,
            json_prefix: Some(term.serialized_value_bytes().into()),
        })
    }
}

impl Query for TermPatternQuery {
    fn weight(&self, _scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(match &self.json_prefix {
            None => Box::new(AutomatonWeight::<Regex>::new(self.field, self.regex.clone())),
            Some(prefix) => Box::new(AutomatonWeight::new_for_json_path(
                self.field,
                PrefixedAutomaton { prefix: prefix.clone(), inner: RegexRef(self.regex.clone()) },
                prefix,
            )),
        })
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
}
