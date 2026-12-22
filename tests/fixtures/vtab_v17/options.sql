-- FTS5 options and functions of leaf `fts5_options`.
-- Cases end at a line `--`; a statement a line.
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, locale=1)
SELECT sql FROM sqlite_master
INSERT INTO f VALUES(fts5_locale('en','hello world'), fts5_locale('fr','un'), 'plain text')
INSERT INTO f(rowid,a) VALUES(9, fts5_locale('','x y')), (10, fts5_locale(NULL, 5)), (11, fts5_locale('de', NULL))
SELECT rowid, a, typeof(a), b, typeof(b), c FROM f
SELECT * FROM f_content
SELECT fts5_get_locale(f,0), fts5_get_locale(f,1), fts5_get_locale(f,2) FROM f
SELECT fts5_get_locale(f,0), highlight(f,0,'[',']') FROM f('hello')
UPDATE f SET c='other' WHERE rowid=1
SELECT * FROM f_content
UPDATE f SET a='new', rowid=20 WHERE rowid=11
UPDATE f SET rowid=21 WHERE rowid=1
SELECT * FROM f_content
INSERT INTO f(f) VALUES('rebuild')
INSERT INTO f(f) VALUES('integrity-check')
SELECT rowid FROM f(fts5_locale('en','hello'))
SELECT fts5_get_locale(f) FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a, locale=1)
INSERT INTO f VALUES(fts5_locale('en','hello world'))
SELECT fts5_get_locale(f,5) FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a, locale=1)
INSERT INTO f VALUES(fts5_locale('en','hello world'))
SELECT fts5_get_locale(f,'x') FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a)
INSERT INTO f VALUES('q')
SELECT fts5_get_locale(f,0) FROM f
INSERT INTO f VALUES(fts5_locale('en','hello world'))
--
CREATE VIRTUAL TABLE f USING fts5(a,b unindexed)
INSERT INTO f(b) VALUES(fts5_locale('en','hello world'))
--
CREATE TABLE t(id INTEGER PRIMARY KEY, a, b)
CREATE VIRTUAL TABLE f USING fts5(a, b, content=t, content_rowid=id, locale=1)
INSERT INTO t VALUES(1, fts5_locale('en','one two'), 'three'),(2,'four','five')
INSERT INTO f(rowid,a,b) SELECT * FROM t
SELECT rowid,a,b,fts5_get_locale(f,0),fts5_get_locale(f,1) FROM f
SELECT rowid,a,b,fts5_get_locale(f,0),highlight(f,0,'<','>') FROM f('two')
INSERT INTO f(f) VALUES('rebuild')
INSERT INTO f(f,rank) VALUES('integrity-check',1)
INSERT INTO f(f,rowid,a,b) SELECT 'delete',* FROM t WHERE id=1
SELECT rowid FROM f('two')
SELECT quote(sz) FROM f_docsize
--
CREATE TABLE t(id INTEGER PRIMARY KEY, a)
CREATE VIRTUAL TABLE f USING fts5(a, content=t, content_rowid=id)
INSERT INTO t VALUES(1, fts5_locale('en','one two'))
INSERT INTO f(f) VALUES('rebuild')
SELECT rowid FROM f('en')
SELECT rowid,typeof(a) FROM f('two')
INSERT INTO f(f,rank) VALUES('integrity-check',1)
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1)
SELECT sql FROM sqlite_master
INSERT INTO f VALUES('one two','keep','three'),('four','k2','five')
SELECT rowid,* FROM f
SELECT rowid,*,highlight(f,0,'[',']'),highlight(f,1,'[',']') FROM f('two')
UPDATE f SET b='changed' WHERE rowid=1
SELECT last_insert_rowid(), changes()
SELECT * FROM f_content
SELECT rowid,b FROM f WHERE rowid=2
INSERT INTO f(f,rowid,a,b,c) VALUES('delete',1,'one two','x','three')
SELECT * FROM f
SELECT * FROM f_content
INSERT INTO f(f) VALUES('integrity-check')
INSERT INTO f(f) VALUES('delete-all')
SELECT count(*) FROM f_content
SELECT hex(block) FROM f_data
DELETE FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1)
INSERT INTO f VALUES('one two','keep','three'),('four','k2','five')
DELETE FROM f WHERE rowid=1
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1)
INSERT INTO f VALUES('one two','keep','three'),('four','k2','five')
UPDATE f SET a='x',c='y'
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1)
INSERT INTO f(rowid,a,b) VALUES(5,'one two','keep')
INSERT OR REPLACE INTO f(rowid,a,b) VALUES(5,'one two','keep')
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1)
INSERT INTO f(rowid,a,b) VALUES(5,'one two','keep')
INSERT INTO f(f) VALUES('rebuild')
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, c, content='', contentless_unindexed=1, contentless_delete=1)
INSERT INTO f VALUES('one two','keep','three'),('four','k2','five'),('six','k3','seven')
UPDATE f SET a='x',c='y' WHERE rowid=1
SELECT rowid,* FROM f
SELECT rowid,b FROM f('y')
UPDATE f SET a='x',c='z',rowid=10 WHERE rowid=2
DELETE FROM f WHERE rowid=3
SELECT * FROM f_content
SELECT id,hex(sz),origin FROM f_docsize
INSERT OR REPLACE INTO f(rowid,a,b) VALUES(1,'one two','rep')
SELECT * FROM f_content
SELECT id,hex(block) FROM f_data
UPDATE f SET b='bb'
SELECT rowid,b FROM f ORDER BY rowid DESC
UPDATE f SET a='q'
--
CREATE VIRTUAL TABLE f USING fts5(a, c, content='', contentless_unindexed=1)
SELECT name FROM sqlite_master
INSERT INTO f VALUES('p','q')
SELECT * FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a, c UNINDEXED, contentless_unindexed=1)
--
CREATE VIRTUAL TABLE f USING fts5(a, c UNINDEXED, content='', contentless_unindexed=2)
--
CREATE VIRTUAL TABLE f USING fts5(a, c UNINDEXED, content='', contentless_unindexed=1, locale=1)
SELECT sql FROM sqlite_master
SELECT * FROM f
INSERT INTO f VALUES('p','q')
--
CREATE VIRTUAL TABLE f USING fts5(a UNINDEXED, content='', contentless_unindexed=1, locale=1)
INSERT INTO f VALUES(fts5_locale('en','q'))
SELECT *, fts5_get_locale(f,0) FROM f
--
CREATE VIRTUAL TABLE f USING fts5(a, tokendata=1)
INSERT INTO f VALUES('p q'),('p'),('q p p')
SELECT rowid FROM f('p') ORDER BY rowid DESC
EXPLAIN QUERY PLAN SELECT rowid FROM f('p') ORDER BY rowid DESC
EXPLAIN QUERY PLAN SELECT rowid FROM f('p') ORDER BY rowid
EXPLAIN QUERY PLAN SELECT rowid FROM f('p') ORDER BY rank DESC
SELECT rowid FROM f ORDER BY rowid DESC
SELECT rowid, rank FROM f('p*') ORDER BY rank
SELECT id,hex(block) FROM f_data
--
CREATE VIRTUAL TABLE f USING fts5(a, tokendata=x)
--
CREATE VIRTUAL TABLE f USING fts5(a, locale=x)
--
CREATE VIRTUAL TABLE f USING fts5(a)
INSERT INTO f VALUES('p q'),('p')
INSERT INTO f(f,rank) VALUES('insttoken',1)
SELECT * FROM f_config
SELECT rowid FROM f(fts5_insttoken('p*'))
SELECT rowid FROM f WHERE f MATCH fts5_insttoken('q')
SELECT typeof(fts5_insttoken(x'01')), fts5_insttoken(5), typeof(fts5_insttoken(NULL))
INSERT INTO f(f,rank) VALUES('insttoken',-1)
--
CREATE VIRTUAL TABLE f USING fts5(a)
INSERT INTO f(f,rank) VALUES('insttoken','abc')
--
SELECT fts5_source_id()
SELECT typeof(fts5_locale('a','b')), length(fts5_locale('a','b')), fts5_locale('a','b')=fts5_locale('a','b')
SELECT hex(substr(fts5_locale('ab',12),17))
SELECT fts5_locale(x'','b'), fts5_locale(0,'b')=fts5_locale('0','b')
--
SELECT fts5_locale('a')
--
SELECT fts5_insttoken()
--
SELECT fts5_get_locale(1,2)
--
CREATE TABLE t(a, b AS (fts5_insttoken(a)))
--
CREATE TABLE t(a)
CREATE INDEX i ON t(fts5_locale('a',a))
--
CREATE VIRTUAL TABLE f USING fts5(a, locale=1)
BEGIN
INSERT INTO f VALUES(fts5_locale('en','a b')) RETURNING typeof(a), length(a), rowid
INSERT INTO f VALUES('c') RETURNING a
COMMIT
SELECT * FROM f_content
DELETE FROM f WHERE rowid=1
SELECT * FROM f_content
INSERT INTO f(f) VALUES('integrity-check')
--
CREATE VIRTUAL TABLE f USING fts5(a, columnsize=0, detail=none, content='', b unindexed, contentless_unindexed=1)
INSERT INTO f(rowid,a,b) VALUES(1,'x y','z'),(2,'x','w')
SELECT rowid,b,rank FROM f('x') ORDER BY rank
SELECT rowid,b,snippet(f,0,'[',']','.',3),snippet(f,1,'[',']','.',3) FROM f('x')
INSERT INTO f(a,b) VALUES('auto','rowid')
SELECT rowid,b FROM f
--
ATTACH ':memory:' AS aux
CREATE VIRTUAL TABLE aux.f USING fts5(a, locale=1)
INSERT INTO aux.f VALUES(fts5_locale('en','hello world'))
SELECT a, fts5_get_locale(f,0) FROM aux.f WHERE f MATCH fts5_locale('en','world')
CREATE VIRTUAL TABLE temp.g USING fts5(a, locale=1)
INSERT INTO g VALUES(fts5_locale('en','hello world'))
SELECT a, fts5_get_locale(g,0) FROM g(fts5_locale('en','world'))
SELECT * FROM g_content
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, content='', contentless_unindexed=1)
INSERT INTO f VALUES('x',1)
DROP TABLE f
SELECT count(*) FROM sqlite_master
--
CREATE VIRTUAL TABLE f USING fts5(a, b UNINDEXED, content='', contentless_unindexed=1)
INSERT INTO f VALUES('x',1)
ALTER TABLE f RENAME TO g
SELECT name FROM sqlite_master
SELECT * FROM g('x')
