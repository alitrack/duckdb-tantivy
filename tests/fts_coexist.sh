#!/usr/bin/env bash
# fts_coexist.sh — Tantivy 与官方 DuckDB FTS 共存验收 (docs/fts-coexist.md A1/A2)
# 用法: ./fts_coexist.sh <tantivy.duckdb_extension> <fts.duckdb_extension>
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "用法: $0 <tantivy.duckdb_extension> <fts.duckdb_extension>" >&2
  exit 2
fi
TANTIVY_EXT="$1"
FTS_EXT="$2"

# --- 缺依赖明确失败 ---
for dep in "$TANTIVY_EXT" "$FTS_EXT"; do
  if [[ ! -f "$dep" ]]; then
    echo "缺少依赖: 扩展文件不存在: $dep" >&2
    exit 1
  fi
done
if ! command -v duckdb >/dev/null 2>&1; then
  echo "缺少依赖: 未找到 duckdb 可执行文件" >&2
  exit 1
fi
DUCKDB=(duckdb -no-agent -unsigned -bail)

# Use a fresh in-memory database per invocation. Escape SQL string literals.
tv="LOAD '${TANTIVY_EXT//\'/\'\'}';"
fts="LOAD '${FTS_EXT//\'/\'\'}';"
"${DUCKDB[@]}" -c "
  $tv
  SELECT error('unexpected stem registration') WHERE
    (SELECT count(*) FROM duckdb_functions() WHERE function_name='stem') <> 0 OR
    (SELECT count(*) FROM duckdb_functions() WHERE function_name='tantivy_stem') <> 1;
  SELECT error('stem contract') WHERE
    tantivy_stem('running','') IS DISTINCT FROM 'run' OR
    tantivy_stem('苹果手机','zh') IS DISTINCT FROM '苹果手机' OR
    tantivy_stem(NULL,'english') IS NOT NULL OR tantivy_stem('running',NULL) IS NOT NULL;
  CREATE TEMP MACRO stem(w, lang) AS tantivy_stem(w, lang);
  SELECT error('legacy macro') WHERE stem('苹果','zh') IS DISTINCT FROM '苹果';
" >/dev/null
if msg=$("${DUCKDB[@]}" -c "$tv SELECT tantivy_stem('cats','klingon');" 2>&1); then
  echo 'Invalid language accepted' >&2
  exit 1
fi
[[ $msg == *'tantivy_stem:'* && $msg == *klingon* ]] || { echo "$msg" >&2; exit 1; }
echo 'PASS Tantivy alone'

run_coexist() {
  "${DUCKDB[@]}" -c "
    $1 $2
    SELECT error('coexistence') WHERE
      stem('running','english') IS DISTINCT FROM 'run' OR
      tantivy_stem('running','english') IS DISTINCT FROM 'run' OR
      tantivy_stem('苹果手机','chinese') IS DISTINCT FROM '苹果手机' OR
      tokenize('南京市长江大桥','chinese') IS DISTINCT FROM ['南京市','长江大桥'];
    CREATE TABLE docs(doc_id BIGINT, body VARCHAR);
    INSERT INTO docs VALUES (1,'the cat sat'), (2,'running dogs and cats'), (3,'南京市长江大桥');
    PRAGMA create_fts_index('docs','doc_id','body');
    SELECT error('Tantivy IDs') WHERE (SELECT list(doc_id ORDER BY doc_id)
      FROM bm25_search('docs','cat',id_column:='doc_id',text_column:='body')) IS DISTINCT FROM [1,2];
    SELECT error('FTS IDs') WHERE (SELECT list(doc_id ORDER BY doc_id) FROM docs
      WHERE fts_main_docs.match_bm25(doc_id,'cat') IS NOT NULL) IS DISTINCT FROM [1,2];
  " >/dev/null
  echo "PASS $3"
}
run_coexist "$fts" "$tv" fts_first
run_coexist "$tv" "$fts" tantivy_first
