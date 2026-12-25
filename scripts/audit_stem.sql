-- Read-only inventory of possible direct calls. Inspect ownership before editing.
WITH definitions AS (
    SELECT database_name, schema_name, function_type AS kind,
           function_name AS object_name, macro_definition AS body
    FROM duckdb_functions()
    WHERE NOT internal AND function_type IN ('macro', 'table_macro')
    UNION ALL
    SELECT database_name, schema_name, 'view', view_name, sql
    FROM duckdb_views()
    WHERE NOT internal
)
SELECT DISTINCT database_name, schema_name, kind, object_name
FROM definitions
WHERE regexp_matches(body, '(^|[^\p{L}\p{N}_$])(stem|"stem")\s*\(', 'i')
ORDER BY ALL;
