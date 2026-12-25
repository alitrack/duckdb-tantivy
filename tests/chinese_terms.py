"""Run with a trusted local extension path and DuckDB Python 2.0.1."""
import subprocess
import sys
import tempfile
from pathlib import Path

import duckdb

TERMS = "苹果火箭,细胞肺癌"

# (id, body). Docs 1/3/4 contain a whole business term; 2/5/6 are local
# decoys that only contain fragments/substrings of the terms.
CORPUS = [
    (1, "苹果火箭 发射成功"),
    (2, "果火箭 残骸"),
    (3, "非小细胞肺癌 治疗"),
    (4, "细胞肺癌 疫苗研发"),
    (5, "非小细胞 肺炎"),
    (6, "火箭 升空"),
]
DELTA = [(-7, "苹果火箭 再测试"), (-8, "细胞肺癌 复查")]


def check(actual, expected):
    if actual != expected:
        raise AssertionError((actual, expected))


def hits(con, name, text):
    return sorted(r[0] for r in con.execute(
        "select doc_id from tantivy_search_index(?,?,top_k:=100)",
        [name, text]).fetchall())


def snapshot(path):
    return {p.relative_to(path): p.read_bytes() for p in path.rglob('*') if p.is_file()}


def verify(con):
    check(hits(con, 'cust', '苹果火箭'), [-7, 1])
    check(hits(con, 'cust', '细胞肺癌'), [3, 4])
    check(hits(con, 'cust', '苹果 火箭'), [])
    check(con.execute("select tantivy_snippet('cust','苹果火箭','苹果火箭发射')").fetchone(),
          ('[HIGHLIGHT]苹果火箭[/HIGHLIGHT]发射',))


def build(con, root):
    run = con.execute
    run('create table corpus(id bigint, body varchar)')
    con.executemany('insert into corpus values (?,?)', CORPUS)

    def create(name, terms, language='chinese'):
        run("select * from tantivy_create_index(?, 'corpus', id_column:='id', "
            "language:=?, path:=?, user_terms:=?)",
            [name, language, str(root / name), terms]).fetchall()

    create('dflt', None)
    create('cust', TERMS)
    check(hits(con, 'cust', '苹果火箭'), [1])
    check(hits(con, 'dflt', '苹果火箭'), [1, 2, 6])
    check(hits(con, 'dflt', '苹果 火箭'), [1])
    check(hits(con, 'cust', '细胞肺癌'), [3, 4])
    check(hits(con, 'dflt', '细胞肺癌'), [3, 4, 5])
    run("create table titles as select id, body as title, '消息' as body from corpus")
    run("select * from tantivy_create_index('titles','titles',id_column:='id', "
        "language:='zh',extra_fields:='title',user_terms:=?,path:=?)",
        [TERMS, str(root / 'titles')]).fetchall()
    check(hits(con, 'titles', '苹果火箭'), [1])
    run('create table delta(id bigint, body varchar)')
    con.executemany('insert into delta values (?,?)', DELTA)
    run("select * from tantivy_upsert_index('cust','delta',id_column:='id')").fetchall()
    check(hits(con, 'cust', '细胞肺癌'), [-8, 3, 4])
    run('create table drops as select -8 as id')
    run("select * from tantivy_remove_index('cust','drops',id_column:='id')").fetchall()
    verify(con)
    before = snapshot(root / 'cust')
    if not before:
        raise AssertionError('missing index')
    for bad in ['甲乙,,疾病', '甲乙,abc', '甲', '甲'*14, '疾病, 疾病', '疾病\0abc', '甲乙'+' '*32768, None]:
        try:
            create('cust', bad or '疾病', 'chinese' if bad else 'english')
        except duckdb.Error as exc:
            if 'user_terms:' not in str(exc):
                raise
        else:
            raise AssertionError('invalid rebuild accepted')
        check(snapshot(root / 'cust') == before, True)
    verify(con)


if __name__ == '__main__':
    ext = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        with duckdb.connect(config={'allow_unsigned_extensions': 'true'}) as con:
            con.load_extension(str(ext))
            if len(sys.argv) == 3:
                con.execute("select * from tantivy_load_index('cust',path:=?)", [sys.argv[2]]).fetchall()
                verify(con)
            else:
                build(con, Path(tmp))
        if len(sys.argv) == 2:
            subprocess.run([sys.executable, '-B', __file__, str(ext), str(Path(tmp)/'cust')],
                           check=True, timeout=180)
            print('PASS dual indexes, mutation, rejected rebuilds and cross-process reload')
