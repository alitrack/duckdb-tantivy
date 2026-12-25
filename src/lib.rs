// DuckDB loadable extension: BM25 full-text search, tokenization, and Snowball
// stemming, powered by tantivy.
//
// This file is a thin quack-rs binding layer over `search.rs` (a pure Rust
// search core with no DuckDB dependency). The search core offers an ephemeral
// RAM index per call (bm25_search, tantivy_terms, ...) and, since v0.3, named
// on-disk (mmap-backed) persistent indexes; this layer plumbs SQL inputs into
// it and returns vectors/hits back to DuckDB.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use libduckdb_sys::{
    duckdb_bind_info, duckdb_data_chunk, duckdb_data_chunk_get_size, duckdb_function_info,
    duckdb_init_info, duckdb_vector_size,
};
use quack_rs::connection::{Connection, Registrar};
use quack_rs::config_option::{ConfigOptionBuilder, ConfigOptionScope};
use quack_rs::data_chunk::DataChunk;
use quack_rs::error::ExtensionError;
use quack_rs::query::OwnedConnection;
use quack_rs::scalar::{
    ScalarFunctionBuilder, ScalarFunctionInfo, ScalarFunctionSetBuilder, ScalarOverloadBuilder,
};
use quack_rs::table::{BindInfo, FfiBindData, FfiInitData, InitInfo, TableFunctionBuilder};
use quack_rs::types::{LogicalType, TypeId};
use quack_rs::vector::{ListBuilder, VectorReader, VectorWriter};

mod search;
mod index_tokens;
#[cfg(target_arch = "wasm32")]
mod getrandom_custom;

// ─────────────────────────────────────────────────────────────────────────────
// Session connection — v0.1 single-database semantics, made loud & safe
//
// Table-function callbacks (bind/init/scan) have no `duckdb_connection` — the
// C API only hands them a client context, and C-API v1.2.0 provides no accessor
// from a client context back to its `duckdb_database`. The only handle to a
// database this extension sees is the entry point's `Connection`, so
// `bm25_search` runs SQL (`SELECT id, text FROM {table}`) through ONE dedicated
// `OwnedConnection` opened from the first `LOAD`'s database.
//
// Consequences, and how each is made safe (this was the P0 review finding):
//
//   * Only the first registration may run SQL on the dedicated connection.
//     All registrations can load/search their own persistent indexes.
//
//   * **Transaction visibility.** The dedicated connection has its own
//     transaction snapshot, so `bm25_search` does NOT see the caller's
//     uncommitted writes or temporary tables. Documented in the README; a real
//     fix also requires the caller-plan redesign above.
//
//   * **Re-entry.** A `bm25_search` reached *recursively* (e.g. through a view
//     whose definition calls `bm25_search`, while the outer search is already
//     querying the dedicated connection) would otherwise deadlock on the
//     session mutex or recurse to a stack overflow. A thread-local guard is set
//     while a query runs on the dedicated connection; a nested `bm25_search`
//     on the same thread sees it and returns a clear error instead.
// ─────────────────────────────────────────────────────────────────────────────

/// The one dedicated connection, opened from the first `LOAD`'s database.
static SESSION: OnceLock<Mutex<OwnedConnection>> = OnceLock::new();
static REGISTRATION: Mutex<()> = Mutex::new(());

/// Non-zero while the *current thread* is executing a query on the dedicated
/// connection. This is what makes re-entry detectable: a nested `bm25_search`
/// on the same thread (a view that calls `bm25_search`) reads this and bails
/// out with a clear error instead of deadlocking on the session mutex or
/// recursing to a stack overflow.
thread_local! {
    static IN_QUERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Why the dedicated connection could not be reached. Each maps to a distinct,
/// actionable SQL error message (see [`SessionError::message`]).
enum SessionError {
    /// A `bm25_search` is already running on this thread (re-entry via a view
    /// or nested table function).
    Reentrant,
    /// This database does not own the dedicated SQL connection.
    Unavailable,
}

impl SessionError {
    fn message(&self) -> &'static str {
        match self {
            Self::Reentrant => {
                "bm25_search: nested bm25_search detected (a view or table function is \
                 calling bm25_search while another bm25_search is executing on this \
                 thread); this is not supported"
            }
            Self::Unavailable => "tantivy: only the first database can read source tables; load a saved index or use a separate process",
        }
    }
}

/// Set/clear the thread-local re-entry mark. Owned by [`SessionConn`] so the
/// mark is set for exactly as long as the session lock is held and cleared on
/// drop (even across an early return or panic in the query closure).
struct ReentryMark;
impl ReentryMark {
    fn new() -> Self {
        IN_QUERY.with(|c| c.set(true));
        ReentryMark
    }
}
impl Drop for ReentryMark {
    fn drop(&mut self) {
        IN_QUERY.with(|c| c.set(false));
    }
}

/// Holds the session lock plus the re-entry mark for the current thread, both
/// for the struct's whole lifetime. A query reached from within this query
/// sees the mark (via [`session`]) and fails with [`SessionError::Reentrant`]
/// rather than deadlocking on the mutex.
struct SessionConn {
    con: MutexGuard<'static, OwnedConnection>,
    _mark: ReentryMark,
}

/// Reach the dedicated connection for a query, or a clear [`SessionError`].
/// The returned guard holds the session lock and sets the thread-local
/// re-entry mark until it is dropped.
fn session(db: &DatabaseState) -> Result<SessionConn, SessionError> {
    if !db.owns_session {
        return Err(SessionError::Unavailable);
    }
    if IN_QUERY.with(|c| c.get()) {
        return Err(SessionError::Reentrant);
    }
    let m = SESSION.get().ok_or(SessionError::Unavailable)?;
    // `.lock()` (not `try_lock`): cross-thread concurrency on the single
    // shared connection is serialized, preserving the pre-existing behaviour
    // (a second concurrent search waits for the first to release the lock).
    // Same-thread re-entry is already rejected above via the thread-local mark,
    // so we never block on a lock this thread already holds.
    let g = match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    Ok(SessionConn { con: g, _mark: ReentryMark::new() })
}

#[cfg(test)]
fn reentry_marked() -> bool {
    IN_QUERY.with(|c| c.get())
}

// ─────────────────────────────────────────────────────────────────────────────
// Database-local registry. Every registered function owns one Arc through
// DuckDB extra_info. No raw database handle or pointer identity survives LOAD.
//
// Lock discipline (deadlock-free by construction):
//   * the registry lock is held only long enough to clone/insert/collect
//     `Arc`s — never across a search, a build, or a file copy;
//   * the global lock order is session → build → registry. The search/list/
//     save/load paths never take the session lock,
//     so no lock cycle can form;
//   * `CREATE_INDEX_LOCK` serializes builds, mutations, loads and saves
//     so two concurrent builds of the same name cannot interleave in the
//     index directory.
// ─────────────────────────────────────────────────────────────────────────────

static CREATE_INDEX_LOCK: Mutex<()> = Mutex::new(());

struct DatabaseState {
    owns_session: bool,
    indexes: Mutex<HashMap<String, Arc<search::PersistentIndex>>>,
}

impl DatabaseState {
    fn registry(&self) -> MutexGuard<'_, HashMap<String, Arc<search::PersistentIndex>>> {
        self.indexes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn share_db(db: &Arc<DatabaseState>) -> *mut std::ffi::c_void {
    Box::into_raw(Box::new(Arc::clone(db))).cast()
}

// SAFETY: only registered alongside share_db. DuckDB calls this once when
// the last reference to that function's extra_info is released.
unsafe extern "C" fn drop_db(data: *mut std::ffi::c_void) {
    if !data.is_null() {
        drop(unsafe { Box::from_raw(data.cast::<Arc<DatabaseState>>()) });
    }
}

// SAFETY: the calling function must be registered with share_db and DuckDB
// must still hold its extra_info. Clone before leaving the callback.
unsafe fn callback_db(data: *mut std::ffi::c_void) -> Arc<DatabaseState> {
    assert!(!data.is_null(), "missing tantivy registration state");
    unsafe { Arc::clone(&*data.cast::<Arc<DatabaseState>>()) }
}

/// A conservative identifier check: `[A-Za-z_][A-Za-z0-9_]*`, optionally
/// `schema.table`. Table/column names are interpolated into SQL text, so we
/// only accept shapes DuckDB parses as plain identifiers — this is what keeps
/// the interpolation from being an injection vector.
fn is_safe_identifier(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() > 2 {
        return false;
    }
    for p in &parts {
        if p.is_empty() {
            return false;
        }
        let bytes = p.as_bytes();
        if !bytes[0].is_ascii_alphabetic() && bytes[0] != b'_' {
            return false;
        }
        if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return false;
        }
    }
    true
}

// ─────────────────────────────────────────────────────────────────────────────
// Table function: bm25_search(table, query,
//   [id_column := ''], [text_column := 'body'], [language := 'english'],
//   [top_k := 100])
//   → doc_id BIGINT, score DOUBLE
//
// bind  : read + validate parameters; confirm the table and columns exist
//         (a `LIMIT 0` probe on the session connection, so the error message
//         names the problem before any rows are touched).
// init  : stream the selected rows into `search::Document`s, run BM25 once,
//         and keep the ranked hits.
// scan  : emit the hits in batches.
// ─────────────────────────────────────────────────────────────────────────────

struct Bm25Bind {
    table: String,
    query: String,
    id_column: String,
    text_column: String,
    language: String,
    limit: i64,
}

struct Bm25State {
    hits: Vec<search::Hit>,
    next: usize,
}

quack_rs::table_bind_callback!(bm25_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        // table and query are the two required POSITIONAL parameters;
        // id_column / text_column / language / top_k are NAMED parameters with
        // defaults, read via get_named_parameter_value (None or NULL → default).
        // This lets callers write `bm25_search('docs','cat')` (all defaults) or
        // `bm25_search('docs','cat', id_column:='id', top_k:=10)` — matching the
        // documented signature in the brief.
        let table = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let query = bind_info.get_parameter_value(1).as_str().unwrap_or_default();

        let id_column = bind_info
            .get_named_parameter_value("id_column")
            .as_str()
            .unwrap_or_default();
        let text_column = match bind_info.get_named_parameter_value("text_column").as_str() {
            Ok(s) if !s.trim().is_empty() => s,
            _ => "body".to_string(),
        };
        let language = match bind_info.get_named_parameter_value("language").as_str() {
            Ok(s) if !s.trim().is_empty() => s,
            _ => setting_str(&bind_info, "tantivy_default_language")
                .unwrap_or_else(|| "english".to_string()),
        };
        // `top_k` must be within [1, 100_000]: below 1 is a semantic error and
        // above the cap tantivy's TopDocs allocation (2*limit) becomes a memory
        // bomb. Out-of-range values are rejected at bind time — never silently
        // clamped, never allowed to grow the collector unboundedly.
        let limit = match bind_info.get_named_parameter_value("top_k").as_i64() {
            Some(v) if (1..=100_000).contains(&v) => v,
            Some(v) => {
                bind_info.set_error(&format!(
                    "bm25_search: top_k must be between 1 and 100000 (got {v})"
                ));
                return;
            }
            None => 100, // named arg absent (or NULL) → default
        };

        let id_column = id_column.trim().to_string();

        if !is_safe_identifier(&table) {
            bind_info.set_error(
                "bm25_search: table_name must be an identifier like 'docs' or 'main.docs'",
            );
            return;
        }
        if !id_column.is_empty() && !is_safe_identifier(&id_column) {
            bind_info.set_error(
                "bm25_search: id_column must be an identifier (e.g. 'doc_id') or empty for auto ids",
            );
            return;
        }
        if !is_safe_identifier(&text_column) {
            bind_info.set_error("bm25_search: text_column must be an identifier (e.g. 'body')");
            return;
        }

        // Probe the table + columns on the session connection. `LIMIT 0` means
        // no rows are evaluated, so this only fails if the table/columns are
        // missing or the casts are not type-legal — exactly the clear
        // bind-time error we want.
        let probe = if id_column.is_empty() {
            format!("SELECT {text_column}::VARCHAR FROM {table} LIMIT 0")
        } else {
            format!(
                "SELECT {id_column}::BIGINT, {text_column}::VARCHAR FROM {table} LIMIT 0"
            )
        };
        match session(&db) {
            Ok(sess) => match sess.con.query(&probe) {
                Ok(_result) => {}
                Err(e) => {
                    bind_info.set_error(&format!("bm25_search: cannot open table '{table}': {e}"));
                    return;
                }
            },
            Err(e) => {
                bind_info.set_error(e.message());
                return;
            }
        }

        bind_info
            .add_result_column("doc_id", TypeId::BigInt)
            .add_result_column("score", TypeId::Double)
            .set_cardinality(limit as u64, false);
        FfiBindData::<Bm25Bind>::set(
            info,
            Bm25Bind {
                table: table.trim().to_string(),
                query,
                id_column,
                text_column,
                language,
                limit,
            },
        );
    }
});

quack_rs::table_init_callback!(bm25_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<Bm25Bind>::get_from_init(info) else {
            FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
            return;
        };

        let has_id = !bind.id_column.is_empty();
        let sql = if has_id {
            format!(
                "SELECT {}::BIGINT AS id, {}::VARCHAR AS text FROM {}",
                bind.id_column, bind.text_column, bind.table
            )
        } else {
            format!("SELECT {}::VARCHAR AS text FROM {}", bind.text_column, bind.table)
        };

        let mut docs: Vec<search::Document> = Vec::new();
        let mut seq: i64 = 0;
        {
            let sess = match session(&db) {
                Ok(s) => s,
                Err(e) => {
                    init_info.set_error(e.message());
                    FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                    return;
                }
            };
            // Memory guard moved BEFORE materialization (P1): a cheap aggregate
            // probe measures the corpus (row count + cumulative text bytes)
            // without copying a single row, so an oversized table is rejected
            // before any of the multi-gigabyte allocations the old post-hoc
            // check only caught *after* `docs` and the RAM index had already
            // been built. `SUM(LENGTH(text))` is NULL-insensitive (a NULL text
            // contributes nothing) and `COALESCE` folds an all-NULL table to 0.
            let probe_sql = format!(
                "SELECT count(*)::BIGINT, COALESCE(sum(LENGTH({text})::BIGINT), 0)::BIGINT \
                 FROM {table}",
                text = bind.text_column,
                table = bind.table,
            );
            let mut p = match sess.con.query(&probe_sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("bm25_search: {e}"));
                    FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                    return;
                }
            };
            let chunk = match p.next_chunk() {
                Ok(Some(c)) => c,
                Ok(None) => {
                    init_info.set_error("bm25_search: pre-check returned no rows");
                    FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                    return;
                }
                Err(e) => {
                    init_info.set_error(&format!("bm25_search: {e}"));
                    FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                    return;
                }
            };
            let r = unsafe { chunk.reader(0) };
            let c = unsafe { chunk.reader(1) };
            let row_count = unsafe { r.read_i64(0) } as u64;
            let text_len = unsafe { c.read_i64(0) } as u64;
            let text_cap = (search::MAX_DOCS * 1024) as u64; // ~1KB/doc worst case
            if row_count > search::MAX_DOCS as u64 {
                init_info.set_error(&format!(
                    "bm25_search: table '{table}' has {n} rows; the limit is {d} rows — narrow the corpus with a WHERE clause or a filtered view",
                    table = bind.table,
                    n = row_count,
                    d = search::MAX_DOCS
                ));
                FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                return;
            }
            if text_len > text_cap {
                init_info.set_error(&format!(
                    "bm25_search: table '{table}' holds {t} bytes of text across {n} rows; the limit is {cap} bytes — narrow the corpus",
                    table = bind.table,
                    t = text_len,
                    n = row_count,
                    cap = text_cap
                ));
                FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                return;
            }
            let mut result = match sess.con.query(&sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("bm25_search: {e}"));
                    FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                    return;
                }
            };
            loop {
                match result.next_chunk() {
                    Ok(Some(chunk)) => {
                        let d: &DataChunk = &chunk;
                        let text_reader = unsafe { d.reader(if has_id { 1 } else { 0 }) };
                        let id_reader = has_id.then(|| unsafe { d.reader(0) });
                        for row in 0..d.size() {
                            if !unsafe { text_reader.is_valid(row) } {
                                continue; // NULL/missing text → nothing to index
                            }
                            let text = unsafe { text_reader.read_str(row) }.to_string();
                            // Per-text bound (the scalar path enforces this via
                            // search::check_text_len; kept as defense-in-depth
                            // in case one row grows between the pre-check and
                            // here, and so a single 20MB row can never be
                            // silently indexed).
                            if text.len() > search::MAX_TEXT_BYTES {
                                init_info.set_error(&format!(
                                    "bm25_search: a row in '{table}' exceeds the {b}-byte per-text limit",
                                    table = bind.table,
                                    b = search::MAX_TEXT_BYTES
                                ));
                                FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                                return;
                            }
                            let id = match &id_reader {
                                Some(r) => {
                                    if !unsafe { r.is_valid(row) } {
                                        continue;
                                    }
                                    unsafe { r.read_i64(row) }
                                }
                                None => {
                                    let id = seq;
                                    seq += 1;
                                    id
                                }
                            };
                            docs.push(search::Document::new(id, text));
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        init_info.set_error(&format!("bm25_search: {e}"));
                        FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                        return;
                    }
                }
            }
            // `result`, `p`, and `sess` (session lock + re-entry mark) drop here,
            // before the lock-free BM25 run below.
        }

        let hits = match search::bm25_search(&docs, &bind.query, &bind.language, bind.limit as usize)
        {
            Ok(h) => h,
            Err(e) => {
                init_info.set_error(&format!("bm25_search: {e}"));
                FfiInitData::<Bm25State>::set(info, Bm25State { hits: Vec::new(), next: 0 });
                return;
            }
        };
        FfiInitData::<Bm25State>::set(info, Bm25State { hits, next: 0 });
    }
});

quack_rs::table_scan_callback!(bm25_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<Bm25State>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.next >= state.hits.len() {
            unsafe { chunk.set_size(0) };
            return;
        }
        let batch =
            (state.hits.len() - state.next).min(duckdb_vector_size() as usize);
        let mut id_writer = unsafe { chunk.writer(0) };
        let mut score_writer = unsafe { chunk.writer(1) };
        for i in 0..batch {
            let hit = &state.hits[state.next + i];
            unsafe { id_writer.write_i64(i, hit.doc_id) };
            unsafe { score_writer.write_f64(i, hit.score) };
        }
        state.next += batch;
        unsafe { chunk.set_size(batch) };
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_create_index(name, table,
//   [id_column := ''], [text_column := 'body'], [language := 'english'],
//   [path := ''])
//   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
//
// Builds the persistent (on-disk, mmap-backed) index `name` from the rows of
// `table` and registers it in the database-local registry. Corpus acquisition
// follows the SAME rules as `bm25_search`: dedicated session connection (with
// the re-entry mark), the MAX_DOCS / text-byte pre-checks before any
// materialization, safe-identifier validation, NULL rows skipped. The index
// is stored under `path` (default: `$TANTIVY_INDEX_DIR/<name>`, else
// `.tantivy_index/<name>` in the current working directory); the directory is
// caller-owned. Rebuilds require a dedicated directory for the same index.
// Rebuilding an already-registered name
// replaces its registry entry.
//
// bind  : validate name/table/columns/language; probe table on the session
//         connection so a missing table/column fails before any I/O.
// init  : stream the table into documents, build the on-disk index (under
//         CREATE_INDEX_LOCK), register it in the registry.
// scan  : emit the one summary row.
// ─────────────────────────────────────────────────────────────────────────────

struct CreateBind {
    name: String,
    table: String,
    id_column: String,
    text_column: String,
    language: String,
    path: String,
    extra_fields: Vec<String>,
    /// Optional character n-gram field range (`None` = disabled).
    ngram: Option<(usize, usize)>,
    store_body: bool,
    user_terms: String,
    /// Indexing pool sizing for the bulk write (see `search::WriterBudget`).
    budget: search::WriterBudget,
}

struct CreateState {
    name: String,
    path: String,
    docs: i64,
    language: String,
    /// Single-row table: emit once, then report done (DuckDB may call the
    /// scan repeatedly until a zero-sized chunk).
    done: bool,
}


/// P1b SQL knob: read a session/global config option at bind time. Returns
/// the SET value if the user set one (and it parses as UTF-8), else `None`.
/// Unknown options (older DuckDB without registration, or RESET) fall back
/// to the caller-provided default.
fn setting_str(bind_info: &quack_rs::table::BindInfo, name: &str) -> Option<String> {
    let ctx = unsafe { bind_info.get_client_context() };
    ctx.config_option(std::ffi::CString::new(name).ok()?.as_c_str())
        .filter(|v| !v.trim().is_empty())
}

quack_rs::table_bind_callback!(create_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let table = bind_info.get_parameter_value(1).as_str().unwrap_or_default();
        let id_column = bind_info
            .get_named_parameter_value("id_column")
            .as_str()
            .unwrap_or_default();
        let text_column = match bind_info.get_named_parameter_value("text_column").as_str() {
            Ok(s) if !s.trim().is_empty() => s,
            _ => "body".to_string(),
        };
        let language = match bind_info.get_named_parameter_value("language").as_str() {
            Ok(s) if !s.trim().is_empty() => s,
            _ => setting_str(&bind_info, "tantivy_default_language")
                .unwrap_or_else(|| "english".to_string()),
        };
        let path = match bind_info.get_named_parameter_value("path").as_str() {
            Ok(s) if !s.trim().is_empty() => s.to_string(),
            _ => String::new(),
        };

        // V3 multi-field: extra_fields := 'title, abstract' — comma-separated
        // column names, each indexed as its own tantivy text field.
        let extra_fields: Vec<String> = match bind_info
            .get_named_parameter_value("extra_fields")
            .as_str()
        {
            Ok(x) if !x.trim().is_empty() => x
                .split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        for c in &extra_fields {
            if !is_safe_identifier(c) {
                bind_info.set_error(&format!(
                    "tantivy_create_index: extra_fields entry '{c}' must be an identifier (e.g. 'title')"
                ));
                return;
            }
        }

        if !search::is_safe_index_name(&name) {
            bind_info.set_error(
                "tantivy_create_index: name must be a single identifier segment like 'my_index' or 'my-index'",
            );
            return;
        }
        if !is_safe_identifier(&table) {
            bind_info.set_error(
                "tantivy_create_index: table must be an identifier like 'docs' or 'main.docs'",
            );
            return;
        }
        let id_column = id_column.trim().to_string();
        if !id_column.is_empty() && !is_safe_identifier(&id_column) {
            bind_info.set_error(
                "tantivy_create_index: id_column must be an identifier (e.g. 'doc_id') or empty for auto ids",
            );
            return;
        }
        let text_column = text_column.trim().to_string();
        if !is_safe_identifier(&text_column) {
            bind_info
                .set_error("tantivy_create_index: text_column must be an identifier (e.g. 'body')");
            return;
        }

        // Probe table + columns on the session connection (fail early and
        // name the problem) — the same probe shape as bm25_search. V3 extra
        // fields are probed as VARCHAR casts too.
        let extra_sel: String = extra_fields
            .iter()
            .map(|c| format!(", {c}::VARCHAR"))
            .collect();
        let probe = if id_column.is_empty() {
            format!("SELECT {text_column}::VARCHAR{extra_sel} FROM {table} LIMIT 0")
        } else {
            format!(
                "SELECT {id_column}::BIGINT, {text_column}::VARCHAR{extra_sel} FROM {table} LIMIT 0"
            )
        };
        match session(&db) {
            Ok(sess) => match sess.con.query(&probe) {
                Ok(_result) => {}
                Err(e) => {
                    bind_info
                        .set_error(&format!("tantivy_create_index: cannot open table '{table}': {e}"));
                    return;
                }
            },
            Err(e) => {
                bind_info.set_error(e.message());
                return;
            }
        }

        // Writer sizing knobs (both optional; 0/NULL = auto). Auto is one thread
        // per core (cap 8) at 15 MB each, so a low-spec box keeps a small heap.
        let budget = match search::WriterBudget::resolve(
            bind_info.get_named_parameter_value("writer_heap_mb").as_i64(),
            bind_info.get_named_parameter_value("writer_threads").as_i64(),
        ) {
            Ok(b) => b,
            Err(e) => {
                bind_info.set_error(&format!("tantivy_create_index: {e}"));
                return ;
            }
        };

        // duckdb_get_varchar returns a C string. Check its quoted SQL rendering
        // as well so an embedded NUL cannot silently truncate a dictionary.
        let value = bind_info.get_named_parameter_value("user_terms");
        let user_terms = if value.is_null() || value.is_sql_null() {
            String::new()
        } else {
            match value.as_str() {
                Ok(s) if s.len() <= 32768 && value.display_string() == Some(format!("'{s}'")) => s,
                _ => {
                    bind_info.set_error("user_terms: invalid text or more than 32768 UTF-8 bytes");
                    return;
                }
            }
        };
        // Optional character n-gram field: 0/0 = off, else 1 <= min <= max <= 5.
        let ngram_min = bind_info
            .get_named_parameter_value("ngram_min")
            .as_i64()
            .unwrap_or(0);
        let ngram_max = bind_info
            .get_named_parameter_value("ngram_max")
            .as_i64()
            .unwrap_or(0);
        let ngram = match (ngram_min, ngram_max) {
            (0, 0) => None,
            (min, max) if min >= 1 && max >= min && max <= 5 => {
                Some((min as usize, max as usize))
            }
            _ => {
                bind_info.set_error(
                    "tantivy_create_index: ngram_min/ngram_max must be 0/0 (off) or 1 <= min <= max <= 5",
                );
                return;
            }
        };

        bind_info
            .add_result_column("name", TypeId::Varchar)
            .add_result_column("path", TypeId::Varchar)
            .add_result_column("docs", TypeId::BigInt)
            .add_result_column("language", TypeId::Varchar)
            .set_cardinality(1, true);
        FfiBindData::<CreateBind>::set(
            info,
            CreateBind {
                name: name.trim().to_string(),
                table: table.trim().to_string(),
                id_column,
                text_column,
                language,
                path,
                extra_fields,
                ngram,
                user_terms,
                store_body: bind_info.get_named_parameter_value("store_body").as_bool().unwrap_or(false),
                budget,
            },
        );
    }
});

quack_rs::table_init_callback!(create_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<CreateBind>::get_from_init(info) else {
            FfiInitData::<CreateState>::set(
                info,
                CreateState {
                    name: String::new(),
                    path: String::new(),
                    docs: 0,
                    language: String::new(),
                    done: true,
                },
            );
            return;
        };

        let has_id = !bind.id_column.is_empty();
        let extra_sel: String = bind
            .extra_fields
            .iter()
            .map(|c| format!(", {}::VARCHAR", c))
            .collect();
        let sql = if has_id {
            format!(
                "SELECT {}::BIGINT AS id, {}::VARCHAR AS text{} FROM {}",
                bind.id_column, bind.text_column, extra_sel, bind.table
            )
        } else {
            format!(
                "SELECT {}::VARCHAR AS text{} FROM {}",
                bind.text_column, extra_sel, bind.table
            )
        };

        let mut docs: Vec<search::Document> = Vec::new();
        let mut seq: i64 = 0;
        {
            let sess = match session(&db) {
                Ok(s) => s,
                Err(e) => {
                    init_info.set_error(e.message());
                    FfiInitData::<CreateState>::set(
                        info,
                        CreateState {
                            name: String::new(),
                            path: String::new(),
                            docs: 0,
                            language: String::new(),
                            done: true,
                        },
                    );
                    return;
                }
            };
            // Same cheap pre-check as bm25_search: measure the corpus (rows +
            // text bytes) before copying a single row, so an oversized table
            // is rejected before the multi-GB allocation.
            let probe_sql = format!(
                "SELECT count(*)::BIGINT, COALESCE(sum(LENGTH({text})::BIGINT), 0)::BIGINT \
                 FROM {table}",
                text = bind.text_column,
                table = bind.table,
            );
            let mut p = match sess.con.query(&probe_sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("tantivy_create_index: {e}"));
                    FfiInitData::<CreateState>::set(
                        info,
                        CreateState {
                            name: String::new(),
                            path: String::new(),
                            docs: 0,
                            language: String::new(),
                            done: true,
                        },
                    );
                    return;
                }
            };
            let chunk = match p.next_chunk() {
                Ok(Some(c)) => c,
                Ok(None) => {
                    init_info.set_error("tantivy_create_index: pre-check returned no rows");
                    FfiInitData::<CreateState>::set(
                        info,
                        CreateState {
                            name: String::new(),
                            path: String::new(),
                            docs: 0,
                            language: String::new(),
                            done: true,
                        },
                    );
                    return;
                }
                Err(e) => {
                    init_info.set_error(&format!("tantivy_create_index: {e}"));
                    FfiInitData::<CreateState>::set(
                        info,
                        CreateState {
                            name: String::new(),
                            path: String::new(),
                            docs: 0,
                            language: String::new(),
                            done: true,
                        },
                    );
                    return;
                }
            };
            let r = unsafe { chunk.reader(0) };
            let c = unsafe { chunk.reader(1) };
            let row_count = unsafe { r.read_i64(0) } as u64;
            let text_len = unsafe { c.read_i64(0) } as u64;
            let text_cap = (search::MAX_DOCS * 1024) as u64; // ~1KB/doc worst case
            if row_count > search::MAX_DOCS as u64 {
                init_info.set_error(&format!(
                    "tantivy_create_index: table '{table}' has {n} rows; the limit is {d} rows — narrow the corpus with a WHERE clause or a filtered view",
                    table = bind.table,
                    n = row_count,
                    d = search::MAX_DOCS
                ));
                FfiInitData::<CreateState>::set(
                    info,
                    CreateState {
                        name: String::new(),
                        path: String::new(),
                        docs: 0,
                        language: String::new(),
                        done: true,
                    },
                );
                return;
            }
            if text_len > text_cap {
                init_info.set_error(&format!(
                    "tantivy_create_index: table '{table}' holds {t} bytes of text across {n} rows; the limit is {cap} bytes — narrow the corpus",
                    table = bind.table,
                    t = text_len,
                    n = row_count,
                    cap = text_cap
                ));
                FfiInitData::<CreateState>::set(
                    info,
                    CreateState {
                        name: String::new(),
                        path: String::new(),
                        docs: 0,
                        language: String::new(),
                        done: true,
                    },
                );
                return;
            }
            let mut result = match sess.con.query(&sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("tantivy_create_index: {e}"));
                    FfiInitData::<CreateState>::set(
                        info,
                        CreateState {
                            name: String::new(),
                            path: String::new(),
                            docs: 0,
                            language: String::new(),
                            done: true,
                        },
                    );
                    return;
                }
            };
            loop {
                match result.next_chunk() {
                    Ok(Some(chunk)) => {
                        let d: &DataChunk = &chunk;
                        let text_reader = unsafe { d.reader(if has_id { 1 } else { 0 }) };
                        let id_reader = has_id.then(|| unsafe { d.reader(0) });
                        for row in 0..d.size() {
                            if !unsafe { text_reader.is_valid(row) } {
                                continue; // NULL/missing text → nothing to index
                            }
                            let text = unsafe { text_reader.read_str(row) }.to_string();
                            if text.len() > search::MAX_TEXT_BYTES {
                                init_info.set_error(&format!(
                                    "tantivy_create_index: a row in '{table}' exceeds the {b}-byte per-text limit",
                                    table = bind.table,
                                    b = search::MAX_TEXT_BYTES
                                ));
                                FfiInitData::<CreateState>::set(
                                    info,
                                    CreateState {
                                        name: String::new(),
                                        path: String::new(),
                                        docs: 0,
                                        language: String::new(),
                                        done: true,
                                    },
                                );
                                return;
                            }
                            let id = match &id_reader {
                                Some(r) => {
                                    if !unsafe { r.is_valid(row) } {
                                        continue;
                                    }
                                    unsafe { r.read_i64(row) }
                                }
                                None => {
                                    let id = seq;
                                    seq += 1;
                                    id
                                }
                            };
                                                        // V3 extras: read each extra column (NULL → the
                            // field is simply absent for this doc).
                            let mut extras: Vec<(String, String)> = Vec::new();
                            for (i, fname) in bind.extra_fields.iter().enumerate() {
                                let er = unsafe { d.reader(if has_id { 2 + i } else { 1 + i }) };
                                if unsafe { er.is_valid(row) } {
                                    extras.push((
                                        fname.clone(),
                                        unsafe { er.read_str(row) }.to_string(),
                                    ));
                                }
                            }
                            docs.push(search::Document {
                                id,
                                text,
                                extras,
                            });
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        init_info.set_error(&format!("tantivy_create_index: {e}"));
                        FfiInitData::<CreateState>::set(
                            info,
                            CreateState {
                                name: String::new(),
                                path: String::new(),
                                docs: 0,
                                language: String::new(),
                                done: true,
                            },
                        );
                        return;
                    }
                }
            }
            // `result`, `p`, and `sess` (session lock + re-entry mark) drop
            // here, before the lock-free build below.
        }

        let dir = if bind.path.trim().is_empty() {
            search::persistent_index_dir(&bind.name)
        } else {
            std::path::PathBuf::from(bind.path.trim())
        };
        // Serialize builds: a concurrent create/load of the same name must
        // not interleave wipe/write in the index directory.
        let _build_guard =
            CREATE_INDEX_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let idx = match search::create_with_storage(
            &bind.name,
            &dir,
            &bind.language,
            &docs,
            &bind.extra_fields,
            bind.budget,
            bind.ngram,
            bind.store_body,
            &bind.user_terms,
        ) {
            Ok(i) => i,
            Err(e) => {
                init_info.set_error(&format!("tantivy_create_index: {e}"));
                FfiInitData::<CreateState>::set(
                    info,
                    CreateState {
                        name: String::new(),
                        path: String::new(),
                        docs: 0,
                        language: String::new(),
                        done: true,
                    },
                );
                return;
            }
        };
        let out = CreateState {
            name: idx.name.clone(),
            path: idx.path.clone(),
            docs: idx.num_docs as i64,
            language: idx.language.clone(),
            done: false,
        };
        // Register: a rebuild replaces any previous entry under this name.
        db.registry().insert(out.name.clone(), Arc::new(idx));

        FfiInitData::<CreateState>::set(info, out);
    }
});

quack_rs::table_scan_callback!(create_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<CreateState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.done {
            unsafe { chunk.set_size(0) };
            return;
        }
        let mut name_writer = unsafe { chunk.writer(0) };
        let mut path_writer = unsafe { chunk.writer(1) };
        let mut docs_writer = unsafe { chunk.writer(2) };
        let mut lang_writer = unsafe { chunk.writer(3) };
        unsafe {
            name_writer.write_varchar(0, &state.name);
            path_writer.write_varchar(0, &state.path);
            docs_writer.write_i64(0, state.docs);
            lang_writer.write_varchar(0, &state.language);
        }
        state.done = true;
        unsafe { chunk.set_size(1) };
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table functions: tantivy_upsert_index / tantivy_remove_index
//
// The "half-live" write path for persistent indexes: instead of rebuilding
// the whole index from a table, apply a delta. Upsert = delete the ids in
// `table` then re-add their fresh rows (tantivy tombstones the old docs; the
// new segment wins at search time). Remove = delete the ids in `table` with
// no re-add. Both commit, reopen read-only, and REPLACE the registry entry,
// because searches run through a pinned searcher snapshot that only a fresh
// open sees the new commit in. Deleting an absent id is a permissive no-op.
//
// Both share one bind/init/scan core; only the add/delete split differs.
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, PartialEq)]
enum MutateKind {
    Upsert,
    Remove,
}

#[cfg(not(target_arch = "wasm32"))]
struct MutateBind {
    name: String,
    table: String,
    id_column: String,
    text_column: String,
    extra_fields: Vec<String>,
    kind: MutateKind,
    /// Indexing pool sizing for the delta write (see `search::WriterBudget`).
    budget: search::WriterBudget,
}

#[cfg(not(target_arch = "wasm32"))]
struct MutateState {
    name: String,
    path: String,
    docs: i64,
    language: String,
    done: bool,
}

#[cfg(not(target_arch = "wasm32"))]
fn mutate_init_error(init_info: &mut InitInfo, info: duckdb_init_info, msg: &str) {
    unsafe {
        init_info.set_error(msg);
        FfiInitData::<MutateState>::set(
            info,
            MutateState {
                name: String::new(),
                path: String::new(),
                docs: 0,
                language: String::new(),
                done: true,
            },
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn mutate_bind_common(info: duckdb_bind_info, kind: MutateKind) -> Option<MutateBind> {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info
            .get_parameter_value(0)
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        let fcn = if kind == MutateKind::Upsert {
            "tantivy_upsert_index"
        } else {
            "tantivy_remove_index"
        };
        if !search::is_safe_index_name(&name) {
            bind_info.set_error(&format!(
                "{fcn}: name must be a single identifier segment like 'my_index'"
            ));
            return None;
        }
        if !db.registry().contains_key(&name) {
            bind_info.set_error(&format!(
                "{fcn}: no persistent index '{name}' is registered (tantivy_create_index or tantivy_load_index first)"
            ));
            return None;
        }
        let table = bind_info.get_parameter_value(1).as_str().unwrap_or_default();
        if table.trim().is_empty() {
            bind_info.set_error(&format!("{fcn}: the delta table is required (it supplies the ids)"));
            return None;
        }
        let id_column = match bind_info.get_named_parameter_value("id_column").as_str() {
            Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => "id".to_string(),
        };
        if !is_safe_identifier(&id_column) {
            bind_info.set_error(&format!(
                "{fcn}: id_column '{id_column}' must be an identifier like 'id'"
            ));
            return None;
        }
        let mut text_column = String::new();
        let mut extra_fields: Vec<String> = Vec::new();
        if kind == MutateKind::Upsert {
            text_column = match bind_info.get_named_parameter_value("text_column").as_str() {
                Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
                _ => "body".to_string(),
            };
            if !is_safe_identifier(&text_column) {
                bind_info.set_error(&format!(
                    "{fcn}: text_column '{text_column}' must be an identifier like 'body'"
                ));
                return None;
            }
            extra_fields = match bind_info.get_named_parameter_value("extra_fields").as_str() {
                Ok(x) if !x.trim().is_empty() => x
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect(),
                _ => Vec::new(),
            };
            for c in &extra_fields {
                if !is_safe_identifier(c) {
                    bind_info.set_error(&format!(
                        "{fcn}: extra field '{c}' must be an identifier like 'title'"
                    ));
                    return None;
                }
            }
        }
        bind_info
            .add_result_column("name", TypeId::Varchar)
            .add_result_column("path", TypeId::Varchar)
            .add_result_column("docs", TypeId::BigInt)
            .add_result_column("language", TypeId::Varchar)
            .set_cardinality(1, true);
        // Writer sizing knobs (both optional; 0/NULL = auto). Auto is one thread
        // per core (cap 8) at 15 MB each, so a low-spec box keeps a small heap.
        let budget = match search::WriterBudget::resolve(
            bind_info.get_named_parameter_value("writer_heap_mb").as_i64(),
            bind_info.get_named_parameter_value("writer_threads").as_i64(),
        ) {
            Ok(b) => b,
            Err(e) => {
                bind_info.set_error(&format!("tantivy_upsert_index: {e}"));
                return None;
            }
        };

        Some(MutateBind {
            name,
            table: table.trim().to_string(),
            id_column,
            text_column,
            extra_fields,
            kind,
            budget,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_bind_callback!(upsert_bind, |info| {
    if let Some(b) = mutate_bind_common(info, MutateKind::Upsert) {
        unsafe { FfiBindData::<MutateBind>::set(info, b) };
    }
});

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_bind_callback!(remove_bind, |info| {
    if let Some(b) = mutate_bind_common(info, MutateKind::Remove) {
        unsafe { FfiBindData::<MutateBind>::set(info, b) };
    }
});

#[cfg(not(target_arch = "wasm32"))]
fn mutate_init(info: duckdb_init_info) {
    unsafe {
        let mut init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<MutateBind>::get_from_init(info) else {
            FfiInitData::<MutateState>::set(
                info,
                MutateState {
                    name: String::new(),
                    path: String::new(),
                    docs: 0,
                    language: String::new(),
                    done: true,
                },
            );
            return;
        };
        let fcn = if bind.kind == MutateKind::Upsert {
            "tantivy_upsert_index"
        } else {
            "tantivy_remove_index"
        };

        let mut delete_ids: Vec<i64> = Vec::new();
        let mut add: Vec<(i64, String, Vec<(String, String)>)> = Vec::new();
        {
            let sess = match session(&db) {
                Ok(s) => s,
                Err(e) => {
                    mutate_init_error(&mut init_info, info, e.message());
                    return;
                }
            };
            let extra_sel: String = bind
                .extra_fields
                .iter()
                .map(|c| format!(", {}::VARCHAR", c))
                .collect();
            let sql = if bind.kind == MutateKind::Upsert {
                format!(
                    "SELECT {}::BIGINT AS id, {}::VARCHAR AS text{} FROM {}",
                    bind.id_column,
                    bind.text_column,
                    extra_sel,
                    bind.table
                )
            } else {
                format!(
                    "SELECT {}::BIGINT AS id, ''::VARCHAR AS text FROM {}",
                    bind.id_column, bind.table
                )
            };
            // Cheap pre-check: reject a delta bigger than the writer can
            // hold before copying a single row (same guard as create).
            let probe_sql = format!("SELECT count(*)::BIGINT FROM {}", bind.table);
            let mut p = match sess.con.query(&probe_sql) {
                Ok(r) => r,
                Err(e) => {
                    mutate_init_error(&mut init_info, info, &format!("{fcn}: {e}"));
                    return;
                }
            };
            let chunk = match p.next_chunk() {
                Ok(Some(c)) => c,
                Ok(None) => {
                    mutate_init_error(
                        &mut init_info,
                        info,
                        &format!("{fcn}: pre-check returned no rows"),
                    );
                    return;
                }
                Err(e) => {
                    mutate_init_error(&mut init_info, info, &format!("{fcn}: {e}"));
                    return;
                }
            };
            let r = unsafe { chunk.reader(0) };
            let row_count = unsafe { r.read_i64(0) } as u64;
            if row_count > search::MAX_DOCS as u64 {
                mutate_init_error(
                    &mut init_info,
                    info,
                    &format!(
                        "{fcn}: delta table '{table}' has {row_count} ids; the limit is {d} — narrow the delta",
                        table = bind.table,
                        d = search::MAX_DOCS
                    ),
                );
                return;
            }
            drop(p);
            let mut result = match sess.con.query(&sql) {
                Ok(r) => r,
                Err(e) => {
                    mutate_init_error(&mut init_info, info, &format!("{fcn}: {e}"));
                    return;
                }
            };
            loop {
                match result.next_chunk() {
                    Ok(Some(chunk)) => {
                        let d: &DataChunk = &chunk;
                        let id_reader = unsafe { d.reader(0) };
                        let text_reader = unsafe { d.reader(1) };
                        for row in 0..d.size() {
                            if !unsafe { id_reader.is_valid(row) } {
                                continue; // NULL id → cannot address this row
                            }
                            let id = unsafe { id_reader.read_i64(row) };
                            delete_ids.push(id);
                            if bind.kind == MutateKind::Upsert {
                                if !unsafe { text_reader.is_valid(row) } {
                                    continue; // NULL text → nothing to add
                                }
                                let text = unsafe { text_reader.read_str(row) }.to_string();
                                if text.len() > search::MAX_TEXT_BYTES {
                                    mutate_init_error(
                                        &mut init_info,
                                        info,
                                        &format!(
                                            "{fcn}: a row in '{table}' exceeds the {b}-byte per-text limit",
                                            table = bind.table,
                                            b = search::MAX_TEXT_BYTES
                                        ),
                                    );
                                    return;
                                }
                                let mut extras: Vec<(String, String)> = Vec::new();
                                for (i, fname) in bind.extra_fields.iter().enumerate() {
                                    let er = unsafe { d.reader(2 + i) };
                                    if unsafe { er.is_valid(row) } {
                                        extras.push((
                                            fname.clone(),
                                            unsafe { er.read_str(row) }.to_string(),
                                        ));
                                    }
                                }
                                add.push((id, text, extras));
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        mutate_init_error(&mut init_info, info, &format!("{fcn}: {e}"));
                        return;
                    }
                }
            }
            // `result`, `p`, and `sess` (session lock + re-entry mark) drop
            // here, before the lock-free write below.
        }

        // Serialize mutations per index: a concurrent upsert/remove on the
        // same name must not interleave delete/add/commit in the directory.
        let _build_guard = CREATE_INDEX_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let idx = {
            let idx_arc = match db.registry().get(&bind.name).cloned() {
                Some(a) => a,
                None => {
                    mutate_init_error(
                        &mut init_info,
                        info,
                        &format!(
                            "{fcn}: index '{}' vanished before the mutation ran",
                            bind.name
                        ),
                    );
                    return;
                }
            };
            match search::update_persistent_multifield(&idx_arc, &add, &delete_ids, bind.budget) {
                Ok(i) => i,
                Err(e) => {
                    mutate_init_error(&mut init_info, info, &format!("{fcn}: {e}"));
                    return;
                }
            }
        };
        drop(_build_guard);
        // Snapshot the fields we need before the Arc move below.
        let out_name = idx.name.clone();
        let out_path = idx.path.clone();
        let out_docs = idx.num_docs as i64;
        let out_lang = idx.language.clone();
        // REPLACE the registry entry: the pinned searcher snapshot in the old
        // object predates this commit, so a search through it would still see
        // the pre-mutation index.
        db.registry().insert(out_name.clone(), std::sync::Arc::new(idx));

        FfiInitData::<MutateState>::set(
            info,
            MutateState {
                name: out_name,
                path: out_path,
                docs: out_docs,
                language: out_lang,
                done: false,
            },
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_init_callback!(upsert_init, |info| { mutate_init(info) });

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_init_callback!(remove_init, |info| { mutate_init(info) });

#[cfg(not(target_arch = "wasm32"))]
fn mutate_scan(info: duckdb_function_info, output: duckdb_data_chunk) {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<MutateState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.done {
            unsafe { chunk.set_size(0) };
            return;
        }
        let mut name_writer = unsafe { chunk.writer(0) };
        let mut path_writer = unsafe { chunk.writer(1) };
        let mut docs_writer = unsafe { chunk.writer(2) };
        let mut lang_writer = unsafe { chunk.writer(3) };
        unsafe {
            name_writer.write_varchar(0, &state.name);
            path_writer.write_varchar(0, &state.path);
            docs_writer.write_i64(0, state.docs);
            lang_writer.write_varchar(0, &state.language);
        }
        state.done = true;
        unsafe { chunk.set_size(1) };
    }
}

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_scan_callback!(upsert_scan, |info, output| { mutate_scan(info, output) });

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_scan_callback!(remove_scan, |info, output| { mutate_scan(info, output) });

// ─────────────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_stats(name, query)
//
// A dryrun-style PRE-EXECUTION estimate for `tantivy_search_index`: the query
// is normalized and tokenized with the same chain the named index was built
// with, per-segment term metadata (doc frequencies) is read from the term
// dictionaries, and a single estimate row is returned. The search itself is
// NEVER executed — no postings are decoded, no scoring runs, no documents are
// retrieved. Bytes are honest approximations flagged in `notes` (tantivy
// 0.24's public API exposes doc_freq but not per-term decoded byte sizes, so
// postings bytes are estimated as doc_freq × 8 with confidence=medium).
// ─────────────────────────────────────────────────────────────────────────────

struct StatsBind {
    name: String,
    query: String,
}

struct StatsState {
    est: Option<search::Estimate>,
    done: bool,
}

quack_rs::table_bind_callback!(stats_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let query = bind_info.get_parameter_value(1).as_str().unwrap_or_default();

        if !search::is_safe_index_name(&name) {
            bind_info.set_error(
                "tantivy_stats: name must be a single identifier segment like 'my_index' or 'my-index'",
            );
            return;
        }
        if !db.registry().contains_key(&name) {
            bind_info.set_error(&format!(
                "tantivy_stats: no persistent index '{name}' is registered; \
                 create it with tantivy_create_index or tantivy_load_index \
                 (see tantivy_list() for registered names)"
            ));
            return;
        }

        let terms_type = LogicalType::list(TypeId::Varchar);
        bind_info
            .add_result_column("num_docs", TypeId::BigInt)
            .add_result_column("segments", TypeId::BigInt)
            .add_result_column_with_type("query_terms", &terms_type)
            .add_result_column("estimated_postings_bytes", TypeId::BigInt)
            .add_result_column("total_index_bytes", TypeId::BigInt)
            .add_result_column("estimated_max_candidates", TypeId::BigInt)
            .add_result_column("confidence", TypeId::Varchar)
            .add_result_column("notes", TypeId::Varchar)
            .set_cardinality(1, true);
        FfiBindData::<StatsBind>::set(
            info,
            StatsBind {
                name: name.trim().to_string(),
                query,
            },
        );
    }
});

quack_rs::table_init_callback!(stats_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        // The estimate runs at INIT (bind data is reachable here, not in
        // scan — the codebase's pattern for single-row functions whose work
        // depends on bind parameters). The scan callback then only emits.
        let est = FfiBindData::<StatsBind>::get_from_init(info).and_then(|bind| {
            let idx: Arc<search::PersistentIndex> = db.registry().get(&bind.name).cloned()?;
            search::estimate_search(&idx, &bind.query).ok()
        });

        FfiInitData::<StatsState>::set(info, StatsState { est, done: false });
    }
});

quack_rs::table_scan_callback!(stats_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<StatsState>::get_mut(info) else {
            chunk.set_size(0);
            return;
        };
        if state.done {
            chunk.set_size(0);
            return;
        }
        state.done = true;

        let Some(est) = state.est.as_ref() else {
            chunk.set_size(0);
            return;
        };

        chunk.set_size(1);

        let mut w0 = chunk.writer(0);
        w0.write_i64(0, est.num_docs as i64);
        let mut w1 = chunk.writer(1);
        w1.write_i64(0, est.segments as i64);

        // query_terms VARCHAR[] via push_row (the codebase's canonical pattern)
        {
            let mut builder = ListBuilder::new(chunk.vector(2));
            let n = est.query_terms.len();
            let terms = &est.query_terms;
            builder.push_row(0, n, |w, base| {
                for (i, t) in terms.iter().enumerate() {
                    w.write_varchar(base + i, t);
                }
            });
            builder.finish();
        }

        let mut w3 = chunk.writer(3);
        w3.write_i64(0, est.estimated_postings_bytes.unwrap_or(0) as i64);
        let mut w4 = chunk.writer(4);
        w4.write_i64(0, est.total_index_bytes as i64);
        let mut w5 = chunk.writer(5);
        w5.write_i64(0, est.estimated_max_candidates as i64);
        let mut w6 = chunk.writer(6);
        w6.write_varchar(0, est.confidence.as_str());
        let mut w7 = chunk.writer(7);
        w7.write_varchar(0, &est.notes.join("; "));
    }
});


//   → doc_id BIGINT, score DOUBLE
//
// BM25 search against a PERSISTENT index registered under `name` (by
// `tantivy_create_index` or `tantivy_load_index`). Query semantics are exactly
// `bm25_search`'s (NFC + metacharacter sanitization, conjunction/AND, and the
// full-match-set tie-break honored at the cutoff), so both functions agree
// bit-for-bit on the same corpus + parameters. No session connection is
// needed — the index is on disk, not in a table.
//
// bind  : validate `name` (safe identifier, registered) and `top_k`.
// init  : clone the index handle out of the registry (lock held only for the
//         clone), run the search lock-free, keep the ranked hits.
// scan  : emit the hits in batches (identical shape to bm25_search).
// ─────────────────────────────────────────────────────────────────────────────

// ─── RRF hybrid: fuse tantivy BM25 with a turbovec IVF vector index ────────
// Reciprocal Rank Fusion: score(d) = Σ 1/(k + rank_i(d)), k=60 standard.
// Both sides search the SAME corpus: doc ids must agree between the
// tantivy index (id_column) and the turbovec index (external ids).
// The vector half loads turbovec's own on-disk IdMapIndex (.tv) via the
// same crates.io turbovec crate duckdb_turbovec uses — no format glue.
// wasm32: turbovec is 64-bit-only (compile_error! on 32-bit), so the whole
// RRF surface (dependency + the items below + the registration) is cfg'd out
// there; core BM25 FTS is unaffected.

#[cfg(not(target_arch = "wasm32"))]
struct RrfBind {
    fts_name: String,
    fts_query: String,
    vec_dir: String,
    vec_query: String, // JSON array of floats
    k: i64,            // RRF k
    limit: i64,
    vec_fetch: i64,    // how deep to search the vector index
}

#[cfg(not(target_arch = "wasm32"))]
struct RrfState {
    rows: Vec<(i64, f64, i64, i64, f64, f64)>, // id, rrf, fts_rank, vec_rank, fts_score, vec_score
    next: usize,
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_f32_json(s: &str) -> Result<Vec<f32>, String> {
    let v: Vec<f64> = serde_json::from_str(s).map_err(|e| format!("bad vector JSON: {e}"))?;
    if v.is_empty() {
        return Err("vector JSON is empty".into());
    }
    if v.iter().any(|x| !x.is_finite()) {
        return Err("vector JSON contains non-finite values".into());
    }
    Ok(v.into_iter().map(|x| x as f32).collect())
}

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_bind_callback!(rrf_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let fts_name = bind_info.get_parameter_value(0).as_str().unwrap_or_default().to_string();
        let fts_query = bind_info.get_parameter_value(1).as_str().unwrap_or_default().to_string();
        let vec_dir = bind_info.get_parameter_value(2).as_str().unwrap_or_default().to_string();
        let vec_query = bind_info.get_parameter_value(3).as_str().unwrap_or_default().to_string();
        let k = bind_info.get_named_parameter_value("rrf_k").as_i64().unwrap_or(60);
        let limit = bind_info.get_named_parameter_value("top_k").as_i64().unwrap_or(10);
        let vec_fetch = bind_info.get_named_parameter_value("vec_fetch").as_i64().unwrap_or(50);

        if !(1..=100_000).contains(&limit) {
            bind_info.set_error("tantivy_rrf_hybrid: top_k must be between 1 and 100000");
            return;
        }
        if k < 0 {
            bind_info.set_error("tantivy_rrf_hybrid: rrf_k must be >= 0");
            return;
        }
        if !(1..=100_000).contains(&vec_fetch) {
            bind_info.set_error("tantivy_rrf_hybrid: vec_fetch must be between 1 and 100000");
            return;
        }
        if !search::is_safe_index_name(&fts_name) {
            bind_info.set_error("tantivy_rrf_hybrid: bad fts index name");
            return;
        }
        if !db.registry().contains_key(&fts_name) {
            bind_info.set_error(&format!(
                "tantivy_rrf_hybrid: no persistent index '{fts_name}' is registered"
            ));
            return;
        }
        if vec_dir.trim().is_empty() {
            bind_info.set_error("tantivy_rrf_hybrid: vec_dir (turbovec IVF output dir) is required");
            return;
        }
        if parse_f32_json(&vec_query).is_err() {
            bind_info.set_error("tantivy_rrf_hybrid: vec_query must be a JSON array of numbers");
            return;
        }

        bind_info
            .add_result_column("doc_id", TypeId::BigInt)
            .add_result_column("rrf_score", TypeId::Double)
            .add_result_column("fts_rank", TypeId::BigInt)
            .add_result_column("vec_rank", TypeId::BigInt)
            .add_result_column("fts_score", TypeId::Double)
            .add_result_column("vec_score", TypeId::Double)
            .set_cardinality(limit as u64, false);
        FfiBindData::<RrfBind>::set(
            info,
            RrfBind { fts_name, fts_query, vec_dir, vec_query, k, limit, vec_fetch },
        );
    }
});

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_init_callback!(rrf_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<RrfBind>::get_from_init(info) else {
            FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
            return;
        };

        // ── FTS half: reuse the persistent-search path (BM25, no boosts) ──
        let fts_hits = {
            match db.registry().get(&bind.fts_name).cloned() {
                Some(idx) => {
                    match search::persistent_search_boosted(
                        &idx, &bind.fts_query, bind.limit.max(bind.vec_fetch) as usize, &Vec::new(),
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            init_info.set_error(&format!("tantivy_rrf_hybrid (fts): {e}"));
                            FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
                            return;
                        }
                    }
                }
                None => {
                    init_info.set_error("tantivy_rrf_hybrid: fts index vanished");
                    FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
                    return;
                }
            }
        };

        // ── vector half: turbovec IdMapIndex from .tv in vec_dir ──
        let query_vec = match parse_f32_json(&bind.vec_query) {
            Ok(v) => v,
            Err(e) => {
                init_info.set_error(&format!("tantivy_rrf_hybrid: {e}"));
                FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
                return;
            }
        };
        let tv_path = std::path::Path::new(&bind.vec_dir).join("index.tv");
        let idx = match turbovec::IdMapIndex::load(&tv_path) {
            Ok(i) => i,
            Err(e) => {
                init_info.set_error(&format!(
                    "tantivy_rrf_hybrid: cannot load turbovec index at {}: {e}",
                    tv_path.display()
                ));
                FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
                return;
            }
        };
        if idx.dim() != query_vec.len() {
            init_info.set_error(&format!(
                "tantivy_rrf_hybrid: query dim {} != index dim {}",
                query_vec.len(),
                idx.dim()
            ));
            FfiInitData::<RrfState>::set(info, RrfState { rows: Vec::new(), next: 0 });
            return;
        }
        let fetch = (bind.vec_fetch as usize).min(idx.len());
        let (vec_scores, vec_ids) = idx.search(&query_vec, fetch);

        // ── RRF fuse ──
        use std::collections::HashMap;
        let kk = bind.k as f64;
        let mut acc: HashMap<i64, (f64, i64, i64, i64, f64, f64)> = HashMap::new();
        for (rank, hit) in fts_hits.iter().enumerate() {
            let e = acc.entry(hit.doc_id).or_insert((0.0, 0, 0, 0, 0.0, 0.0));
            e.0 += 1.0 / (kk + rank as f64 + 1.0);
            e.2 = (rank + 1) as i64;
            e.4 = hit.score;
        }
        for qi in 0..idx_search_rows(&vec_ids, fetch) {
            let id = vec_ids[qi] as i64;
            let sc = vec_scores[qi] as f64;
            let rank = (vec_ids[..=qi].iter().rposition(|&x| x as i64 == id).unwrap_or(qi)) as i64;
            let e = acc.entry(id).or_insert((0.0, 0, 0, 0, 0.0, 0.0));
            e.0 += 1.0 / (kk + rank as f64 + 1.0);
            e.3 = rank + 1;
            e.5 = sc;
        }
        let mut rows: Vec<_> = acc.into_iter().map(|(id, v)| (id, v.0, v.2, v.3, v.4, v.5)).collect();
        rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then(a.0.cmp(&b.0)));
        rows.truncate(bind.limit as usize);
        FfiInitData::<RrfState>::set(info, RrfState { rows, next: 0 });
    }
});

/// IdMapIndex::search returns (scores, ids) row-major for ONE query as a flat
/// slice of len = clamped k; helper to get the effective row count.
#[cfg(not(target_arch = "wasm32"))]
fn idx_search_rows(ids: &[u64], fetch: usize) -> usize {
    ids.len().min(fetch)
}

#[cfg(not(target_arch = "wasm32"))]
quack_rs::table_scan_callback!(rrf_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<RrfState>::get_mut(info) else {
            chunk.set_size(0);
            return;
        };
        if state.next >= state.rows.len() {
            chunk.set_size(0);
            return;
        }
        let batch = (state.rows.len() - state.next).min(duckdb_vector_size() as usize);
        let mut w0 = chunk.writer(0);
        let mut w1 = chunk.writer(1);
        let mut w2 = chunk.writer(2);
        let mut w3 = chunk.writer(3);
        let mut w4 = chunk.writer(4);
        let mut w5 = chunk.writer(5);
        for i in 0..batch {
            let r = &state.rows[state.next + i];
            w0.write_i64(i, r.0);
            w1.write_f64(i, r.1);
            w2.write_i64(i, r.2);
            w3.write_i64(i, r.3);
            w4.write_f64(i, r.4);
            w5.write_f64(i, r.5);
        }
        state.next += batch;
        chunk.set_size(batch);
    }
});

struct PSearchBind {
    name: String,
    query: String,
    limit: i64,
    /// V3 field boosts parsed at bind: (field_name, factor).
    boosts: Vec<(String, f32)>,
    exact: bool,
}

struct PSearchState {
    hits: Vec<search::Hit>,
    next: usize,
}

quack_rs::table_bind_callback!(psearch_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let query = bind_info.get_parameter_value(1).as_str().unwrap_or_default();

        // `top_k` defaults to 10 (the persistent-search default) and shares
        // bm25_search's [1, 100_000] bounds: below 1 is a semantic error, and
        // above the cap the full-match-set collector allocation grows without
        // bound. Out-of-range values are rejected, never clamped.
        let limit = match bind_info.get_named_parameter_value("top_k").as_i64() {
            Some(v) if (1..=100_000).contains(&v) => v,
            Some(v) => {
                bind_info.set_error(&format!(
                    "tantivy_search_index: top_k must be between 1 and 100000 (got {v})"
                ));
                return;
            }
            None => setting_str(&bind_info, "tantivy_default_top_k")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|v| (1..=100_000).contains(v))
                .unwrap_or(10),
        };

        let mode = bind_info.get_named_parameter_value("mode").as_str().unwrap_or_default();
        let exact = match mode.as_str() {
            "" | "default" => false,
            "exact" => true,
            _ => {
                bind_info.set_error("mode must be default or exact");
                return;
            }
        };
        if exact && !bind_info.get_named_parameter_value("boosts").as_str().unwrap_or_default().is_empty() {
            bind_info.set_error("exact mode does not accept boosts");
            return;
        }
        // V3 field boosts: boosts := 'title:2.0, abstract:1.5' — applied to
        // the extra fields the index actually has.
        let boosts: Vec<(String, f32)> = match bind_info
            .get_named_parameter_value("boosts")
            .as_str()
        {
            Ok(x) if !x.trim().is_empty() => x
                .split(',')
                .filter_map(|pair| {
                    let pair = pair.trim();
                    if pair.is_empty() {
                        return None;
                    }
                    let (n, v) = pair.rsplit_once(':')?;
                    let v: f32 = v.trim().parse().ok()?;
                    if v.is_finite() && v >= 0.0 {
                        Some((n.trim().to_string(), v))
                    } else {
                        None
                    }
                })
                .collect(),
            _ => Vec::new(),
        };
        for (n, _) in &boosts {
            if !is_safe_identifier(n) {
                bind_info.set_error(&format!(
                    "tantivy_search_index: boosts field '{n}' must be an identifier"
                ));
                return;
            }
        }

        if !search::is_safe_index_name(&name) {
            bind_info.set_error(
                "tantivy_search_index: name must be a single identifier segment like 'my_index' or 'my-index'",
            );
            return;
        }
        // Bind-time existence check: a missing index is a clear, early error
        // (naming the two ways to create one) rather than a surprise at init.
        let registered = db.registry().contains_key(&name);
        if !registered {
            bind_info.set_error(&format!(
                "tantivy_search_index: no persistent index '{name}' is registered; \
                 create it with tantivy_create_index or tantivy_load_index \
                 (see tantivy_list() for registered names)"
            ));
            return;
        }

        bind_info
            .add_result_column("doc_id", TypeId::BigInt)
            .add_result_column("score", TypeId::Double)
            .set_cardinality(limit as u64, false);
        FfiBindData::<PSearchBind>::set(
            info,
            PSearchBind {
                name: name.trim().to_string(),
                query,
                limit,
                boosts,
                exact,
            },
        );
    }
});

quack_rs::table_init_callback!(psearch_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<PSearchBind>::get_from_init(info) else {
            FfiInitData::<PSearchState>::set(info, PSearchState { hits: Vec::new(), next: 0 });
            return;
        };

        // Clone the Arc out of the registry and release the lock before the
        // search (lock discipline: the registry lock is never held across a
        // query). A concurrent rebuild between bind and init is possible in
        // principle; re-checking here keeps the failure explicit.
        let idx: Arc<search::PersistentIndex> = match db.registry().get(&bind.name).cloned() {
            Some(i) => i,
            None => {
                init_info.set_error(&format!(
                    "tantivy_search_index: no persistent index '{}' is registered",
                    bind.name
                ));
                FfiInitData::<PSearchState>::set(info, PSearchState { hits: Vec::new(), next: 0 });
                return;
            }
        };

        let result = if bind.exact {
            search::literal(&idx, &bind.query, bind.limit as usize)
        } else {
            search::persistent_search_boosted(&idx, &bind.query, bind.limit as usize, &bind.boosts)
        };
        let hits = match result {
            Ok(h) => h,
            Err(e) => {
                init_info.set_error(&format!("tantivy_search_index: {e}"));
                FfiInitData::<PSearchState>::set(info, PSearchState { hits: Vec::new(), next: 0 });
                return;
            }
        };
        FfiInitData::<PSearchState>::set(info, PSearchState { hits, next: 0 });
    }
});

quack_rs::table_scan_callback!(psearch_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<PSearchState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.next >= state.hits.len() {
            unsafe { chunk.set_size(0) };
            return;
        }
        let batch = (state.hits.len() - state.next).min(duckdb_vector_size() as usize);
        let mut id_writer = unsafe { chunk.writer(0) };
        let mut score_writer = unsafe { chunk.writer(1) };
        for i in 0..batch {
            let hit = &state.hits[state.next + i];
            unsafe { id_writer.write_i64(i, hit.doc_id) };
            unsafe { score_writer.write_f64(i, hit.score) };
        }
        state.next += batch;
        unsafe { chunk.set_size(batch) };
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_list()
//   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
//
// A snapshot of the database-local registry of persistent indexes: one row
// per registered index, sorted by name. The snapshot is taken at init time
// (the registry lock is held only while copying the fields out), so a
// concurrent build/load cannot mutate the rows mid-scan.
// ─────────────────────────────────────────────────────────────────────────────

struct ListState {
    rows: Vec<(String, String, i64, String)>,
    next: usize,
}

quack_rs::table_bind_callback!(list_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        bind_info
            .add_result_column("name", TypeId::Varchar)
            .add_result_column("path", TypeId::Varchar)
            .add_result_column("docs", TypeId::BigInt)
            .add_result_column("language", TypeId::Varchar)
            .set_cardinality(0, false); // exact size unknown until the snapshot
    }
});

quack_rs::table_init_callback!(list_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        init_info.set_max_threads(1);
        let db = callback_db(init_info.get_extra_info());
        // Snapshot the registry (short lock, plain field copies out).
        let mut rows: Vec<(String, String, i64, String)> = db.registry()
            .iter()
            .map(|(name, idx)| {
                (
                    name.clone(),
                    idx.path.clone(),
                    idx.num_docs as i64,
                    idx.language.clone(),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        FfiInitData::<ListState>::set(info, ListState { rows, next: 0 });
    }
});

quack_rs::table_scan_callback!(list_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<ListState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.next >= state.rows.len() {
            unsafe { chunk.set_size(0) };
            return;
        }
        let batch = (state.rows.len() - state.next).min(duckdb_vector_size() as usize);
        let mut name_writer = unsafe { chunk.writer(0) };
        let mut path_writer = unsafe { chunk.writer(1) };
        let mut docs_writer = unsafe { chunk.writer(2) };
        let mut lang_writer = unsafe { chunk.writer(3) };
        for i in 0..batch {
            let row = &state.rows[state.next + i];
            unsafe {
                name_writer.write_varchar(i, &row.0);
                path_writer.write_varchar(i, &row.1);
                docs_writer.write_i64(i, row.2);
                lang_writer.write_varchar(i, &row.3);
            }
        }
        state.next += batch;
        unsafe { chunk.set_size(batch) }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: supported_languages() → lang VARCHAR
// (19 rows: 18 Snowball languages + `chinese (jieba)`, see language_display)
// ─────────────────────────────────────────────────────────────────────────────

struct LangState {
    next: usize,
}

quack_rs::table_bind_callback!(langs_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        bind_info
            .add_result_column("lang", TypeId::Varchar)
            .set_cardinality(search::SUPPORTED_LANGUAGES.len() as u64, true);
    }
});

quack_rs::table_init_callback!(langs_init, |info| {
    unsafe {
        InitInfo::new(info).set_max_threads(1);
        FfiInitData::<LangState>::set(info, LangState { next: 0 });
    }
});

quack_rs::table_scan_callback!(langs_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<LangState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        let langs = search::SUPPORTED_LANGUAGES;
        if state.next >= langs.len() {
            unsafe { chunk.set_size(0) };
            return;
        }
        let batch = (langs.len() - state.next).min(duckdb_vector_size() as usize);
        let mut writer = unsafe { chunk.writer(0) };
        for i in 0..batch {
            unsafe { writer.write_varchar(i, search::language_display(langs[state.next + i])) };
        }
        state.next += batch;
        unsafe { chunk.set_size(batch) }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_terms(table, text_column := 'body')
//   → term VARCHAR, df BIGINT
//
// The raw-term (surface-form) dictionary of a table's text column: every
// lowercased, unstemmed unicode word with its document frequency, sorted by
// (df DESC, term ASC). This is the correction-space dictionary for the typo
// tolerance macro layer (the fts `raw_dict` equivalent) — edit-distance
// correction must run against surface spellings, not stems.
//
// Ephemeral like `bm25_search`: the dictionary is built in RAM on each call
// from the table's current rows, with the same MAX_DOCS / text-byte guards.
// ─────────────────────────────────────────────────────────────────────────────

struct TermsBind {
    table: String,
    text_column: String,
}

struct TermsState {
    terms: Vec<search::RawTerm>,
    next: usize,
}

quack_rs::table_bind_callback!(terms_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let table = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let text_column = match bind_info.get_named_parameter_value("text_column").as_str() {
            Ok(s) if !s.trim().is_empty() => s,
            _ => "body".to_string(),
        };

        if !is_safe_identifier(&table) {
            bind_info
                .set_error("tantivy_terms: table_name must be an identifier like 'docs' or 'main.docs'");
            return;
        }
        let text_column = text_column.trim().to_string();
        if !is_safe_identifier(&text_column) {
            bind_info.set_error("tantivy_terms: text_column must be an identifier (e.g. 'body')");
            return;
        }

        let probe = format!("SELECT {text_column}::VARCHAR FROM {table} LIMIT 0");
        match session(&db) {
            Ok(sess) => match sess.con.query(&probe) {
                Ok(_result) => {}
                Err(e) => {
                    bind_info
                        .set_error(&format!("tantivy_terms: cannot open table '{table}': {e}"));
                    return;
                }
            },
            Err(e) => {
                bind_info.set_error(e.message());
                return;
            }
        }

        bind_info
            .add_result_column("term", TypeId::Varchar)
            .add_result_column("df", TypeId::BigInt)
            .set_cardinality(0, false); // exact size unknown until the scan; unknown
        FfiBindData::<TermsBind>::set(
            info,
            TermsBind {
                table: table.trim().to_string(),
                text_column,
            },
        );
    }
});

quack_rs::table_init_callback!(terms_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<TermsBind>::get_from_init(info) else {
            FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
            return;
        };

        let sql = format!(
            "SELECT {text}::VARCHAR AS text FROM {table}",
            text = bind.text_column,
            table = bind.table
        );

        let mut texts: Vec<String> = Vec::new();
        {
            let sess = match session(&db) {
                Ok(s) => s,
                Err(e) => {
                    init_info.set_error(e.message());
                    FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                    return;
                }
            };
            // Same cheap pre-check as bm25_search: measure before materializing.
            let probe_sql = format!(
                "SELECT count(*)::BIGINT, COALESCE(sum(LENGTH({text})::BIGINT), 0)::BIGINT \
                 FROM {table}",
                text = bind.text_column,
                table = bind.table,
            );
            let mut p = match sess.con.query(&probe_sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("tantivy_terms: {e}"));
                    FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                    return;
                }
            };
            let chunk = match p.next_chunk() {
                Ok(Some(c)) => c,
                Ok(None) => {
                    init_info.set_error("tantivy_terms: pre-check returned no rows");
                    FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                    return;
                }
                Err(e) => {
                    init_info.set_error(&format!("tantivy_terms: {e}"));
                    FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                    return;
                }
            };
            let r = unsafe { chunk.reader(0) };
            let c = unsafe { chunk.reader(1) };
            let row_count = unsafe { r.read_i64(0) } as u64;
            let text_len = unsafe { c.read_i64(0) } as u64;
            let text_cap = (search::MAX_DOCS * 1024) as u64;
            if row_count > search::MAX_DOCS as u64 {
                init_info.set_error(&format!(
                    "tantivy_terms: table '{table}' has {n} rows; the limit is {d} rows — narrow the corpus with a WHERE clause or a filtered view",
                    table = bind.table,
                    n = row_count,
                    d = search::MAX_DOCS
                ));
                FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                return;
            }
            if text_len > text_cap {
                init_info.set_error(&format!(
                    "tantivy_terms: table '{table}' holds {t} bytes of text across {n} rows; the limit is {cap} bytes — narrow the corpus",
                    table = bind.table,
                    t = text_len,
                    n = row_count,
                    cap = text_cap
                ));
                FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                return;
            }
            let mut result = match sess.con.query(&sql) {
                Ok(r) => r,
                Err(e) => {
                    init_info.set_error(&format!("tantivy_terms: {e}"));
                    FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                    return;
                }
            };
            loop {
                match result.next_chunk() {
                    Ok(Some(chunk)) => {
                        let d: &DataChunk = &chunk;
                        let text_reader = unsafe { d.reader(0) };
                        for row in 0..d.size() {
                            if !unsafe { text_reader.is_valid(row) } {
                                continue; // NULL/missing text → skip
                            }
                            let text = unsafe { text_reader.read_str(row) }.to_string();
                            if text.len() > search::MAX_TEXT_BYTES {
                                init_info.set_error(&format!(
                                    "tantivy_terms: a row in '{table}' exceeds the {b}-byte per-text limit",
                                    table = bind.table,
                                    b = search::MAX_TEXT_BYTES
                                ));
                                FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                                return;
                            }
                            texts.push(text);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        init_info.set_error(&format!("tantivy_terms: {e}"));
                        FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                        return;
                    }
                }
            }
            // `result`, `p`, and `sess` (session lock + re-entry mark) drop here.
        }

        let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
        let terms = match search::raw_term_dictionary(&refs) {
            Ok(t) => t,
            Err(e) => {
                init_info.set_error(&format!("tantivy_terms: {e}"));
                FfiInitData::<TermsState>::set(info, TermsState { terms: Vec::new(), next: 0 });
                return;
            }
        };
        FfiInitData::<TermsState>::set(info, TermsState { terms, next: 0 });
    }
});

quack_rs::table_scan_callback!(terms_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<TermsState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.next >= state.terms.len() {
            unsafe { chunk.set_size(0) };
            return;
        }
        let batch = (state.terms.len() - state.next).min(duckdb_vector_size() as usize);
        let mut term_writer = unsafe { chunk.writer(0) };
        let mut df_writer = unsafe { chunk.writer(1) };
        for i in 0..batch {
            let t = &state.terms[state.next + i];
            unsafe {
                term_writer.write_varchar(i, t.term.as_str());
                df_writer.write_i64(i, t.df);
            }
        }
        state.next += batch;
        unsafe { chunk.set_size(batch) }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_save_index(name, [path := ''])
//   → name VARCHAR, path VARCHAR, docs BIGINT
//
// Copies the directory of the registered index `name` to `path`, or (when
// `path` is omitted) simply reports where the index currently lives. The copy
// is a full recursive copy of every file in the index directory (including
// the `__tantivy_meta.json` provenance sidecar), so the destination is a
// complete, loadable index: `tantivy_load_index` works on it from any other
// process. Guards: the destination must not be an ancestor/descendant of the
// source (recursion hazard), and if it exists it must be EMPTY (never a
// silent overwrite). The running index keeps reading from its original
// location — save is a backup/transfer primitive, not a move.
// ─────────────────────────────────────────────────────────────────────────────

/// True if `desc` is `anc` itself or nested inside it.
fn is_ancestor_or_self(anc: &std::path::Path, desc: &std::path::Path) -> bool {
    if anc == desc {
        return true;
    }
    let mut cur = desc;
    loop {
        match cur.parent() {
            Some(p) if p == anc => return true,
            Some(p) => cur = p,
            None => return false,
        }
    }
}

/// Recursively copy every entry of `src` into `dst` (which must exist and be
/// empty; nested directories are created as needed).
fn copy_index_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let e = entry?;
        let target = dst.join(e.file_name());
        if e.path().is_dir() {
            std::fs::create_dir_all(&target)?;
            copy_index_dir(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), &target)?;
        }
    }
    Ok(())
}

struct SaveBind {
    name: String,
    path: String,
}

struct SaveState {
    name: String,
    path: String,
    docs: i64,
    done: bool,
}

quack_rs::table_bind_callback!(save_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        let path = match bind_info.get_named_parameter_value("path").as_str() {
            Ok(s) if !s.trim().is_empty() => s.to_string(),
            _ => String::new(),
        };

        if !search::is_safe_index_name(&name) {
            bind_info.set_error(
                "tantivy_save_index: name must be a single identifier segment like 'my_index' or 'my-index'",
            );
            return;
        }
        let registered = db.registry().contains_key(&name);
        if !registered {
            bind_info.set_error(&format!(
                "tantivy_save_index: no persistent index '{name}' is registered; \
                 create it with tantivy_create_index or tantivy_load_index \
                 (see tantivy_list() for registered names)"
            ));
            return;
        }

        bind_info
            .add_result_column("name", TypeId::Varchar)
            .add_result_column("path", TypeId::Varchar)
            .add_result_column("docs", TypeId::BigInt)
            .set_cardinality(1, true);
        FfiBindData::<SaveBind>::set(info, SaveBind { name: name.trim().to_string(), path });
    }
});

quack_rs::table_init_callback!(save_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<SaveBind>::get_from_init(info) else {
            FfiInitData::<SaveState>::set(
                info,
                SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
            );
            return;
        };

        let _build_guard = CREATE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let idx: Arc<search::PersistentIndex> = match db.registry().get(&bind.name).cloned() {
            Some(i) => i,
            None => {
                init_info.set_error(&format!(
                    "tantivy_save_index: no persistent index '{}' is registered",
                    bind.name
                ));
                FfiInitData::<SaveState>::set(
                    info,
                    SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                );
                return;
            }
        };

        let src = std::path::Path::new(&idx.path);
        let dst = if bind.path.trim().is_empty() {
            src.to_path_buf() // no path given: just report where it lives
        } else {
            std::path::PathBuf::from(bind.path.trim())
        };

        if dst != src {
            // Recursion hazard: never copy a tree into (or onto) itself.
            if is_ancestor_or_self(&dst, src) || is_ancestor_or_self(src, &dst) {
                init_info.set_error(&format!(
                    "tantivy_save_index: destination '{}' must not be inside (or contain) the index directory '{}'",
                    dst.display(), src.display()
                ));
                FfiInitData::<SaveState>::set(
                    info,
                    SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                );
                return;
            }
            // Never overwrite: an existing destination must be empty.
            if dst.exists() {
                let non_empty = match std::fs::read_dir(&dst) {
                    Ok(mut it) => it.next().is_some(),
                    Err(e) => {
                        init_info.set_error(&format!(
                            "tantivy_save_index: destination '{}' is not a directory: {e}",
                            dst.display()
                        ));
                        FfiInitData::<SaveState>::set(
                            info,
                            SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                        );
                        return;
                    }
                };
                if non_empty {
                    init_info.set_error(&format!(
                        "tantivy_save_index: destination '{}' exists and is not empty; refusing to overwrite",
                        dst.display()
                    ));
                    FfiInitData::<SaveState>::set(
                        info,
                        SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                    );
                    return;
                }
            }
            if let Err(e) = std::fs::create_dir_all(&dst) {
                init_info.set_error(&format!(
                    "tantivy_save_index: cannot create destination '{}': {e}",
                    dst.display()
                ));
                FfiInitData::<SaveState>::set(
                    info,
                    SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                );
                return;
            }
            if let Err(e) = copy_index_dir(src, &dst) {
                init_info.set_error(&format!(
                    "tantivy_save_index: cannot copy '{}' → '{}': {e}",
                    src.display(), dst.display()
                ));
                FfiInitData::<SaveState>::set(
                    info,
                    SaveState { name: String::new(), path: String::new(), docs: 0, done: true },
                );
                return;
            }
        }

        FfiInitData::<SaveState>::set(
            info,
            SaveState {
                name: bind.name.clone(),
                path: dst.to_string_lossy().into_owned(),
                docs: idx.num_docs as i64,
                done: false,
            },
        );
    }
});

quack_rs::table_scan_callback!(save_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<SaveState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.done {
            unsafe { chunk.set_size(0) };
            return;
        }
        let mut name_writer = unsafe { chunk.writer(0) };
        let mut path_writer = unsafe { chunk.writer(1) };
        let mut docs_writer = unsafe { chunk.writer(2) };
        unsafe {
            name_writer.write_varchar(0, &state.name);
            path_writer.write_varchar(0, &state.path);
            docs_writer.write_i64(0, state.docs);
        }
        state.done = true;
        unsafe { chunk.set_size(1) };
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Table function: tantivy_load_index(name, path := '...')
//   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
//
// Opens the persistent index stored at `path` (a directory produced by
// `tantivy_create_index` / `tantivy_save_index` in any process) read-only and
// registers it under `name` in this database's registry. `path` is a NAMED
// parameter (style-consistent with `tantivy_save_index`'s `path := ...`), but
// it is REQUIRED: omitting it (or passing NULL/empty) is a bind-time error.
// The registry is database-local, so `name` must not already be registered
// here (clear error; v0.3 has no drop function — replace an index by
// rebuilding it under a fresh name or in a fresh process).
// ─────────────────────────────────────────────────────────────────────────────

struct LoadBind {
    name: String,
    path: String,
}

struct LoadState {
    name: String,
    path: String,
    docs: i64,
    language: String,
    done: bool,
}

quack_rs::table_bind_callback!(load_bind, |info| {
    unsafe {
        let bind_info = BindInfo::new(info);
        let db = callback_db(bind_info.get_extra_info());
        let name = bind_info.get_parameter_value(0).as_str().unwrap_or_default();
        // `path` is a NAMED parameter (style match with `tantivy_save_index`),
        // so it cannot be read positionally: read it by name. Missing/null/
        // empty all fall through to the required-`path` error below.
        let path = match bind_info.get_named_parameter_value("path").as_str() {
            Ok(s) if !s.trim().is_empty() => s.to_string(),
            _ => String::new(),
        };

        if !search::is_safe_index_name(&name) {
            bind_info.set_error(
                "tantivy_load_index: name must be a single identifier segment like 'my_index' or 'my-index'",
            );
            return;
        }
        if path.trim().is_empty() {
            bind_info.set_error(
                "tantivy_load_index: path (the index directory) is required",
            );
            return;
        }
        let registered = db.registry().contains_key(&name);
        if registered {
            bind_info.set_error(&format!(
                "tantivy_load_index: index '{name}' is already registered in this database; \
                 use a different name or a fresh database"
            ));
            return;
        }

        bind_info
            .add_result_column("name", TypeId::Varchar)
            .add_result_column("path", TypeId::Varchar)
            .add_result_column("docs", TypeId::BigInt)
            .add_result_column("language", TypeId::Varchar)
            .set_cardinality(1, true);
        FfiBindData::<LoadBind>::set(
            info,
            LoadBind {
                name: name.trim().to_string(),
                path: path.trim().to_string(),
            },
        );
    }
});

quack_rs::table_init_callback!(load_init, |info| {
    unsafe {
        let init_info = InitInfo::new(info);
        let db = callback_db(init_info.get_extra_info());
        init_info.set_max_threads(1);

        let Some(bind) = FfiBindData::<LoadBind>::get_from_init(info) else {
            FfiInitData::<LoadState>::set(
                info,
                LoadState {
                    name: String::new(),
                    path: String::new(),
                    docs: 0,
                    language: String::new(),
                    done: true,
                },
            );
            return;
        };

        let _build_guard = CREATE_INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let idx = match search::open_persistent(&bind.name, std::path::Path::new(&bind.path)) {
            Ok(i) => i,
            Err(e) => {
                init_info.set_error(&format!("tantivy_load_index: {e}"));
                FfiInitData::<LoadState>::set(
                    info,
                    LoadState {
                        name: String::new(),
                        path: String::new(),
                        docs: 0,
                        language: String::new(),
                        done: true,
                    },
                );
                return;
            }
        };
        let out = LoadState {
            name: idx.name.clone(),
            path: idx.path.clone(),
            docs: idx.num_docs as i64,
            language: idx.language.clone(),
            done: false,
        };
        // Re-check + insert: a concurrent load of the same name must lose
        // with a clear error, never a silent duplicate/overwrite.
        match db.registry().entry(out.name.clone()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Arc::new(idx));
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                init_info.set_error(&format!(
                    "tantivy_load_index: index '{}' was registered concurrently",
                    out.name
                ));
                return;
            }
        }

        FfiInitData::<LoadState>::set(info, out);
    }
});

quack_rs::table_scan_callback!(load_scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<LoadState>::get_mut(info) else {
            unsafe { chunk.set_size(0) };
            return;
        };
        if state.done {
            unsafe { chunk.set_size(0) };
            return;
        }
        let mut name_writer = unsafe { chunk.writer(0) };
        let mut path_writer = unsafe { chunk.writer(1) };
        let mut docs_writer = unsafe { chunk.writer(2) };
        let mut lang_writer = unsafe { chunk.writer(3) };
        unsafe {
            name_writer.write_varchar(0, &state.name);
            path_writer.write_varchar(0, &state.path);
            docs_writer.write_i64(0, state.docs);
            lang_writer.write_varchar(0, &state.language);
        }
        state.done = true;
        unsafe { chunk.set_size(1) };
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Scalar: tokenize(VARCHAR) → VARCHAR[], tokenize(VARCHAR, VARCHAR) → VARCHAR[]
// ─────────────────────────────────────────────────────────────────────────────

quack_rs::scalar_callback!(tokenize_default_fn, |info, input, output| {
    unsafe {
        let reader = VectorReader::new(input, 0);
        let row_count = reader.row_count();
        let fn_info = ScalarFunctionInfo::new(info);
        let mut builder = ListBuilder::new(output).with_element_limit(1_000_000);
        for row in 0..row_count {
            if !reader.is_valid(row) {
                builder.push_row(row, 0, |_, _| {});
                VectorWriter::from_vector(output).set_null(row);
                continue;
            }
            let text = reader.read_str(row);
            match search::tokenize_default(text) {
                Ok(toks) => {
                    let n = toks.len();
                    let toks = toks;
                    builder.push_row(row, n, |w, base| {
                        for (i, t) in toks.iter().enumerate() {
                            w.write_varchar(base + i, t);
                        }
                    });
                }
                Err(e) => {
                    fn_info.set_error(&format!("tokenize: {e}"));
                    return;
                }
            }
        }
        // P1-2: overflow must be an error, never a silent NULL row.
        // (checked before finish(), which consumes the builder)
        if builder.overflowed() {
            fn_info.set_error("tokenize: total output exceeds 1,000,000 elements per call; process smaller batches");
        }
        builder.finish();
    }
});

quack_rs::scalar_callback!(tokenize_lang_fn, |info, input, output| {
    unsafe {
        let text_reader = VectorReader::new(input, 0);
        let lang_reader = VectorReader::new(input, 1);
        let row_count = text_reader.row_count();
        let fn_info = ScalarFunctionInfo::new(info);
        let mut builder = ListBuilder::new(output).with_element_limit(1_000_000);
        for row in 0..row_count {
            if !text_reader.is_valid(row) {
                builder.push_row(row, 0, |_, _| {});
                VectorWriter::from_vector(output).set_null(row);
                continue;
            }
            let text = text_reader.read_str(row);
            let lang = if lang_reader.is_valid(row) {
                let l = lang_reader.read_str(row);
                if l.trim().is_empty() {
                    "english".to_string()
                } else {
                    l.to_string()
                }
            } else {
                "english".to_string()
            };
            match search::tokenize_lang(text, &lang) {
                Ok(toks) => {
                    let n = toks.len();
                    let toks = toks;
                    builder.push_row(row, n, |w, base| {
                        for (i, t) in toks.iter().enumerate() {
                            w.write_varchar(base + i, t);
                        }
                    });
                }
                Err(e) => {
                    fn_info.set_error(&format!("tokenize: {e}"));
                    return;
                }
            }
        }
        // P1-2: overflow must be an error, never a silent NULL row.
        // (checked before finish(), which consumes the builder)
        if builder.overflowed() {
            fn_info.set_error("tokenize: total output exceeds 1,000,000 elements per call; process smaller batches");
        }
        builder.finish();
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Scalar: tantivy_stem(VARCHAR, VARCHAR) → VARCHAR
// ─────────────────────────────────────────────────────────────────────────────

quack_rs::scalar_callback!(stem_fn, |info, input, output| {
    unsafe {
        let word_reader = VectorReader::new(input, 0);
        let lang_reader = VectorReader::new(input, 1);
        let row_count = word_reader.row_count();
        let mut writer = VectorWriter::new(output);
        let fn_info = ScalarFunctionInfo::new(info);
        for row in 0..row_count {
            if !word_reader.is_valid(row) || !lang_reader.is_valid(row) {
                writer.set_null(row);
                continue;
            }
            let word = word_reader.read_str(row);
            let lang = lang_reader.read_str(row);
            let lang = if lang.trim().is_empty() { "english" } else { lang };
            match search::stem(word, lang) {
                Ok(s) => writer.write_varchar(row, &s),
                Err(e) => {
                    fn_info.set_error(&format!("tantivy_stem: {e}"));
                    return;
                }
            }
        }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Scalar: bm25_score(doc, query[, language]) → DOUBLE
// ─────────────────────────────────────────────────────────────────────────────

quack_rs::scalar_callback!(bm25_score_2_fn, |info, input, output| {
    unsafe {
        let doc_reader = VectorReader::new(input, 0);
        let query_reader = VectorReader::new(input, 1);
        let row_count = doc_reader.row_count();
        let mut writer = VectorWriter::new(output);
        let fn_info = ScalarFunctionInfo::new(info);
        for row in 0..row_count {
            if !doc_reader.is_valid(row) || !query_reader.is_valid(row) {
                writer.set_null(row);
                continue;
            }
            let doc = doc_reader.read_str(row);
            let query = query_reader.read_str(row);
            match search::bm25_score(doc, query, "english") {
                Ok(s) => writer.write_f64(row, s),
                Err(e) => {
                    fn_info.set_error(&format!("bm25_score: {e}"));
                    return;
                }
            }
        }
    }
});

quack_rs::scalar_callback!(bm25_score_3_fn, |info, input, output| {
    unsafe {
        let doc_reader = VectorReader::new(input, 0);
        let query_reader = VectorReader::new(input, 1);
        let lang_reader = VectorReader::new(input, 2);
        let row_count = doc_reader.row_count();
        let mut writer = VectorWriter::new(output);
        let fn_info = ScalarFunctionInfo::new(info);
        for row in 0..row_count {
            if !doc_reader.is_valid(row) || !query_reader.is_valid(row) {
                writer.set_null(row);
                continue;
            }
            let doc = doc_reader.read_str(row);
            let query = query_reader.read_str(row);
            let lang = if lang_reader.is_valid(row) {
                let l = lang_reader.read_str(row);
                if l.trim().is_empty() {
                    "english".to_string()
                } else {
                    l.to_string()
                }
            } else {
                "english".to_string()
            };
            match search::bm25_score(doc, query, &lang) {
                Ok(s) => writer.write_f64(row, s),
                Err(e) => {
                    fn_info.set_error(&format!("bm25_score: {e}"));
                    return;
                }
            }
        }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Scalar: tantivy_version() → VARCHAR (zero-arg)
// ─────────────────────────────────────────────────────────────────────────────

quack_rs::scalar_callback!(tantivy_version_fn, |_info, input, output| {
    unsafe {
        let row_count = duckdb_data_chunk_get_size(input) as usize;
        let mut writer = VectorWriter::new(output);
        let version = search::tantivy_version();
        for row in 0..row_count {
            writer.write_varchar(row, &version);
        }
    }
});

// tantivy_snippet(index_name, query, text) — highlighted fragment of `text`
// for `query`, using the named persistent index's corpus statistics and its
// own tokenizer (Snowball stem or jieba per the index language). Markers are
// [HIGHLIGHT]/[/HIGHLIGHT]; the caller renders (and HTML-escapes).
quack_rs::scalar_callback!(tantivy_snippet_fn, |info, input, output| {
    unsafe {
        let fn_info = ScalarFunctionInfo::new(info);
        let db = callback_db(fn_info.get_extra_info());
        let name_reader = VectorReader::new(input, 0);
        let query_reader = VectorReader::new(input, 1);
        let text_reader = VectorReader::new(input, 2);
        let row_count = name_reader.row_count();
        let mut writer = VectorWriter::new(output);

        // Rows are processed one at a time, but the SnippetGenerator (query →
        // IDF-weighted terms) only depends on (name, query) — cache the last
        // pair per chunk so a JOIN over N docs with one query parses once.
        // (The generator itself lives in search::snippet; the cache here is
        // just the lookup of the registry Arc, which is already cheap. The
        // heavier parse+create is re-done per row only when the query varies
        // per row, which is the rare path.)
        for row in 0..row_count {
            if !name_reader.is_valid(row) || !query_reader.is_valid(row) || !text_reader.is_valid(row)
            {
                writer.set_null(row);
                continue;
            }
            let name = name_reader.read_str(row);
            let query = query_reader.read_str(row);
            let text = text_reader.read_str(row);

            // NOTE: unlike the table functions, a scalar callback cannot
            // abort the query with set_error in DuckDB 2.0 unless the
            // function is registered as fallible (a C++ API not exposed via
            // the C API) — an execution-time error here would surface as an
            // INTERNAL assertion. So invalid input degrades to NULL:
            // unknown/unsafe index name → NULL (COALESCE if a fragment is
            // wanted regardless); only (name,query,text) shape errors that
            // tantivy itself raises still error out via set_error, which we
            // avoid entirely by validating shapes before calling in.
            if !search::is_safe_index_name(&name) {
                writer.set_null(row);
                continue;
            }
            let idx = {
                let reg = db.registry();
                match reg.get(name.trim()) {
                    Some(i) => i.clone(),
                    None => {
                        writer.set_null(row);
                        continue;
                    }
                }
            };
            match search::snippet(&idx, query, text) {
                Ok(s) => writer.write_varchar(row, &s),
                Err(_) => {
                    // BadQuery/text-length: degrade to NULL rather than an
                    // internal assertion (see note above).
                    writer.set_null(row);
                }
            }
        }
    }
});

// ─────────────────────────────────────────────────────────────────────────────
// Registration + entry point
// ─────────────────────────────────────────────────────────────────────────────

unsafe fn register_all(con: &Connection) -> Result<(), ExtensionError> {
    // Keep at most one dedicated SQL connection alive per process. Holding
    // an owned connection per catalog would pin every database indefinitely.
    let _guard = REGISTRATION.lock().unwrap_or_else(|e| e.into_inner());
    let db = Arc::new(DatabaseState {
        owns_session: SESSION.get().is_none(),
        indexes: Mutex::new(HashMap::new()),
    });

    // P1b SQL knobs: SET tantivy_default_language = 'chinese' /
    // SET tantivy_default_top_k = 50 — read at bind time as the fallback for
    // the language / top_k named parameters (explicit args always win).
    // Registered as SESSION-scope settings; RESET restores the defaults.
    unsafe {
        ConfigOptionBuilder::try_new("tantivy_default_language")?
            .description("Default language for tantivy indexes when the language parameter is omitted")?
            .option_type(TypeId::Varchar)
            .default_value("english")?
            .scope(ConfigOptionScope::Session)
            .register(con.as_raw_connection())?;
        ConfigOptionBuilder::try_new("tantivy_default_top_k")?
            .description("Default top_k for tantivy_search_index when top_k is omitted")?
            .option_type(TypeId::BigInt)
            .default_value("10")?
            .scope(ConfigOptionScope::Session)
            .register(con.as_raw_connection())?;
    }

    con.register_table(
        TableFunctionBuilder::new("tantivy_index_tokens")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .bind(index_tokens::bind)
            .init(index_tokens::init)
            .scan(index_tokens::scan),
    )?;

    // bm25_search(table, query, id_column := '', text_column := 'body',
    //             language := 'english', top_k := 100)
    // table and query are the only required (positional) parameters; the rest
    // are named parameters with defaults, so `bm25_search('docs','cat')` works
    // out of the box. (`top_k` rather than `limit` — `limit` is a reserved SQL
    // keyword and cannot be used as a named-argument name.)
    con.register_table(
        TableFunctionBuilder::new("bm25_search")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .named_param("id_column", TypeId::Varchar)
            .named_param("text_column", TypeId::Varchar)
            .named_param("language", TypeId::Varchar)
            .named_param("top_k", TypeId::BigInt)
            .bind(bm25_bind)
            .init(bm25_init)
            .scan(bm25_scan),
    )?;

    // tantivy_create_index(name, table, [id_column := ''], [text_column := 'body'],
    //                      [language := 'english'], [path := ''],
    //                      [writer_heap_mb := 0], [writer_threads := 0])
    // writer_heap_mb / writer_threads size the tantivy indexing pool: 0 = auto
    // (one thread per core, capped at 8, 15 MB each).
    //   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
    // Builds the persistent on-disk index and registers it (see the section
    // note above the callbacks).
    con.register_table(
        TableFunctionBuilder::new("tantivy_create_index")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .named_param("id_column", TypeId::Varchar)
            .named_param("text_column", TypeId::Varchar)
            .named_param("language", TypeId::Varchar)
            .named_param("path", TypeId::Varchar)
            .named_param("extra_fields", TypeId::Varchar)
            .named_param("writer_heap_mb", TypeId::BigInt)
            .named_param("writer_threads", TypeId::BigInt)
            .named_param("ngram_min", TypeId::BigInt)
            .named_param("ngram_max", TypeId::BigInt)
            .named_param("store_body", TypeId::Boolean)
            .named_param("user_terms", TypeId::Varchar)
            .bind(create_bind)
            .init(create_init)
            .scan(create_scan),
    )?;

    // tantivy_upsert_index(name, table, [id_column := 'id'], [text_column := 'body'],
    //                      [extra_fields := ''])
    //   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
    // tantivy_remove_index(name, table, [id_column := 'id'])
    //   → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
    // Incremental ("half-live") writes: apply a delta to an existing persistent
    // index instead of rebuilding it from a table. Both return the post-mutation
    // doc count so the caller can confirm the commit. Native only — wasm
    // indexes live in a RAM directory and cannot be reopened after a commit.
    #[cfg(not(target_arch = "wasm32"))]
    {
        con.register_table(
            TableFunctionBuilder::new("tantivy_upsert_index")
                .extra_info(share_db(&db), drop_db)
                .param(TypeId::Varchar)
                .param(TypeId::Varchar)
                .named_param("id_column", TypeId::Varchar)
                .named_param("text_column", TypeId::Varchar)
                .named_param("extra_fields", TypeId::Varchar)
                .named_param("writer_heap_mb", TypeId::BigInt)
                .named_param("writer_threads", TypeId::BigInt)
                .bind(upsert_bind)
                .init(upsert_init)
                .scan(upsert_scan),
        )?;
        con.register_table(
            TableFunctionBuilder::new("tantivy_remove_index")
                .extra_info(share_db(&db), drop_db)
                .param(TypeId::Varchar)
                .param(TypeId::Varchar)
                .named_param("id_column", TypeId::Varchar)
                .named_param("writer_heap_mb", TypeId::BigInt)
                .named_param("writer_threads", TypeId::BigInt)
                .bind(remove_bind)
                .init(remove_init)
                .scan(remove_scan),
        )?;
    }

    // tantivy_search_index(name, query, [top_k := 10])
    //   → doc_id BIGINT, score DOUBLE  (same tie-break as bm25_search)
    con.register_table(
        TableFunctionBuilder::new("tantivy_search_index")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .named_param("top_k", TypeId::BigInt)
            .named_param("boosts", TypeId::Varchar)
            .named_param("mode", TypeId::Varchar)
            .bind(psearch_bind)
            .init(psearch_init)
            .scan(psearch_scan),
    )?;

    // tantivy_list() → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
    // (snapshot of the database-local registry of persistent indexes)
    // tantivy_rrf_hybrid(fts_name, fts_query, vec_dir, vec_query_json,
    //                    [rrf_k := 60], [top_k := 10], [vec_fetch := 50])
    //   → doc_id, rrf_score, fts_rank, vec_rank, fts_score, vec_score
    // Reciprocal Rank Fusion of tantivy BM25 + turbovec IVF vector search.
    // vec_dir = the turboquant_build_ivf output dir (reads its index.tv).
    // Not registered on wasm32 (turbovec is 64-bit-only).
    #[cfg(not(target_arch = "wasm32"))]
    con.register_table(
        TableFunctionBuilder::new("tantivy_rrf_hybrid")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .named_param("rrf_k", TypeId::BigInt)
            .named_param("top_k", TypeId::BigInt)
            .named_param("vec_fetch", TypeId::BigInt)
            .bind(rrf_bind)
            .init(rrf_init)
            .scan(rrf_scan),
    )?;

    con.register_table(
        TableFunctionBuilder::new("tantivy_list")
            .extra_info(share_db(&db), drop_db)
            .bind(list_bind)
            .init(list_init)
            .scan(list_scan),
    )?;

    // tantivy_stats(name, query) — dryrun-style pre-execution estimate
    //   → num_docs BIGINT, segments BIGINT, query_terms VARCHAR[],
    //     estimated_postings_bytes BIGINT, total_index_bytes BIGINT,
    //     estimated_max_candidates BIGINT, confidence VARCHAR, notes VARCHAR
    // (inspired by duckdb-dryrun: analyze the query with the SAME chain the
    //  index uses, report what WOULD be touched, never execute the search)
    con.register_table(
        TableFunctionBuilder::new("tantivy_stats")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .bind(stats_bind)
            .init(stats_init)
            .scan(stats_scan),
    )?;

    // tantivy_save_index(name, [path := '']) → name VARCHAR, path VARCHAR, docs BIGINT
    // (copies the index directory; without `path` reports where it lives)
    con.register_table(
        TableFunctionBuilder::new("tantivy_save_index")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .named_param("path", TypeId::Varchar)
            .bind(save_bind)
            .init(save_init)
            .scan(save_scan),
    )?;

    // tantivy_load_index(name, path := '...') → name VARCHAR, path VARCHAR, docs BIGINT, language VARCHAR
    // (`path` is a named parameter like `tantivy_save_index`'s, but required —
    //  omitting it is a bind-time error; positional `path` no longer binds.)
    con.register_table(
        TableFunctionBuilder::new("tantivy_load_index")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .named_param("path", TypeId::Varchar)
            .bind(load_bind)
            .init(load_init)
            .scan(load_scan),
    )?;

    con.register_table(
        TableFunctionBuilder::new("supported_languages")
            .extra_info(share_db(&db), drop_db)
            .bind(langs_bind)
            .init(langs_init)
            .scan(langs_scan),
    )?;

    // tantivy_terms(table, text_column := 'body') → term VARCHAR, df BIGINT
    con.register_table(
        TableFunctionBuilder::new("tantivy_terms")
            .extra_info(share_db(&db), drop_db)
            .param(TypeId::Varchar)
            .named_param("text_column", TypeId::Varchar)
            .bind(terms_bind)
            .init(terms_init)
            .scan(terms_scan),
    )?;

    con.register_scalar_set(
        ScalarFunctionSetBuilder::new("tokenize")
            .overload(
                ScalarOverloadBuilder::new()
                    .param(TypeId::Varchar)
                    .returns_logical(LogicalType::list(TypeId::Varchar))
                    .function(tokenize_default_fn),
            )
            .overload(
                ScalarOverloadBuilder::new()
                    .param(TypeId::Varchar)
                    .param(TypeId::Varchar)
                    .returns_logical(LogicalType::list(TypeId::Varchar))
                    .function(tokenize_lang_fn),
            ),
    )?;

    con.register_scalar(
        ScalarFunctionBuilder::new("tantivy_stem")
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .returns(TypeId::Varchar)
            .function(stem_fn),
    )?;

    con.register_scalar_set(
        ScalarFunctionSetBuilder::new("bm25_score")
            .overload(
                ScalarOverloadBuilder::new()
                    .param(TypeId::Varchar)
                    .param(TypeId::Varchar)
                    .returns(TypeId::Double)
                    .function(bm25_score_2_fn),
            )
            .overload(
                ScalarOverloadBuilder::new()
                    .param(TypeId::Varchar)
                    .param(TypeId::Varchar)
                    .param(TypeId::Varchar)
                    .returns(TypeId::Double)
                    .function(bm25_score_3_fn),
            ),
    )?;

    con.register_scalar(
        ScalarFunctionBuilder::new("tantivy_version")
            .returns(TypeId::Varchar)
            .function(tantivy_version_fn),
    )?;

    con.register_scalar(
        ScalarFunctionBuilder::new("tantivy_snippet")
            .extra_info(share_db(&db), Some(drop_db))
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .param(TypeId::Varchar)
            .returns(TypeId::Varchar)
            .function(tantivy_snippet_fn),
    )?;

    if db.owns_session {
        SESSION.set(Mutex::new(con.open_connection()?))
            .map_err(|_| ExtensionError::new("tantivy session already initialized"))?;
    }
    Ok(())
}

quack_rs::entry_point_v2!(tantivy_init_c_api, quack_rs::abi::AbiPolicy::AllowUnknownEngine, |con| register_all(con));
