"""Run with trusted local Tantivy and FTS extensions matching the DuckDB host."""
import argparse
from multiprocessing import get_context
from pathlib import Path
from tempfile import TemporaryDirectory

import duckdb


def check(order, path):
    with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as db:
        for ext in order:
            db.load_extension(str(ext))
        run = db.execute
        run("CREATE TABLE docs(id BIGINT, body VARCHAR)")
        db.executemany("INSERT INTO docs VALUES (?, ?)", [
            (9, "非小细胞肺癌 cat"), (-2, "小细胞肺癌 cats"),
            (1, "Cafe\u0301_100% 😀"), (0, "café"), (4, "非小细胞 肺癌")
        ])
        run("PRAGMA create_fts_index('docs','id','body')")
        run("SELECT * FROM tantivy_create_index('lit','docs', id_column:='id', "
            "language:='chinese', user_terms:='非小细胞肺癌', ngram_min:=2, ngram_max:=3, store_body:=true, path:=?)",
            [str(path)]).fetchall()
        for name in ('lit', 'again'):
            if name == 'again':
                run("SELECT * FROM tantivy_load_index('again', path:=?)", [str(path)]).fetchall()
            for q in ('非小细胞肺癌', '小细胞肺癌', '肺', 'Café', 'café', '_100%', '😀', 'CAT'):
                expected = run("SELECT id, 1.0::DOUBLE FROM docs WHERE "
                               "contains(nfc_normalize(body), nfc_normalize(?)) ORDER BY id", [q]).fetchall()
                actual = run("SELECT * FROM tantivy_search_index(?,?,mode:='exact')", [name, q]).fetchall()
                if actual != expected:
                    raise AssertionError((order, name, q, actual, expected))
        if run("SELECT stem('running','english'), tantivy_stem('苹果','zh')").fetchone() != ('run', '苹果'):
            raise AssertionError('stemming')
        hits = run("SELECT id FROM docs WHERE fts_main_docs.match_bm25(id,'cat') IS NOT NULL ORDER BY id").fetchall()
        if hits != [(-2,), (9,)]:
            raise AssertionError(hits)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('extensions', type=Path, nargs=2)
    paths = [p.resolve(strict=True) for p in parser.parse_args().extensions]
    for order in (paths, paths[::-1]):
        with TemporaryDirectory() as tmp:
            # Tantivy reads source tables only in the first database per process.
            child = get_context('spawn').Process(target=check, args=(order, Path(tmp) / 'index'))
            child.start()
            child.join()
            if child.exitcode != 0:
                raise SystemExit(f'Failed {order}: exit {child.exitcode}')
            print('PASS', [p.name for p in order])
