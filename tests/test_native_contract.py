"""Native SQL contract tests. Set TANTIVY_EXT_PATH to the stamped build."""

import os
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import duckdb
import pytest


@pytest.fixture(scope="module")
def db(tmp_path_factory):
    ext = Path(os.environ["TANTIVY_EXT_PATH"]).resolve()
    with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as con:
        con.load_extension(str(ext))
        root = tmp_path_factory.mktemp("indexes")
        con.execute(
            "create table docs as select * from (values (1,'苹果火箭'),(2,'苹果火箭 abc')) t(id,body)"
        )
        con.execute("create table other as select 3 id,'香蕉' body")
        for table in ("docs", "other"):
            build(con, table, root / table)
        yield con, root, ext


def build(con, name, path):
    return con.execute(
        f"select * from tantivy_create_index('{name}','{name}', id_column:='id',text_column:='body', language:='chinese', path:=?)",
        [str(path)],
    ).fetchall()


def hits(con, name, text):
    return con.execute(
        "select doc_id from tantivy_search_index(?,?)", [name, text]
    ).fetchall()


def test_phrase(db):
    con, _, _ = db
    assert hits(con, "docs", "苹果 火箭 zzznone") == []
    assert hits(con, "docs", "苹果 火箭 abc") == [(2,)]


def test_ownership(db):
    con, root, _ = db
    path = root / "unrelated"
    path.mkdir()
    note = path / "keep.txt"
    note.write_text("keep")
    with pytest.raises(duckdb.Error, match="refus"):
        build(con, "docs", path)
    assert note.read_text() == "keep"
    build(con, "docs", root / "docs")
    assert hits(con, "docs", "abc") == [(2,)]


def test_competing_load(db):
    con, root, _ = db

    def load(table):
        with con.cursor() as cur:
            gate.wait(timeout=10)
            try:
                cur.execute(
                    "select * from tantivy_load_index(?,path:=?)",
                    [name, str(root / table)],
                ).fetchall()
                return True
            except duckdb.Error as exc:
                assert "registered" in str(exc)
                return False

    with ThreadPoolExecutor(2) as pool:
        for i in range(10):
            name = f"pair{i}"
            gate = threading.Barrier(2)
            wins = list(pool.map(load, ("docs", "other")))
            assert wins.count(True) == 1
            assert bool(hits(con, name, "香蕉")) == wins[1]


def test_other_database(db):
    con, root, ext = db
    with duckdb.connect(config={"allow_unsigned_extensions": "true"}) as second:
        second.load_extension(str(ext))
        assert second.execute("select * from tantivy_list()").fetchall() == []
        with pytest.raises(duckdb.Error):
            hits(second, "docs", "abc")
        second.execute(
            "select * from tantivy_load_index('docs',path:=?)", [str(root / "other")]
        ).fetchall()
        assert hits(second, "docs", "香蕉") == [(3,)]
        assert hits(second, "docs", "abc") == []
        assert second.execute(
            "select tantivy_snippet('other','香蕉','香蕉')"
        ).fetchone() == (None,)
        with pytest.raises(duckdb.Error, match="first database"):
            build(second, "docs", root / "blocked")
    assert hits(con, "docs", "abc") == [(2,)]
    build(con, "docs", root / "docs")


def test_uniform_phrase_retains_rrf_contract(db):
    con, root, _ = db
    con.execute(
        "create table uniform_docs as select i as id, '苹果 股票' as body from range(12) t(i)"
    )
    build(con, "uniform_docs", root / "uniform_docs")
    expected = con.execute(
        "select doc_id,score from bm25_search('uniform_docs','苹果 股票',id_column:='id',text_column:='body',language:='chinese',top_k:=12) order by doc_id"
    ).fetchall()
    actual = con.execute(
        "select doc_id,score from tantivy_search_index('uniform_docs','苹果 股票',top_k:=12) order by doc_id"
    ).fetchall()
    assert [i for i, _ in actual] == [i for i, _ in expected] == list(range(12))
    for rank, (_, score) in enumerate(actual):
        assert score == pytest.approx(3.0 / (61 + rank), abs=1e-12)


def test_foreign_files_survive_rebuild(db):
    con, root, _ = db
    path = root / "mixed"
    con.execute("create table mixed as select * from docs")
    build(con, "mixed", path)
    note = path / "keep.txt"
    note.write_text("user data")
    before = {p.name: p.read_bytes() for p in path.iterdir()}
    with pytest.raises(duckdb.Error, match="refus"):
        build(con, "mixed", path)
    assert before == {p.name: p.read_bytes() for p in path.iterdir()}


def test_exact(db, tmp_path):
    con, _, _ = db
    run = con.execute
    run("create table literal_docs as select i id, '会话路中断话路由' body from range(150) t(i)")
    run("insert into literal_docs values (-7,'会话路由'),(999,'会话路由'),(255,'Café A_b%😀')")
    opts = "id_column:='id', language:='chinese', path:=?"
    run(f"select * from tantivy_create_index('plain','literal_docs',{opts})", [str(tmp_path/'plain')])
    path = str(tmp_path/'literal')
    run(f"select * from tantivy_create_index('lit','literal_docs',{opts},store_body:=true,ngram_min:=2,ngram_max:=3)", [path])

    def exact(q, k=10, name='lit'):
        return run("select * from tantivy_search_index(?,?,mode:='exact',top_k:=?)", [name,q,k]).fetchall()

    assert exact('会话路由') == [(-7,1.), (999,1.)]
    assert exact('会话路由', 1) == [(-7,1.)]
    assert exact('会话', 3) == [(-7,1.), (0,1.), (1,1.)]
    assert exact('😀') == exact('Cafe\u0301 A_b%') == exact(' ') == [(255,1.)]
    assert not exact('a_b%') and not exact('根本不存在')
    assert not exact('会话路由' * 25000)
    with pytest.raises(duckdb.Error, match='store_body'):
        exact('abc', name='plain')
    run(f"select * from tantivy_create_index('grams','literal_docs',{opts},ngram_min:=2,ngram_max:=3)", [str(tmp_path/'grams')])
    with pytest.raises(duckdb.Error, match='store_body'):
        exact('会话', name='grams')
    with pytest.raises(duckdb.Error, match='empty'):
        exact('')
    with pytest.raises(duckdb.Error, match='mode'):
        run("select * from tantivy_search_index('lit','x',mode:='oops')")
    run("create table delta as select -7 id, '替换正文' body")
    run("select * from tantivy_upsert_index('lit','delta',id_column:='id')")
    assert exact('替换') == [(-7,1.)]
    assert exact('会话路由') == [(999,1.)]
    run('create table gone as select 999 id')
    run("select * from tantivy_remove_index('lit','gone',id_column:='id')")
    run("select * from tantivy_load_index('reloaded',path:=?)", [path])
    assert not exact('会话路由',name='reloaded')
    assert exact('替换', name='reloaded') == [(-7,1.)]
    with pytest.raises(duckdb.Error, match='boosts'):
        run("select * from tantivy_search_index('lit','x',mode:='exact',boosts:='body:2')")
    with pytest.raises(duckdb.Error, match='ngram'):
        run(f"select * from tantivy_create_index('bad','literal_docs',{opts},store_body:=true)", [str(tmp_path/'bad')])


def test_bounded_ties(db, tmp_path):
    con, _, _ = db
    run = con.execute
    run("create table tied as select 100-i id, 'equal' body from range(101) t(i)")
    run("select * from tantivy_create_index('ties','tied',id_column:='id',path:=?)", [str(tmp_path/'ties')])
    run("create table tie_delta as select -i id, 'equal' body from range(1,11) t(i)")
    run("select * from tantivy_upsert_index('ties','tie_delta',id_column:='id')")
    run("create table tie_drop as select -9 id")
    run("select * from tantivy_remove_index('ties','tie_drop',id_column:='id')")
    expected = [i for i in range(-10,101) if i != -9]
    for k in [1, 7, 110, 100000]:
        rows = run("select doc_id from tantivy_search_index('ties','equal',top_k:=?)", [k]).fetchall()
        assert [i for i, in rows] == expected[:k]
