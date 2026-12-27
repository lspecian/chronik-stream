//! A word in any string field of a record's JSON value: what `_all` means for
//! the JSON field (#297).
//!
//! A JSON term is its path, then its type, then its text, so a word has one
//! term per path and no single term finds it "anywhere". Up to v2.23.11
//! `_all` handed the JSON field to Tantivy's query parser with no path, which
//! looks the word up at the empty path, where nothing is indexed: `_all`
//! found a JSON record only through the `value` text field, and on a topic
//! with `searchable.value.index=false` it found nothing at all.
//!
//! [`AnyJsonPathQuery`] asks each segment which string paths it holds and
//! looks the word up at every one of them. An archived segment names them in
//! its pattern term list's directory (`crate::pattern_terms` in
//! chronik-storage), the part of it a search reads anyway. A segment without
//! one (the hot index, an archive written before lists existed) is asked by
//! its term dictionary: from the start of the field, each step finds the
//! first term of the next path and jumps past that path's terms, so a
//! dictionary of a million terms at a dozen paths costs a dozen lookups, not
//! a million terms read. (Tantivy's own `fields_metadata` reads every term.)

use chronik_storage::pattern_terms::{self, PatternList};
use tantivy::directory::ManagedDirectory;
use tantivy::query::{BooleanQuery, EmptyQuery, EnableScoring, Occur, Query, TermQuery, Weight};
use tantivy::schema::{Field, IndexRecordOption, Type};
use tantivy::{SegmentReader, Term};

/// Tantivy's end-of-path byte in a JSON term.
const END_OF_PATH: u8 = 0;

/// Any of `tokens` (analyzed with the JSON field's analyzer) at any string
/// path of the JSON field `field`.
#[derive(Clone, Debug)]
pub struct AnyJsonPathQuery {
    field: Field,
    tokens: Vec<String>,
}

impl AnyJsonPathQuery {
    pub fn new(field: Field, tokens: Vec<String>) -> Self {
        Self { field, tokens }
    }
}

impl Query for AnyJsonPathQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        // The segments come from the searcher; without one there is nothing
        // to ask (and no Chronik search builds a weight that way).
        let Some(searcher) = scoring.searcher() else {
            return EmptyQuery.weight(scoring);
        };
        let directory = searcher.index().directory().clone();
        let mut prefixes = Vec::new();
        for reader in searcher.segment_readers() {
            prefixes.extend(string_paths(&directory, reader, self.field)?);
        }
        prefixes.sort_unstable();
        prefixes.dedup();
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for prefix in &prefixes {
            for token in &self.tokens {
                clauses.push((Occur::Should, Box::new(TermQuery::new(term(self.field, prefix, token), IndexRecordOption::WithFreqs))));
            }
        }
        if clauses.is_empty() {
            return EmptyQuery.weight(scoring);
        }
        BooleanQuery::new(clauses).weight(scoring)
    }
}

/// The JSON term of `token` at the path whose string terms start with `prefix`.
fn term(field: Field, prefix: &[u8], token: &str) -> Term {
    let mut term = Term::from_field_json_path(field, "", true);
    term.truncate_value_bytes(0);
    term.append_bytes(prefix);
    term.append_bytes(token.as_bytes());
    term
}

/// The prefixes (path, end of path, string type) of every string path of
/// `field` in `reader`.
fn string_paths(directory: &ManagedDirectory, reader: &SegmentReader, field: Field) -> tantivy::Result<Vec<Vec<u8>>> {
    let inverted = reader.inverted_index(field)?;
    let dict = inverted.terms();
    if let Some(file) = chronik_storage::segment_files::open(directory, reader.segment_id(), pattern_terms::EXTENSION) {
        if let Ok(list) = PatternList::open(file) {
            // A list that does not describe this segment is not used.
            if list.dictionary_terms == dict.num_terms() as u64 && list.max_doc == reader.max_doc() {
                return Ok(list.prefixes().map(<[u8]>::to_vec).collect());
            }
        }
    }
    let str_code = Type::Str.to_code();
    let mut paths = Vec::new();
    let mut from: Vec<u8> = Vec::new();
    loop {
        let mut stream = dict.range().ge(&from).into_stream()?;
        if !stream.advance() {
            break;
        }
        let key = stream.key();
        let Some(end) = key.iter().position(|&b| b == END_OF_PATH) else {
            break; // not a JSON term: a damaged dictionary
        };
        let Some(&typ) = key.get(end + 1) else {
            break;
        };
        let prefix = &key[..end + 2];
        if typ == str_code {
            paths.push(prefix.to_vec());
        }
        // Past every term of this path and type: the type byte plus one.
        from = prefix.to_vec();
        match from.last_mut() {
            Some(last) if *last < u8::MAX => *last += 1,
            _ => break,
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::collector::Count;
    use tantivy::schema::{Schema, JsonObjectOptions, TextFieldIndexing};
    use tantivy::Index;

    fn json_index(docs: &[serde_json::Value]) -> (Index, Field) {
        let mut schema = Schema::builder();
        let options = JsonObjectOptions::default()
            .set_indexing_options(TextFieldIndexing::default().set_tokenizer("default"));
        let field = schema.add_json_field("json", options);
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for d in docs {
            let mut document = tantivy::TantivyDocument::new();
            document.add_object(field, d.as_object().unwrap().clone().into_iter().map(|(k, v)| (k, v.into())).collect());
            writer.add_document(document).unwrap();
        }
        writer.commit().unwrap();
        (index, field)
    }

    fn count(index: &Index, field: Field, word: &str) -> usize {
        let searcher = index.reader().unwrap().searcher();
        searcher.search(&AnyJsonPathQuery::new(field, vec![word.to_string()]), &Count).unwrap()
    }

    /// A word at any string path, nested ones included, is found; keys and
    /// numbers are not words of a string path.
    #[test]
    fn a_word_is_found_at_any_string_path() {
        let (index, field) = json_index(&[
            serde_json::json!({"msg": "line one\nquokka two", "n": 5}),
            serde_json::json!({"attrs": {"note": "zebra"}, "level": "warn"}),
            serde_json::json!({"narwhal": 1, "tags": ["alpha", "zebra"]}),
        ]);
        assert_eq!(count(&index, field, "quokka"), 1);
        assert_eq!(count(&index, field, "zebra"), 2);
        assert_eq!(count(&index, field, "warn"), 1);
        assert_eq!(count(&index, field, "alpha"), 1);
        assert_eq!(count(&index, field, "narwhal"), 0, "a key is not a value");
        assert_eq!(count(&index, field, "missing"), 0);
    }

    /// The dictionary walk visits each path once, whatever its term count.
    #[test]
    fn the_walk_lists_each_string_path_once() {
        let docs: Vec<serde_json::Value> = (0..2_000)
            .map(|i| serde_json::json!({"a": format!("w{i}"), "b": {"c": format!("x{i} y{i}")}, "n": i}))
            .collect();
        let (index, field) = json_index(&docs);
        let searcher = index.reader().unwrap().searcher();
        let directory = index.directory().clone();
        let mut paths: Vec<Vec<u8>> = Vec::new();
        for reader in searcher.segment_readers() {
            paths.extend(string_paths(&directory, reader, field).unwrap());
        }
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 2, "a and b.c: {paths:?}");
        assert_eq!(count(&index, field, "w1999"), 1);
        assert_eq!(count(&index, field, "y7"), 1);
    }
}
