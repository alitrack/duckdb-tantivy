-- Run in the same DuckDB session as creation. Stop on any error.
RESET VARIABLE tv_terms;
SET VARIABLE tv_terms = (
    SELECT CASE
        WHEN count(*) NOT BETWEEN 1 AND 1024 THEN error('expected 1-1024 terms')
        WHEN count(term) <> count(*) OR bool_or(trim(term) = '' OR contains(term, ','))
            THEN error('expected one nonempty term per row')
        WHEN sum(octet_length(encode(term))) + count(*) - 1 > 32768
            THEN error('term list exceeds 32768 UTF-8 bytes')
        ELSE string_agg(term, ',' ORDER BY term)
    END
    FROM (SELECT term FROM business_terms LIMIT 1025) AS bounded
);
