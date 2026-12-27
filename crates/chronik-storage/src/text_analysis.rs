//! Text analysis pipeline for Chronik search indexes.
//!
//! Registers a custom Tantivy tokenizer with stop word removal and stemming
//! to improve full-text search quality (BM25 NDCG).
//!
//! The analyzer overrides Tantivy's built-in "default" tokenizer so all TEXT
//! and JSON fields automatically benefit without schema changes.

use tantivy::tokenizer::{
    LowerCaser, SimpleTokenizer, TextAnalyzer, Token, TokenFilter, TokenStream, Tokenizer,
};
use tantivy::Index;

/// The name used to register the analyzer. We override "default" so all
/// TEXT / JSON fields pick it up without schema changes.
pub const ANALYZER_NAME: &str = "default";

/// English stop words — standard IR list (~127 words).
/// These are high-frequency function words that dilute term weights in BM25.
const ENGLISH_STOP_WORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being",
    "have", "has", "had", "do", "does", "did", "will", "would", "shall",
    "should", "may", "might", "must", "can", "could",
    "of", "in", "to", "for", "with", "on", "at", "by", "from", "as",
    "into", "through", "during", "before", "after", "above", "below",
    "between", "out", "off", "over", "under", "again", "further", "then",
    "once",
    "and", "but", "or", "nor", "not", "so", "yet",
    "both", "either", "neither", "each", "every", "all", "any", "few",
    "more", "most", "other", "some", "such", "no", "only", "own", "same",
    "than", "too", "very", "just", "because",
    "it", "its", "this", "that", "these", "those",
    "i", "you", "he", "she", "we", "they",
    "what", "which", "who", "whom", "how", "where", "when", "why",
    "am", "if", "about", "up", "down", "here", "there",
];

/// Build the Chronik text analyzer pipeline.
///
/// Pipeline: SimpleTokenizer → LowerCaser → stop words and English stems (one cached lookup)
///
/// The language is currently hardcoded to English. Per-topic language
/// configuration is planned for a future release (see ROADMAP_SEARCH_QUALITY.md).
pub fn build_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .filter(StopWordsAndStems)
        .build()
}

fn is_stop_word(word: &str) -> bool {
    ENGLISH_STOP_WORDS.contains(&word)
}

/// Words up to this many bytes are cached; longer ones (hashes, ids, base64)
/// rarely repeat and are stemmed directly. No stop word is this long.
const STEM_CACHE_MAX_WORD: usize = 32;
/// Cached words per thread. When full the cache starts over: a log's
/// vocabulary is small, so it refills with the words that matter at once.
const STEM_CACHE_ENTRIES: usize = 1 << 16;

/// A word's stem, or `None` for a stop word.
type WordCache = std::collections::HashMap<String, Option<String>, rustc_hash::FxBuildHasher>;

thread_local! {
    static WORDS: std::cell::RefCell<WordCache> = std::cell::RefCell::new(WordCache::default());
}

/// Stop-word removal and English Snowball stemming in one step, giving what
/// Tantivy's `StopWordFilter` followed by `Stemmer::new(Language::English)`
/// gives (the same `frostem` algorithm, so the same terms and positions).
/// Each thread remembers its recent words, stop words included, so a word is
/// looked up once, with a fast hash: on log data the same few thousand words
/// make up nearly every record, and two lookups with the default (SipHash)
/// hasher cost more than the stemming they saved (#274).
#[derive(Clone, Copy, Default)]
pub struct StopWordsAndStems;

impl TokenFilter for StopWordsAndStems {
    type Tokenizer<T: Tokenizer> = CachedStemmerFilter<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> CachedStemmerFilter<T> {
        CachedStemmerFilter { inner: tokenizer }
    }
}

#[derive(Clone)]
pub struct CachedStemmerFilter<T> {
    inner: T,
}

impl<T: Tokenizer> Tokenizer for CachedStemmerFilter<T> {
    type TokenStream<'a> = CachedStemmerStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        CachedStemmerStream {
            tail: self.inner.token_stream(text),
            stemmer: frostem::Stemmer::new(frostem::Algorithm::English),
        }
    }
}

pub struct CachedStemmerStream<T> {
    tail: T,
    stemmer: frostem::Stemmer,
}

impl<T: TokenStream> TokenStream for CachedStemmerStream<T> {
    fn advance(&mut self) -> bool {
        loop {
            if !self.tail.advance() {
                return false;
            }
            let stemmer = &self.stemmer;
            let token = self.tail.token_mut();
            if token.text.len() > STEM_CACHE_MAX_WORD {
                let stem = stemmer.stem(&token.text).into_owned();
                token.text = stem;
                return true;
            }
            let keep = WORDS.with(|cache| {
                let mut cache = cache.borrow_mut();
                match cache.get(token.text.as_str()) {
                    Some(None) => return false,
                    Some(Some(stem)) => {
                        if *stem != token.text {
                            token.text.clear();
                            token.text.push_str(stem);
                        }
                        return true;
                    }
                    None => {}
                }
                if cache.len() >= STEM_CACHE_ENTRIES {
                    cache.clear();
                }
                if is_stop_word(&token.text) {
                    cache.insert(token.text.clone(), None);
                    return false;
                }
                let stem = stemmer.stem(&token.text).into_owned();
                cache.insert(std::mem::replace(&mut token.text, stem.clone()), Some(stem));
                true
            });
            // A stop word is dropped and its position left unused, as
            // Tantivy's StopWordFilter leaves it.
            if keep {
                return true;
            }
        }
    }

    fn token(&self) -> &Token {
        self.tail.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.tail.token_mut()
    }
}

/// Register the Chronik text analyzer on a Tantivy index.
///
/// Must be called on every `Index` instance — both at index time and at
/// query time — so that the same analyzer is used for tokenizing documents
/// and queries. Tantivy indexes don't persist tokenizer registrations.
pub fn register_analyzer(index: &Index) {
    index.tokenizers().register(ANALYZER_NAME, build_analyzer());
}

/// Check if a query text produces any tokens after analysis.
/// Returns false if all terms are stop words (e.g., "the is a").
pub fn has_tokens(text: &str) -> bool {
    let mut analyzer = build_analyzer();
    let mut stream = analyzer.token_stream(text);
    stream.advance()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_analyzer_stems_english() {
        let mut analyzer = build_analyzer();
        let mut stream = analyzer.token_stream("running shoes batteries");
        let mut tokens = Vec::new();
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
        // "running" -> "run", "shoes" -> "shoe", "batteries" -> "batteri"
        assert_eq!(tokens, vec!["run", "shoe", "batteri"]);
    }

    #[test]
    fn test_analyzer_removes_stop_words() {
        let mut analyzer = build_analyzer();
        let mut stream = analyzer.token_stream("the quick brown fox is very fast");
        let mut tokens = Vec::new();
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
        // "the", "is", "very" removed
        assert_eq!(tokens, vec!["quick", "brown", "fox", "fast"]);
    }

    #[test]
    fn test_analyzer_lowercases() {
        let mut analyzer = build_analyzer();
        let mut stream = analyzer.token_stream("Leather SOFA");
        let mut tokens = Vec::new();
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
        assert_eq!(tokens, vec!["leather", "sofa"]);
    }

    #[test]
    fn test_stop_word_only_query_produces_empty() {
        let mut analyzer = build_analyzer();
        let mut stream = analyzer.token_stream("the is a");
        let mut tokens = Vec::new();
        while stream.advance() {
            tokens.push(stream.token().text.clone());
        }
        assert!(tokens.is_empty(), "All stop words should be removed");
    }


    /// The cache changes nothing: every token, position and offset is what
    /// Tantivy's own stop-word filter and English stemmer give, first sight or
    /// cached, short word or long, stop word or not.
    #[test]
    fn cached_words_match_tantivy_filters() {
        let reference = || {
            let stop: Vec<String> = ENGLISH_STOP_WORDS.iter().map(|s| s.to_string()).collect();
            TextAnalyzer::builder(SimpleTokenizer::default())
                .filter(LowerCaser)
                .filter(tantivy::tokenizer::StopWordFilter::remove(stop))
                .filter(tantivy::tokenizer::Stemmer::new(tantivy::tokenizer::Language::English))
                .build()
        };
        let cached = || build_analyzer();
        let tokens = |mut a: TextAnalyzer, text: &str| {
            let mut out = Vec::new();
            let mut s = a.token_stream(text);
            while s.advance() {
                let t = s.token();
                out.push((t.text.clone(), t.position, t.offset_from, t.offset_to));
            }
            out
        };
        let text = "Connection connections connected CONNECTING charging charges caching \
                    generously generalization ponies caresses sky skies dying lying \
                    Running runs ran a1b2c3 x 2025-09-23T00:00:01Z The IS a An THE \
                    the and to of in for is on that by this with it from as be at \
                    abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzations \
                    conditionalizationsconditionalizations relational rational";
        // Twice in a row: the second pass is served from the cache.
        for _ in 0..2 {
            assert_eq!(tokens(cached(), text), tokens(reference(), text));
        }
    }

    /// Past a full cache (it starts over) stop words are still dropped and
    /// stems still right.
    #[test]
    fn cached_words_survive_a_full_cache() {
        let stop: Vec<String> = ENGLISH_STOP_WORDS.iter().map(|s| s.to_string()).collect();
        let mut reference = TextAnalyzer::builder(SimpleTokenizer::default())
            .filter(LowerCaser)
            .filter(tantivy::tokenizer::StopWordFilter::remove(stop))
            .filter(tantivy::tokenizer::Stemmer::new(tantivy::tokenizer::Language::English))
            .build();
        let mut cached = build_analyzer();
        let mut text = String::new();
        for i in 0..(STEM_CACHE_ENTRIES + 5_000) {
            text.push_str(&format!("the connecting{i} and runs "));
        }
        let all = |a: &mut TextAnalyzer| {
            let mut out = Vec::new();
            let mut s = a.token_stream(&text);
            while s.advance() {
                out.push((s.token().text.clone(), s.token().position));
            }
            out
        };
        assert_eq!(all(&mut cached), all(&mut reference));
    }

    #[test]
    fn test_register_on_index() {
        let schema = tantivy::schema::Schema::builder().build();
        let index = Index::create_in_ram(schema);
        register_analyzer(&index);
        // Verify the tokenizer is registered by trying to get it
        let tokenizer = index.tokenizers().get(ANALYZER_NAME);
        assert!(tokenizer.is_some(), "Analyzer should be registered");
    }
}
