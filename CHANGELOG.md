# Changelog

## v0.7.0

- Add NFC-normalized literal search and stable ranked IDs.
- Recognize deletion bitmaps when cleaning up an index directory.

## v0.6.0

- Add optional character n-grams to named indexes. Set `ngram_min` and `ngram_max` together at build time. Both default to zero. Existing v0.4.3 indexes retain word search without rebuilding.
- Boost nearby Chinese terms in persistent search. Phrase matches must satisfy the word query. When phrase or n-gram results contribute, scores use weighted reciprocal rank fusion. Recheck score thresholds before upgrading.
- Scope named indexes to each DuckDB database instance and serialize competing registrations and writes. Only the first registered database per process can read source tables. Other instances can load and search saved indexes.
- Check directory contents and index identity before clearing a rebuild target. Use dedicated paths and back up indexes before rebuilding.
- Add SQL regression coverage for substring recall, phrase ranking, reloads, concurrent loads and database isolation.
