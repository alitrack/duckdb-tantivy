# duckdb-tantivy

A native Rust [DuckDB](https://duckdb.org) loadable extension that adds **BM25
full-text search** (via [tantivy](https://github.com/quickwit-oss/tantivy))
plus **tokenization** and **Snowball stemming** — written against the C
Extension API (ABI v1.2.0) through
[quack-rs](https://github.com/tomtom215/quack-rs). No VGI, no Arrow IPC, no
JSON shims: table functions bind to real tables and stream real columns.

**v0.8.0 — breaking SQL change.** This release uses `tantivy_stem` so that DuckDB's
`fts` extension can own `stem` in either load order. Versions up to v0.7.0 use
`stem`. Before upgrading, identify calls in queries, macros and stored views.
Migrate Tantivy calls to `tantivy_stem` when deploying the new binary and rebuild
those views. Leave FTS calls unchanged. With both extensions loaded, unqualified
`stem` invokes FTS and can change results, especially for Chinese.

From the repository root, scan a database before upgrading (DuckDB 2.0.1).

```sh
duckdb -no-agent -readonly -bail app.duckdb < scripts/audit_stem.sql
```

This read-only text search lists candidate views, scalar macros and table macros.
Check each definition manually. SQL literals and FTS-generated macros can match.
Keep FTS calls intact. Check application SQL and indirect callers separately.
For example, if a view calls a macro that calls `stem(x, 'zh')`, only the macro
may appear. FTS rejects `zh` in DuckDB 2.0.1. Update that macro to call
`tantivy_stem(x, 'zh')` and test the view in a fresh connection. An empty list
does not guarantee migration is complete.

For a legacy session using *only* this build of Tantivy, after loading it and
checking that `stem` is unused, you can temporarily restore the old spelling.
Do not use this macro in a connection that loads FTS.

```sql
CREATE TEMP MACRO stem(w, lang) AS tantivy_stem(w, lang);
```

To roll back, restore the previous binary and SQL together and isolate FTS.
Run `bash tests/fts_coexist.sh /path/to/tantivy.duckdb_extension /path/to/fts.duckdb_extension`
with trusted local binaries to check both orders.

**v0.8.0** adds persisted per-index Chinese business terms (`user_terms`),
`tantivy_index_tokens` for analyzer inspection, and the `stem` → `tantivy_stem`
rename for coexistence with DuckDB's `fts` extension.
The preceding v0.7.0 added NFC literal matching and stable ranked IDs.
v0.6.0 introduced optional character n-grams, Chinese phrase ranking and
database-local index registries. See the [changelog](CHANGELOG.md).
DuckDB C Extension API v1.2.0; artifacts are **unsigned** (load with
`duckdb -unsigned`).

## Function surface

| Function | Description |
|---|---|
| `bm25_search(table, query, [id_column := ''], [text_column := 'body'], [language := 'english'], [top_k := 100])` | BM25 search over a table → `doc_id BIGINT, score DOUBLE` |
| `tantivy_create_index(name, table, [id_column := ''], [text_column := 'body'], [language := 'english'], [path := ''], [ngram_min := 0], [ngram_max := 0], [store_body := false], [user_terms := ''], [extra_fields := ''], [writer_heap_mb := 0], [writer_threads := 0])` | Build a **persistent** on-disk (mmap-backed) index `name` from a table and register it in the current database → `name, path, docs, language`. V3: `extra_fields := 'title, abstract'` indexes extra text columns as their own fields (v0.4.0). `writer_*` size the indexing pool (0 = auto: one thread per core, capped at 8, 15 MB each) |
| `SET tantivy_default_language = 'chinese'` / `SET tantivy_default_top_k = 50` | Session-scope SQL knobs: defaults for the `language` / `top_k` parameters when omitted (explicit args win; `RESET` restores) |
| `tantivy_search_index(name, query, [top_k := 10], [mode := 'default'])` | BM25 search against a registered persistent index → `doc_id BIGINT, score DOUBLE`. Chinese phrase and optional n-gram matches can change ranking and scores. |
| `tantivy_rrf_hybrid(fts_name, fts_query, vec_dir, vec_query_json, [rrf_k := 60], [top_k := 10], [vec_fetch := 50])` | **Hybrid search**: Reciprocal Rank Fusion of BM25 with a turbovec IVF index (`vec_dir` = `turboquant_build_ivf` output dir; loads its `index.tv` via the same crates.io turbovec crate duckdb_turbovec uses — no format glue). Both sides index the SAME ids. → `doc_id, rrf_score, fts_rank, vec_rank, fts_score, vec_score` (full explainability). Dual-hit docs outrank one-sided champions. **Benchmark** (90,050 docs, 64-dim, 10 topics x 5 planted): recall@10 — FTS-only 0.50, vec-only 1.00, **hybrid 1.00**; on paraphrase queries where FTS scores zero (0/10 topics), the vector side rescues 10/10 — the hybrid value proposition, ~7 ms/query amortized. |
| `tantivy_stats(name, query)` | **Pre-execution cost estimate** for `tantivy_search_index` (duckdb-dryrun style): tokenize the query with the index's own chain, read per-segment term doc-frequencies, and report what a search WOULD touch — `num_docs, segments, query_terms, estimated_postings_bytes, total_index_bytes, estimated_max_candidates, confidence, notes`. Never decodes postings, never scores. Absent terms report 0 bytes with `confidence = high` (AND short-circuits); postings bytes are a doc_freq × 8 approximation flagged in `notes` with `confidence = medium` (tantivy 0.24 exposes no per-term byte size). ~2 ms on a 20k-doc index. |
| `tantivy_list()` | The registered persistent indexes → `name, path, docs, language` (v0.3.0) |
| `tantivy_save_index(name, [path := ''])` | Copy a registered index's directory to `path` (or report where it lives without `path`) → `name, path, docs` (v0.3.0) |
| `tantivy_load_index(name, path := '...')` | Open a previously saved index directory (from any process) read-only and register it under `name` — `path` is a named parameter (style-consistent with `save`) but **required** → `name, path, docs, language` (v0.3.0) |
| `tantivy_terms(table, [text_column := 'body'])` | Raw-term (unstemmed, lowercased) dictionary of the table → `term VARCHAR, df BIGINT`. Document-frequency per term; the correction-space dictionary for typo-tolerance macro layers. |
| `supported_languages()` | The 18 Snowball languages tantivy can stem, plus `chinese (jieba)` |
| `tokenize(text)` / `tokenize(text, language)` | Tokenize (+ stem if language given) → `VARCHAR[]`. `language := 'chinese'` (alias `zh`) uses jieba word segmentation instead of Snowball |
| `tantivy_stem(word, language)` | Snowball-stem a single word (`chinese`/`zh`: no stemmer, returns the original word unchanged — 中文无词干，恒等返回原词，不拆分、不插入空格) |
| `bm25_score(doc, query)` / `bm25_score(doc, query, language)` | BM25 score of one doc against a query |
| `tantivy_version()` | Version string of the embedded tantivy |
| `tantivy_snippet(name, query, text)` | Highlighted ~150-char fragment of `text` for `query`, using the persistent index `name`'s corpus statistics and its own tokenizer (Snowball/jieba). Markers `[HIGHLIGHT]`/`[/HIGHLIGHT]`; no-match → leading fragment unhighlighted; unknown index / bad query / over-length → NULL (COALESCE if needed). `SELECT tantivy_snippet('idx','quantum computing', body) FROM docs JOIN tantivy_search_index('idx','quantum computing') USING (doc_id)` is the RAG pattern. |

`top_k` is named `top_k` (not `limit`): `limit` is a reserved SQL keyword and
cannot appear as a named-argument name.

## Example

```sql
CREATE TABLE docs(doc_id BIGINT, body VARCHAR);
INSERT INTO docs VALUES (0, 'the cat sat'), (1, 'a cat here'), (2, 'the dog barked');

LOAD 'tantivy.duckdb_extension';        -- add -unsigned to the duckdb CLI

SELECT * FROM bm25_search('docs', 'cat');
-- doc_id | score
--       1 | 0.92...
--       0 | 0.92...

SELECT * FROM bm25_search('docs', 'cat', top_k := 1);
SELECT tokenize('Running quickly');          -- [running, quickly]  (no stem)
SELECT tokenize('Running quickly','english');-- [run, quick]
SELECT tantivy_stem('cats','english');               -- cat
SELECT bm25_score('the cat sat','cat');      -- 0.28...
```

## Chinese tokenization (jieba)

`language := 'chinese'` (aliases `zh`, `中文`; case-insensitive) routes
indexing and queries through **jieba** word segmentation instead of the
Snowball stemmer — there are no Chinese word stems, so the pipeline is
*segment + lowercase only*. Mixed Chinese/English text works: Han runs are
segmented into words, Latin/digit runs pass through lowercased (`iPhone` →
`iphone`), and the normal conjunctive (AND) query semantics apply to the
segmented terms.

```sql
CREATE TABLE zh_docs(doc_id BIGINT, body VARCHAR);
INSERT INTO zh_docs VALUES
  (0, '苹果发布了新款手机'),
  (4, '苹果 苹果 股票 苹果');

SELECT * FROM bm25_search('zh_docs', '苹果', language := 'chinese');
-- doc_id | score
--      4 | ...   -- 3 occurrences rank above doc 0's single occurrence

SELECT tokenize('浙江大学邱建 crater 星系团', 'chinese');
-- [浙江大学, 邱建, crater, 星系团]   (jieba words, not per-character)

SELECT bm25_score('苹果发布了新款手机', '苹果', 'chinese');  -- > 0
SELECT language := 'zh'  -- alias, identical behaviour to 'chinese'
```

`supported_languages()` lists it as `chinese (jieba)`. Note that
`tantivy_terms` is language-agnostic (it uses the non-stemming default
analyzer), so for CJK it surfaces whole contiguous Han runs as surface terms —
use `bm25_search`/`tokenize` with `language := 'chinese'` when you need
word-level Chinese terms.

### Word matching for Chinese queries (since v0.4.1)

tantivy's `QueryParser` splits a query on **whitespace**, then runs each word
through the field's tokenizer. A Chinese question has no spaces, so the whole
question is one word; jieba then splits it into several tokens at *consecutive
positions*, which the parser turns into a **phrase** query requiring adjacency.
Before v0.4.1 that meant:

```sql
-- doc: '供应商 供应商编码 付款条件 采购员 统一社会信用代码'
SELECT * FROM bm25_search('cards', '供应商付款条件', language := 'chinese');  -- 0 rows (phrase)
SELECT * FROM bm25_search('cards', '供应商 付款条件', language := 'chinese'); -- 1 row  (AND of terms)
```

Every caller had to pre-segment with `tokenize(q,'chinese')` and join with
` OR ` to get recall at all. Since v0.4.1 the extension does that itself: a
whitespace-free CJK run is segmented with the same jieba chain the index uses
and the pieces are OR-joined **inside one parenthesis group**, so the group as
a whole still ANDs with the rest of the query:

```sql
SELECT * FROM bm25_search('cards', '供应商付款条件', language := 'chinese');
-- 1 row: the run expands to (供应商 OR 付款条件)
SELECT * FROM bm25_search('cards', '供应商 库存', language := 'chinese');
-- 0 rows: two whitespace-separated words keep AND semantics (no doc has both)
```

Same analysis applies to `tantivy_search_index`, `tantivy_snippet` and
`bm25_score`. Two consequences worth knowing:

- **Recall-oriented trade-off.** `(a OR b)` also matches a card that carries
  only one of the fragments (`统一社会信用代码` → `统一|社会|信用|代码` matches a
  card holding `信用额度`). That is the same trade-off that made OR-joined
  queries score best in the BKN concept-retrieval spike (MRR 0.852 vs 0.820 for
  substring LIKE), just now without a caller-side workaround.
- **Escape hatch.** If you want the old phrase behaviour, pass the query with an
  explicit quoted phrase or pre-segment yourself and keep the terms
  space-separated (AND).

To rebuild and re-verify the whole chain from scratch (offline, rebuild + stamp + full test suite + Chinese assertions, exit 0 = all green):

```sh
bash scripts/run_chinese_e2e.sh
```

## Persistent named indexes

`bm25_search` builds a temporary RAM index on each call. A named native
index stores a snapshot on disk and can serve repeated searches.

### Chinese retrieval in v0.6.0

```sql
CREATE TABLE zh_demo AS SELECT 1 AS id, '苹果手机' AS body;
SELECT * FROM tantivy_create_index('zh_demo', 'zh_demo', id_column := 'id',
  text_column := 'body', language := 'chinese', ngram_min := 2, ngram_max := 3);
SELECT doc_id FROM tantivy_search_index('zh_demo', '果手'); -- 1
```

Character n-grams can recover substrings across word boundaries. They add
indexing and storage costs. Both bounds default to zero (disabled). To enable
them, set `1 <= ngram_min <= ngram_max <= 5` when building the index.
Existing v0.4.3 indexes load without n-grams. Rebuild to add the field.

### Per-index Chinese terms (unreleased)

```sql
CREATE TABLE notes AS SELECT * FROM (VALUES
    (1, '非小细胞肺癌患者'), (2, '小细胞肺癌患者'), (3, '肺癌筛查')
) AS t(id, body);
SELECT * FROM tantivy_create_index('clinical', 'notes', id_column := 'id',
    language := 'chinese', user_terms := '非小细胞肺癌,小细胞肺癌');
SELECT * FROM tantivy_search_index('clinical', '非小细胞肺癌'); -- id 1 only
```

Terms become single BM25 tokens in the body and extra fields. Matching proceeds left to right, taking the longest term at each start. Jieba segments the gaps. A search for `肺癌` can therefore miss a longer term. For substring search, enable n-grams and stored text at creation and use `mode := 'exact'`. With n-grams enabled, default ranking can also include partial matches.

Supply up to 1,024 distinct comma-separated terms (32,768 UTF-8 bytes total). After trimming and NFC normalization, each must contain 2–13 characters, including at least one Han character (U+3400–4DBF or U+4E00–9FFF). ASCII letters and digits are also accepted. ASCII case is ignored. At an ASCII end of a term, an adjacent ASCII letter, digit or underscore blocks the match. For example, `HER2阳性` matches `her2阳性患者` but does not form a single term in `XHER2阳性`. Mixed lists use the v2 tokenizer key. Han-only lists retain v1. Empty string, NULL or omission keeps the default analyzer. The canonical list is visible in the index schema and follows the index on reload and update. Rebuild to change it. Keep a separate old index for rollback to an earlier extension. `tokenize` and temporary `bm25_search` continue to use their original analyzers.

To import a vocabulary from a table, run the following in the DuckDB CLI from the repository root. In another client, execute the contents of `scripts/import_terms.sql` on the same connection in place of `.read`. Stop on errors. The script resets the previous variable, checks table shape and size, and leaves character and duplicate validation to index creation.

```sql
CREATE TABLE business_terms(term VARCHAR);
INSERT INTO business_terms VALUES ('HER2阳性'), ('非小细胞肺癌');
.read scripts/import_terms.sql
SELECT * FROM tantivy_create_index('med', 'notes', id_column := 'id',
    language := 'zh', user_terms := getvariable('tv_terms'));
SELECT * FROM tantivy_index_tokens('med', 'HER2阳性患者') ORDER BY ordinal;
```

`tantivy_index_tokens(name, text)` returns a one-based `ordinal` and a `token` for each term produced by the registered body analyzer. It accepts one input string up to 16 MiB. Empty input produces no rows. Unknown indexes, NULL and embedded NUL raise errors. It shows token boundaries and case normalization before query expansion or ranking. Changing the source table has no effect until you import again and rebuild.

### Literal search (native persistent indexes)

```sql
SELECT * FROM tantivy_create_index('literal_zh', 'zh_demo', id_column := 'id',
  text_column := 'body', language := 'chinese', ngram_min := 2, ngram_max := 3,
  store_body := true);
SELECT * FROM tantivy_search_index('literal_zh', '果手', mode := 'exact', top_k := 10);
```

`store_body` requires n-grams. It keeps a recoverable copy of the NFC-normalized
primary text in the index. Allow for extra disk space and protect the directory
and its backups like the source data. Rebuild to opt in. Existing indexes still
support default ranked search. New indexes also store a fast ID column for
stable Top K selection. Fusion retains full rankings.

`exact` matches case-sensitive NFC substrings including whitespace and punctuation
in the primary body only. It rejects empty queries and field boosts. Results have
score 1 and ascending signed document IDs. Shorter queries than the minimum gram
scan live entries. Longer queries use necessary grams and check the stored text
before accepting a hit. No fixed candidate window limits recall.

### Ranked search

For Chinese indexes, 2–10 CJK pieces trigger a body phrase query with slop 1.
Only word matches qualify for a phrase boost. N-grams can add candidates.
When either extra query returns hits, reciprocal rank fusion sums
`weight / (60 + rank)` using one-based ranks, with weights 1 for words,
2 for phrases and 1 for n-grams. Otherwise scores retain their BM25 scale.
Use unique, stable document IDs. Revisit any fixed score thresholds on upgrade.


### Functions

| Function | Returns |
|---|---|
| `tantivy_create_index(name, table, [id_column := ''], [text_column := 'body'], [language := 'english'], [path := ''], [ngram_min := 0], [ngram_max := 0], [store_body := false], [user_terms := ''], [extra_fields := ''], [writer_heap_mb := 0], [writer_threads := 0])` | `name, path, docs, language` |
| `tantivy_upsert_index(name, delta_table, [id_column := ''], [text_column := 'body'], [extra_fields := ''], [writer_heap_mb := 0], [writer_threads := 0])` | `name, path, docs, language` |
| `tantivy_remove_index(name, ids_table, [id_column := ''], [writer_heap_mb := 0], [writer_threads := 0])` | `name, path, docs, language` |
| `tantivy_search_index(name, query, [top_k := 10], [boosts := ''])` with `boosts := 'title:2.0'` | per-query field boosts (V3) |
| `tantivy_search_index(name, query, [top_k := 10], [mode := 'default'])` | `doc_id BIGINT, score DOUBLE` |
| `tantivy_stats(name, query)` | `num_docs, segments, query_terms, estimated_postings_bytes, total_index_bytes, estimated_max_candidates, confidence, notes` |
| `tantivy_save_index(name, [path := ''])` | `name, path, docs` |
| `tantivy_load_index(name, path := '...')` | `name, path, docs, language` |
| `tantivy_list()` | `name, path, docs, language` |

- **Index build parallelism**: the bulk writers (`tantivy_create_index`,
  `tantivy_upsert_index`, `tantivy_remove_index`) size tantivy's indexing pool from
  `writer_threads` / `writer_heap_mb`. Both default to 0 = auto: one thread per
  available core, capped at tantivy's own limit of 8, with 15 MB of heap per thread
  (so a 2-core box asks for 30 MB, an 8-core box for 120 MB — low-spec machines stay
  small). Before this, the fixed 15 MB budget sat exactly on tantivy's
  `MEMORY_BUDGET_NUM_BYTES_MIN`, which silently collapsed the pool to a single
  thread. Impossible combinations are reported as errors, never silently clamped:
  `writer_threads := 8` needs `writer_heap_mb >= 120`.

- `tantivy_create_index` registers a snapshot in the current database.
  Use a dedicated directory. Rebuilding clears the previous files after
  checking directory contents and index ownership. Back up the index first.
  Default location: `$TANTIVY_INDEX_DIR/<name>`,
  else `.tantivy_index/<name>` in the working directory.
- `tantivy_upsert_index` and `tantivy_remove_index` are the incremental
  write path — the "half-live" updates for an existing persistent index, so
  you can reflect small table deltas **without a full rebuild** (rebuild cost
  is O(corpus); these are O(delta)).
  - `tantivy_upsert_index(name, delta_table, …)` reads rows from
    `delta_table`; for each row the existing doc with that `id_column` value
    is `delete_term`-ed first (tantivy upsert semantics — no shadowing, the
    old text is genuinely removed), then the fresh `text_column` (plus any
    `extra_fields`) is added. New ids are simply added.
  - `tantivy_remove_index(name, ids_table, id_column)` deletes the docs whose
    ids appear in `ids_table` (a table with one column).
  - Both return the post-update summary (`name, path, docs, language`) and
    the next `tantivy_search_index` sees the change immediately.
  - The delta tables are DuckDB tables, not index names — the `name` arg is
    the already-registered index to mutate.
  - Native only: on wasm32 the index lives in a RAM directory with no fs to
    reopen from, so these are not registered there (same treatment as
    `tantivy_rrf_hybrid`).

- `tantivy_search_index` searches the snapshot without reading the source
  table. Ties are ordered by ascending document ID.
- `tantivy_save_index` copies the index directory to `path` — a full,
  loadable copy including the provenance sidecar — or, with no `path`, simply
  reports where the index lives. An existing, non-empty destination is
  refused (never an overwrite).
- `tantivy_load_index` opens a previously saved directory (created in any
  process) read-only and registers it under `name`. `path` is a named
  parameter (style-matched to `save`) but **required**: omitting it is a
  bind-time error.
- `tantivy_list` snapshots the database's registry, one row per registered
  index, sorted by name.

### Example: build → search → save → load in a fresh process

```sql
-- build once (default location: $TANTIVY_INDEX_DIR/<name>, else .tantivy_index/<name>)
SELECT * FROM tantivy_create_index('news', 'articles', id_column := 'id');

-- search any number of times — no rebuild, no table access
SELECT * FROM tantivy_search_index('news', 'crude oil', top_k := 20);
SELECT * FROM tantivy_list();

-- back it up / move it to another machine (or report where it lives)
SELECT * FROM tantivy_save_index('news', path := '/backup/news_index');

-- in a FRESH process (or under a new name): open it and search
SELECT * FROM tantivy_load_index('news_copy', path := '/backup/news_index');
SELECT * FROM tantivy_search_index('news_copy', 'crude oil', top_k := 20);
```

### Chinese (jieba)

```sql
CREATE TABLE zh_docs(doc_id BIGINT, body VARCHAR);
INSERT INTO zh_docs VALUES
  (0, '苹果发布了新款手机'),
  (4, '苹果 苹果 股票 苹果');

SELECT * FROM tantivy_create_index('zh', 'zh_docs', id_column := 'doc_id',
                                   language := 'chinese');
SELECT * FROM tantivy_search_index('zh', '苹果 股票');
-- doc_id | score
--      4 | ...   -- conjunctive (AND): only doc 4 contains both terms

-- in a fresh process (default dir: .tantivy_index/zh):
SELECT * FROM tantivy_load_index('zh2', path := '.tantivy_index/zh');
SELECT * FROM tantivy_search_index('zh2', '苹果 股票');  -- identical rows
```

### Persistent vs ephemeral — which to use

- **Use `bm25_search` (ephemeral)** for one-off or ad-hoc searches, for
  tables that change between queries (it always sees the current rows), or
  when you don't want to manage index names and files.
- **Use a persistent index** when you search the same corpus repeatedly (no
  per-query table scan or rebuild), when you need reproducible results across
  processes/machines (`save` → `load`), or when per-call rebuilds would hurt.
  Trade-off: an index is a *snapshot* — it does not see table changes made
  after the build. Use upsert, removal or a rebuild to refresh it.

### Database scope and persistence

- Connections to one DuckDB database instance share its registry. A second
  database in the same process has a separate registry and can load saved
  indexes under its own names. Only the first registered database in the
  process can read source tables through the dedicated connection. Use a
  separate process to build indexes from another database.
- Registry isolation does not isolate filesystem paths. Give each database
  a distinct index directory. There is no `tantivy_drop_index` function.
  Use a fresh name for a second load. Files persist across restarts.
- **Same corpus rules as `bm25_search`:** `id_column` must be castable to
  `BIGINT`; temporary tables and uncommitted transactions are not visible to
  the corpus read (session-connection limitation, see *Known limitations*
  below); 1,000,000-row + proportional text-bytes pre-flight cap; 16 MiB per
  text value.


### Historical performance on a synthetic corpus (before v0.6.0)

Fresh-process, release-build measurements on a 100k-row synthetic corpus
(`scripts/run_persistent_e2e.sh` step 6; in-suite smoke test
`persistent_index_100k_rows`):

- **Index build: ≈ 0.3–0.7 s** (0.3 s in our CI-class run, 0.7 s on the
  coordinator's WSL machine — machine-dependent).
- **Search: tens of ms per query** — two searches (top_k 100 / 1000) totaled
  ≈ 46 ms in our run, including the SQL round-trip; no table access, no
  rebuild.
- The persistence test compares results before and after reload. It checks
  BM25 parity when the extra queries are inactive and verifies fused scores
  separately for the Chinese phrase case.

These are order-of-magnitude smoke numbers on synthetic corpora, not a
benchmark; the test suite asserts generous bounds, not thresholds.

To rebuild and re-verify the persistent chain (offline, full suite +
cross-process save→load bit-identity diffs + 100k-row performance, exit 0 = all
green):

```sh
bash scripts/run_persistent_e2e.sh
```

## Hard limits (by design — they become clean SQL errors, never crashes or silent data loss)

| Limit | Value | Rationale |
|---|---|---|
| `top_k` range | `[1, 100000]` | above the cap, tantivy's top-N collector allocation (`2 × limit`) becomes a memory bomb; below 1 is a semantic error. Out-of-range values are rejected at bind time. |
| Rows indexed per `bm25_search` call | 1,000,000 (plus a proportional text-bytes cap) | the extension builds an in-RAM index per call; add a `WHERE` clause for larger tables |
| Per-text length | 16 MiB | one row cannot blow up tokenization |
| `tokenize` output per call | 1,000,000 elements | overflow is reported as an error, never as silent NULL rows |
| `tantivy_create_index` corpus | 1,000,000 rows (+ proportional text-bytes cap), same as `bm25_search` | enforced by the same pre-flight measurement before any row is copied; the index directory is wiped before a rebuild, never appended to |
| Index names | single identifier segment, `[A-Za-z_][A-Za-z0-9_-]*` ≤ 128 chars | names double as directory names — no separators, dots, or traversal |

## Known limitations

- **wasm builds: persistent named indexes are native-only.** The extension
  compiles for wasm32 (tantivy runs on its in-RAM directory), so `bm25_search`,
  `tantivy_terms`, the `tokenize`/`tantivy_stem`/`bm25_score` scalars, and `tantivy_stats`
  work in DuckDB-WASM — but `tantivy_create_index` with a `path`, and
  `tantivy_load_index`, return a clear error there (no filesystem, no mmap).
  wasm callers get an in-RAM ephemeral index instead.
- **Temporary tables and uncommitted transactions are not visible to
  `bm25_search`.** DuckDB's C-API table-function callbacks do not receive the
  caller's connection, so the extension queries the table through a
  connection it opens itself (on the same database instance). Temporary
  catalogs are per-connection, so `CREATE TEMP TABLE` results in
  "table does not exist". Permanent and attached tables work fine.
- **Auto row ids** (`id_column := ''`) are 0-based sequence numbers over the
  indexed rows *in table scan order* — they are not stable across table
  mutations or filters. Pass a real `id_column` when you need stable ids.
- The word query uses AND by default, with the Chinese segmentation rules
  described above. Optional n-grams can add substring matches.
- **Query text is escaped before parsing.** The query string is fed through
  `sanitize_query`, which backslash-escapes the tantivy query-parser
  metacharacters (`\ : ( ) + - ! = > < ~ * "`), so `bm25_search('docs',
  'e-mail: archos (40%)')` searches as plain words instead of raising a
  `BadQuery` syntax error. Field syntax and phrase quoting in queries are
  therefore not available by design.
- `id_column` must be castable to `BIGINT`; non-integer id columns are not
  supported.
- See [database scope and persistence](#database-scope-and-persistence)
  for multi-database and directory restrictions.
- The in-repo CI/release workflows build for `linux_amd64`, `osx_arm64`,
  `osx_amd64`, and `windows_amd64` (one native build per platform runner).
  Artifacts are **unsigned** (load with `duckdb -unsigned`); code-signing and
  community-registry publication are not set up yet.

## Building

The build delegates to [extension-ci-tools](https://github.com/duckdb/extension-ci-tools)
(vendored as the `extension-ci-tools` submodule), the same pipeline the other
DuckDB extensions use:

```sh
git submodule update --init --recursive   # first time only
make                # == make configure && make release
make test           # cargo unit tests + SQL-level e2e (LOADs the stamped extension)
make clean          # clean build/ + cargo clean
make clean_all      # clean + drop the configure venv
```

`make release` builds the cdylib with cargo and appends the 512-byte DuckDB
metadata footer, producing `build/release/tantivy.duckdb_extension`
(C_STRUCT, C-API floor `v1.2.0`, platform auto-detected by `make configure`).
`make test` mirrors it to `target/release/` and runs the cargo suite, which
compiles a bundled in-memory DuckDB and `LOAD`s the stamped artifact.

CI: `.github/workflows/ci.yml` builds and tests natively on `linux_amd64`,
`osx_arm64`, `osx_amd64`, and `windows_amd64` (the cargo e2e suite is skipped
on Windows, which compiles a bundled in-memory DuckDB from source).
`.github/workflows/release.yml` (on `v*` tags) builds the same matrix and
uploads the stamped `tantivy-<platform>.duckdb_extension` artifacts straight
to the GitHub Release. Neither workflow uses `upload-artifact`, so the shared
Actions artifact-storage pool is never touched. Artifacts are **unsigned**
(load with `duckdb -unsigned`).

### Manual (no make)

```sh
cargo build --release --bin append_metadata
cargo build --release --lib
./target/release/append_metadata \
  target/release/libtantivy.dylib \
  target/release/tantivy.duckdb_extension \
  --abi-type C_STRUCT --extension-version v0.6.0 \
  --duckdb-version v1.2.0 --platform osx_arm64
```

## License

MIT
