# Tantivy fork

Chronik builds against a fork of Tantivy, not the crates.io release:
branch `chronik` of <https://github.com/lspecian/tantivy>, pinned by commit in
the `[patch.crates-io]` section of the workspace `Cargo.toml`. All nine
crates of the Tantivy workspace that Chronik's lock file holds (`tantivy`,
`tantivy-bitpacker`, `-columnar`, `-common`, `-query-grammar`, `-sstable`,
`-stacker`, `-tokenizer-api`, `ownedbytes`) come from the same commit; patching
only `tantivy` would link two copies of the others.

## Why

Upstream is active (about 30 merges a month in 2026), but outside correctness
fixes for features its maintainers do not lean on can wait weeks for a
review. The fork lets Chronik carry such fixes now and drop each one when
upstream releases it.

## Rules

- **Track upstream.** The branch is an upstream release tag plus a short
  list of patches. On each upstream release, rebase the patches onto the new
  tag, run Tantivy's tests and Chronik's search tests, push, and move the pin.
- **Keep the index format.** Archives are Tantivy indexes. A patch that
  changes what is written ties every archive to the fork and needs a full
  `POST /admin/reindex`; prefer fixes at query time. A format change needs
  its own decision.
- **Send fixes upstream.** Each patch links its upstream issue or PR. A
  patch upstream has released is dropped at the next rebase.
- **Not published.** A git dependency needs no renamed crates. Publishing to
  crates.io would mean renaming all nine crates and owning them publicly;
  nothing in Chronik needs it (no Chronik crate is published).

## Patches on 0.27.0

| Patch | Upstream | What it fixes |
|---|---|---|
| Block-WAND bounds without fieldnorms (15 commits, cherry-picked) | issue #3230, PR #3236 (open) | Fields without fieldnorms, JSON fields among them, store zero block maxima; Block-WAND then skipped blocks holding real hits (a 50K-document repro visited 8 of 5,000 matches). Missing bounds are now worked out at query time, so existing archives are fixed without a reindex. Also fixes a panic in conjunctions on JSON numeric postings. |
| Exact phrases pruned from skip entries (2 commits, Chronik's own) | none yet | `PhraseWeight` had no `for_each_pruning`: a ranked phrase matched and scored every document even when none could beat the page. On fields without norms (the JSON field) a phrase's count is at most each term's frequency, which skip entries bound per block, so stretches that cannot place are passed without decoding. SearchBench top-100 `match_phrase` over 100M records: 84 → 11 ms. Query-time only. |
| Decoded sstable blocks kept between lookups (3 commits, Chronik's own) | none yet | A term lookup in an sstable dictionary decompresses its block (zstd) and decodes every key and value up to its own: about half the CPU of a repeated term query over Chronik's archives. `tantivy_sstable::set_block_cache_bytes` (off by default; Chronik sets `CHRONIK_SEARCH_TERM_BLOCK_CACHE_BYTES`, 256 MB) keeps a block decoded once a third lookup reads it, in one process-wide cache, and `get`, `term_ord`, `term_ord_or_next`, `ord_to_term`, `term_info_from_ord` binary-search it. Third use, not first: a query reads its terms' blocks about twice, and decoding whole blocks inside a cold query cost it 5%. 100M records on local disk: hot geomean 69 → 61 ms, cold 172 → 167 ms. Query-time only; the fork's test `cached_lookups_answer_as_uncached` compares every lookup with the uncached path. |
| Columns of files read by range opened lazily (2 commits, Chronik's own) | none yet | Opening a fast-field column read all of it (`DynamicColumnHandle::open` → `read_bytes`): on an archive read by range from S3, ranking a page of hits fetched every segment's timestamp and offset columns whole (1.2 GB of the 1.5 GB a one-term ranked search over 1B records read). A `FileHandle` that says `reads_by_range` now gets columns whose packed values are fetched as rows are read, in 64 KB chunks the column keeps (so a scan decodes from memory and holds at most what the eager reader held), for the bitpacked, linear and blockwise-linear codecs; a string column opens its dictionary on its slice. The column index (which rows have a value) is still read on open. Files that do not say so (local, in memory) are unchanged. 1B records on SeaweedFS, 77 SearchBench queries cold: 115.5 → 57.5 GB read, ranked and keyword queries 3–8x fewer bytes. Tests `read_by_range_matches_the_eager_reader`, `columns_of_a_file_read_by_range`. |
| Automaton walks warmed with the caller's executor (2 commits, Chronik's own) | none yet | `AutomatonWeight::scorer` (fuzzy, regex and wildcard queries) walks the term dictionary and reads each matching term's postings synchronously: over an archive read by range, every dictionary block and posting list waited for its own GET (a fuzzy query at distance 2 over 16 archives of 62M records did not finish in 10 s, at under half a core). `AutomatonWeight::warm` fetches the dictionary blocks the automaton can reach (`sstable::Dictionary::warm_blocks_for_automaton`, holes under 256 KB fetched with them: under 4 MB, as Tantivy merges ranges, a distance-2 walk fetched a path's whole dictionary, its blocks being a few hundred KB apart) and then the matching postings, 32 reads at once, waiting with an executor the caller passes; the pass over the dictionary between the two waits runs on the caller's thread, so a block evicted in between is read synchronously outside any executor (inside one, it panicked). `FuzzyTermQuery::specialized_weight` is public so a caller can warm it. Chronik wraps automaton weights in `warmup::WarmedAutomatonWeight`, warmed only on archives read by range. Fuzzy distance 2 on 1B records: timeout → 1.6 s. Tests (Chronik) `automaton_walks_wait_for_no_read_once_warmed`, `a_fuzzy_warm_up_fetches_a_fraction_of_the_dictionary`; (sstable) `warm_blocks_for_automaton_fetches_what_the_walk_reads_and_little_else`. |
| Exact token totals in merges with deletes (1 commit, Chronik's own) | none yet | A merge of segments with deleted documents estimated each field's token total (from rounded fieldnorms, or scaled by the share of alive documents) instead of counting it, so the merged segment held a different total than one indexed from the same documents, and BM25, which divides it by the document count for the average field length, scored their documents a float step apart. Archives merged from the hot index's segments always merge with deletes (records outside the range); across their archives equal texts then scored differently, and "equal scores rank newest first" returned older records first (SearchBench Q41 and Q42 at 100M). Fields with term frequencies now sum the alive documents' frequencies: one more pass over the postings of segments with deletes. Fork test `test_merge_with_deletes_counts_alive_tokens_exactly`; Chronik `a_hot_range_counts_the_tokens_of_long_records`. |

Chronik's remote archive files (`RemoteFile` in `crates/chronik-storage/src/remote_archive.rs`) say `reads_by_range`.

Chronik relies on the first two in `RankCollector::collect_segment`
(`crates/chronik-search/src/ranking.rs`), which prunes with
`Weight::for_each_pruning`. `score_gated_ranking_matches_ranking_every_document`
covers JSON-field queries and fails against upstream 0.27.0
(`json_union limit=1`). Its `json_phrase_*` and `filter_phrase` cases cover the phrase pruning; the fork's own test is `phrases_without_norms_pass_what_cannot_place`.

Not carried: PR #3231 (conjunction pruning bounds, same author) rewrites the
same bound code as #3236 in a different way; the two do not combine without
redesigning it.

## Rebasing

```bash
cd ../tantivy                       # clone of the fork, remote `upstream` = quickwit-oss/tantivy
git fetch upstream --tags
git checkout -b chronik-<new> <new-tag>
git cherry-pick <patches still unreleased upstream>
cargo test --release --lib          # 2 should_panic tests in disjunction fail in release builds upstream too
git push origin chronik-<new>
# in chronik-stream: set rev = "<commit>" on all nine entries, then
cargo update -w && cargo test -p chronik-search --lib
```
