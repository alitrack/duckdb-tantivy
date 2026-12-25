"""Run with DuckDB Python 2.0.1 and a trusted local extension path."""
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
import duckdb


def check(got, want):
    if got != want:
        raise AssertionError((str(got)[:250], str(want)[:250]))


def rejects(sql, message, params=None):
    try:
        run(sql, params).fetchall()
    except duckdb.Error as exc:
        if message not in str(exc):
            raise
    else:
        raise AssertionError(sql)


def tokens(text, name='med'):
    return run('select * from tantivy_index_tokens(?, ?) order by ordinal', [name, text]).fetchall()


with TemporaryDirectory() as tmp, duckdb.connect(config={'allow_unsigned_extensions': 'true'}) as db:
    db.load_extension(str(Path(sys.argv[1]).resolve(strict=True)))
    run = db.execute
    run('create table business_terms(term varchar)')
    load = (Path(__file__).resolve().parents[1] / 'scripts/import_terms.sql').read_text()
    for rows in [[], [None], [' '], ['甲乙,丙丁'], ['疾病']*1025, ['甲'*11000]]:
        run("set variable tv_terms = '旧词'")
        run('delete from business_terms')
        if rows:
            run('insert into business_terms select unnest(?)', [rows])
        rejects(load, 'Invalid Input Error')
        check(run("select getvariable('tv_terms')").fetchone(), (None,))
    run('delete from business_terms')
    run("insert into business_terms values ('HER2阳性'),('阳性'),('乙肝2'),('非小细胞肺癌')")
    run(load)
    run("create table docs as select * from (values (1,'Her2阳性患者'), (2,'XHER2阳性'), "
        "(3,'乙肝20'), (4,'乙肝2'), (5,'阳性')) t(id,body)")
    create = "select * from tantivy_create_index(?,'docs',language:='zh',id_column:='id',path:=?,user_terms:="
    path = str(Path(tmp) / 'med')
    rejects(create + "'HER2阳性,her2阳性')", 'duplicate term', ['med', path])
    run(create + "getvariable('tv_terms'))", ['med', path]).fetchall()
    run('drop table business_terms')
    run('reset variable tv_terms')
    check(tokens(''), [])
    rejects("select * from tantivy_index_tokens('med',NULL)", 'non-NULL')
    rejects("select * from tantivy_index_tokens('med',?)", 'non-NULL', ['甲\0乙'])
    rejects("select * from tantivy_index_tokens('absent','abc')", 'unknown index')
    check(tokens('HER2阳性 乙肝2 非小细胞肺癌'), [(1,'her2阳性'),(2,'乙肝2'),(3,'非小细胞肺癌')])
    check(tokens('HER2阳性 '*3000), [(i, 'her2阳性') for i in range(1,3001)])
    check(tokens("Tom's HER2阳性")[-1][1], 'her2阳性')
    run("select * from tantivy_create_index('eng','docs',path:=?)", [str(Path(tmp)/'eng')]).fetchall()
    check(tokens('running', 'eng'), [(1,'run')])
    run("create table delta as select 6 id, 'her2阳性' body")
    run("select * from tantivy_upsert_index('med','delta',id_column:='id')").fetchall()
    run("select * from tantivy_load_index('again',path:=?)", [path]).fetchall()
    for name in ('med','again'):
        check(tokens('hER2阳性', name), [(1,'her2阳性')])
        for q, want in [('HER2阳性', [(1,), (6,)]), ('乙肝2', [(4,)])]:
            check(run('select doc_id from tantivy_search_index(?,?) order by doc_id', [name,q]).fetchall(), want)
    print('PASS table import, index tokens, boundaries, mutations and reload')
