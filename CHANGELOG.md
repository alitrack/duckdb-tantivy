# Changelog

## Unreleased

- Support Han terms containing ASCII letters or digits, add `tantivy_index_tokens` and a DuckDB term-table import script.

- Add optional `user_terms` for Chinese persistent indexes. The schema retains the terms for queries, snippets and incremental updates.

- Breaking SQL change. Rename `stem(word, language)` to `tantivy_stem(word, language)` so the official FTS extension can load in either order. Migrate Tantivy calls before using both extensions. The [migration guide](README.md) includes a session-only fallback for installations without FTS. The rename alone requires no index rebuild.

## v0.7.0

- Add NFC-normalized literal search and stable ranked IDs.
- Recognize deletion bitmaps when cleaning up an index directory.

## v0.6.0

- Add optional character n-grams to named indexes. Set `ngram_min` and `ngram_max` together at build time. Both default to zero. Existing v0.4.3 indexes retain word search without rebuilding.
- Boost nearby Chinese terms in persistent search. Phrase matches must satisfy the word query. When phrase or n-gram results contribute, scores use weighted reciprocal rank fusion. Recheck score thresholds before upgrading.
- Scope named indexes to each DuckDB database instance and serialize competing registrations and writes. Only the first registered database per process can read source tables. Other instances can load and search saved indexes.
- Check directory contents and index identity before clearing a rebuild target. Use dedicated paths and back up indexes before rebuilding.
- Add SQL regression coverage for substring recall, phrase ranking, reloads, concurrent loads and database isolation.
