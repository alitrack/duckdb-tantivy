#!/usr/bin/env bash
# Run from the repository root. A local macro stands in for the legacy name.
set -euo pipefail
actual=$(duckdb -no-agent -bail -list -noheader :memory: <<'SQL'
CREATE MACRO stem(x, lang) AS lower(x);
CREATE MACRO tantivy_stem(x, lang) AS lower(x);
CREATE MACRO mystem(x) AS lower(x);
CREATE MACRO cn(x) AS upper("STEM" (x, 'zh'));
CREATE MACRO terms(x) AS TABLE SELECT stem(x, 'zh');
CREATE VIEW direct_call AS SELECT stem('苹果', 'zh');
CREATE VIEW indirect_call AS SELECT cn('苹果');
CREATE VIEW unrelated AS SELECT mystem('x'), tantivy_stem('y', 'zh');
.read scripts/audit_stem.sql
SQL
)
expected='memory|main|macro|cn
memory|main|table_macro|terms
memory|main|view|direct_call'
if [[ "$actual" != "$expected" ]]; then
  printf 'Unexpected stem inventory\n%s\n' "$actual" >&2
  exit 1
fi
echo 'PASS stem inventory'
