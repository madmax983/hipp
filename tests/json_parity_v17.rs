//! v0.17 JSON parity unit: nested JSON values (the subtype),
//! constraints on the hidden columns of `json_each` / `json_tree`,
//! RIGHT / FULL joins of them and `subtype()`, differentially vs the
//! pinned oracle (SQLite 3.54.1).
//!
//! Each line of a corpus is a script on a new database. hipp and the
//! pin must give its statements the same rows in the same order, or
//! both fail at the same one.
#![cfg(all(feature = "json", feature = "window"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

/// Where a JSON value nested in another keeps its subtype: through FROM
/// subqueries, views and CTEs, aggregates, GROUP BY, windows and scalar
/// subqueries.
const NESTED: &str = r#"
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]'))
SELECT json_array(max(value)) FROM json_each('[[1]]')
SELECT json_array(min(value)) FROM json_each('[[1],[2]]')
SELECT json_array((SELECT value FROM json_each('[[1]]') UNION ALL SELECT 'x'))
SELECT json_array((SELECT json('[1]') UNION ALL SELECT 'x'))
SELECT json_array((SELECT json('[1]') UNION SELECT 'x'))
SELECT json_array((SELECT 'a' UNION ALL SELECT json('[1]') LIMIT 1 OFFSET 1))
SELECT json_array(max(json('[1]'),'[0]'))
SELECT json_array(max('[0]',json('[1]')))
SELECT json_array(min('[0]',json('[1]')))
SELECT json_array(v) FROM (SELECT json('[1]') v)
SELECT json_array(v) FROM (SELECT json('[1]') v UNION ALL SELECT '[2]')
SELECT json_array(v) FROM (SELECT json('[1]') v UNION ALL SELECT '[2]') ORDER BY v
SELECT json_array(v) FROM (SELECT json('[1]') v UNION SELECT '[2]')
SELECT json_array(v) FROM (SELECT DISTINCT value v FROM json_each('[[1],[1],2]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[3],2]') ORDER BY 1 DESC)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[3],2]') LIMIT 2)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[3],2]') ORDER BY 1 LIMIT 2)
WITH c AS (SELECT json('[1]') v) SELECT json_array(v) FROM c
WITH c AS MATERIALIZED (SELECT json('[1]') v) SELECT json_array(v) FROM c
WITH c AS (SELECT json('[1]') v) SELECT json_array(a.v,b.v) FROM c a, c b
CREATE VIEW w AS SELECT json('[1]') v;SELECT json_array(v) FROM w
SELECT json_group_array(v) FROM (SELECT json('[1]') v UNION ALL SELECT value FROM json_each('[[2],3]'))
SELECT json_group_array(value) FROM json_each('[[2],3]')
SELECT json_array(max(json('[1]')))
SELECT json_array(max(value)) FROM json_each('[[1],[2]]') GROUP BY type
SELECT json_array(value) FROM json_each('[[1],[2]]') GROUP BY key
SELECT json_array(value,max(key)) FROM json_each('[[1],[2]]')
SELECT json_array(value) FROM json_each('[[1],[2]]') ORDER BY key DESC
SELECT json_array(v) FROM (SELECT json_group_array(value) v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT json_group_array(value) v FROM json_each('[[1],[2]]') GROUP BY key)
SELECT json_array(max(json('[1]')) OVER ())
SELECT json_array(first_value(value) OVER ()) FROM json_each('[[1],[2]]')
SELECT json_array(lag(value) OVER ()) FROM json_each('[[1],[2]]')
SELECT json_array(lead(json(value)) OVER ()) FROM json_each('[[1],[2]]')
SELECT json_array(v) FROM (SELECT first_value(value) OVER () v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT value v, row_number() OVER () FROM json_each('[[1],[2]]'))
SELECT json_array(value, row_number() OVER ()) FROM json_each('[[1],[2]]')
SELECT json_group_array(value) OVER () FROM json_each('[[1],[2]]')
SELECT json_array(v) FROM (SELECT 1 x) LEFT JOIN (SELECT json('[1]') v) ON 1
SELECT json_array(coalesce(NULL,json('[1]'))), json_array(ifnull(NULL,json('[1]'))), json_array(iif(1,json('[1]'),2)), json_array(CASE WHEN 1 THEN json('[1]') END), json_array(nullif(json('[1]'),2))
SELECT json_array(+json('[1]')), json_array(json('[1]') COLLATE nocase), json_array(CAST(json('[1]') AS TEXT)), json_array(likely(json('[1]'))), json_array(unlikely(json('[1]')))
SELECT json_array(json('[1]')||'')
CREATE TABLE t(a);INSERT INTO t SELECT json('[1]');SELECT json_array(a) FROM t
SELECT json_array(a) FROM (VALUES(json('[1]')),('[2]')) AS x(a)
SELECT json_array(column1) FROM (VALUES(json('[1]')),('[2]'))
SELECT json_array((VALUES(json('[1]'))))
SELECT json_array((SELECT value FROM json_each('[[1]]')))
SELECT json_array((SELECT max(value) FROM json_each('[[1]]')))
SELECT json_array((SELECT v FROM (SELECT value v FROM json_each('[[1]]'))))
WITH RECURSIVE c(n,v) AS (SELECT 1,json('[1]') UNION ALL SELECT n+1,v FROM c WHERE n<3) SELECT json_array(v) FROM c
SELECT json_quote(v) FROM (SELECT value v FROM json_each('[[1]]'))
SELECT json_object('a',v) FROM (SELECT value v FROM json_each('[[1]]'))
SELECT json_set('{}','$.a',v) FROM (SELECT value v FROM json_each('[[1]]'))
SELECT json_array(v) FROM (SELECT '[[1]]'->0 v)
SELECT json_array(v) FROM (SELECT '[[1]]'->>0 v)
SELECT json_array(v) FROM (SELECT json_extract('[[1]]','$[0]') v)
SELECT json_array(v,w) FROM (SELECT json_extract('[[1],"x"]','$[0]') v, json_extract('[[1],"x"]','$[1]') w)
SELECT json_array(json_extract('["x"]','$[0]')), json_array('["x"]'->0),json_array('["x"]'->>0)
SELECT json_group_array(v) FROM (SELECT value v FROM json_each('[[2],[1]]') ORDER BY 1)
SELECT json_group_array(value ORDER BY value) FROM json_each('[[2],[1]]')
SELECT json_group_array(DISTINCT value) FROM json_each('[[2],[1],[2]]')
SELECT json_group_object(key, v) FROM (SELECT key,value v FROM json_each('[[2],[1]]'))
SELECT json_array(value) FROM json_each('[[2],[1]]') JOIN (SELECT 1 x) ON 1
SELECT json_array(v) FROM (SELECT 1 x) CROSS JOIN (SELECT value v FROM json_each('[[1]]') LIMIT 5)
SELECT json_array(max(v)) FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 5)
SELECT json_array(v) FROM (SELECT max(value) v FROM json_each('[[1],[2]]'))
SELECT json_array(max(value,'')) FROM json_each('[[1],[2]]')
SELECT json_array(string_agg(value,',')) FROM json_each('[[1],[2]]')
SELECT json_array(upper(json('[1]'))), json_array(substr(json('[1]'),1)), json_array(trim(json('[1]'))), json_array(replace(json('[1]'),'9','8'))
SELECT json_array((SELECT json('[1]') ORDER BY 1)), json_array((SELECT json('[1]') LIMIT 1)), json_array((SELECT DISTINCT json('[1]')))
SELECT json_array((SELECT value FROM json_each('[[1],[2]]') ORDER BY key DESC))
SELECT json_array((SELECT value FROM json_each('[[1],[2]]') GROUP BY key))
SELECT json_array((SELECT '1' UNION ALL SELECT json('[1]') ORDER BY 1 DESC))
SELECT json_array((SELECT json('[1]') EXCEPT SELECT 'x')), json_array((SELECT json('[1]') INTERSECT SELECT '[1]'))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json(a)) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json(a)) FROM t ORDER BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');CREATE INDEX i ON t(json(a));SELECT json_array(json(a)) FROM t ORDER BY json(a)
CREATE TABLE t(a,b AS (json(a)) STORED);INSERT INTO t(a) VALUES('[1]');SELECT json_array(b) FROM t
SELECT json_array(atom), json_array(json), json_array(key) FROM json_each('[[1]]')
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t LEFT JOIN json_each(t.a) ON 1
SELECT value FROM json_each()
SELECT value FROM json_each(NULL)
CREATE TABLE json_each(json);INSERT INTO json_each VALUES(5);SELECT * FROM json_each
SELECT json_array(v) FROM (SELECT +value v FROM json_each('[[1]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') ORDER BY key)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') ORDER BY key LIMIT 1)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 1 OFFSET 1)
SELECT json_group_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 1)
SELECT json_group_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]')) JOIN (SELECT 1)
SELECT json_array(v) FROM (SELECT 1) LEFT JOIN (SELECT value v FROM json_each('[[1],[2]]')) ON 1
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]')) WHERE v<>'x'
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION SELECT value FROM json_each('[[2]]'))
SELECT json_array(v) FROM (SELECT v FROM (SELECT value v FROM json_each('[[1]]')))
WITH c AS (SELECT value v FROM json_each('[[1]]')) SELECT json_array(v) FROM c
WITH c AS (SELECT value v FROM json_each('[[1]]')) SELECT json_array(a.v,b.v) FROM c a, c b
WITH c AS MATERIALIZED (SELECT value v FROM json_each('[[1]]')) SELECT json_array(v) FROM c
WITH c AS NOT MATERIALIZED (SELECT value v FROM json_each('[[1]]')) SELECT json_array(a.v,b.v) FROM c a, c b
CREATE VIEW w AS SELECT value v FROM json_each('[[1]]');SELECT json_array(v) FROM w
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],[2]]');CREATE VIEW w AS SELECT t.a, value v FROM t, json_each(t.a);SELECT json_array(v) FROM w
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],[2]]');SELECT json_array(v) FROM (SELECT value v, type y FROM t, json_each(t.a)) WHERE y='array'
SELECT json_array(v) FROM (SELECT DISTINCT value v FROM json_each('[[1]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') WHERE key>0)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 5) WHERE v<>'[1]'
SELECT DISTINCT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 5) LIMIT 1
SELECT json_array(v), count(*) FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array(v), count(*) FROM (SELECT value v FROM json_each('[[1],[2]]')) GROUP BY v
SELECT (SELECT json_array(v)) FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT * FROM (SELECT value v FROM json_each('[[1],[2]]') LIMIT 5))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]')) ORDER BY v DESC
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]')) LIMIT 1
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]') LIMIT 5)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]') ORDER BY 1)
SELECT json_group_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]'))
SELECT max(v), json_array(max(v)) FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1],[2]]') NATURAL JOIN (SELECT 1))
SELECT json_array(v) FROM (SELECT value v, count(*) FROM json_each('[[1],[2]]'))
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY i
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY i+0
CREATE TABLE t(i,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY i
SELECT json_group_array(value) FROM json_each('[[1],[2]]') GROUP BY 1=1
SELECT json_group_array(value) FROM json_each('[[1],[2]]') GROUP BY 'a'
SELECT json_group_array(json(value)) FROM json_each('[[1],[2]]') GROUP BY type
SELECT json_group_array(max(value,'')) FROM json_each('[[1],[2]]') GROUP BY type
SELECT json_group_array(json_extract(value,'$')) FROM json_each('[[1],[2]]') GROUP BY type
SELECT type,json_group_array(value) FROM json_each('[[1],[2],3]') GROUP BY type
SELECT type,json_group_object(key,value) FROM json_each('[[1],[2],3]') GROUP BY type
SELECT json_array(value) FROM json_each('[[1],[2]]') GROUP BY value
SELECT value->0, json_array(value->0), json_array(json(value)) FROM json_each('[[[1]],[2]]') GROUP BY value
SELECT json_group_array(value ORDER BY key DESC) FROM json_each('[[1],[2]]') GROUP BY type
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY t.i ORDER BY i DESC
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY t.i, a
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY a
SELECT json_group_array(value) FROM json_each('[[1],[2]]') HAVING count(*)>1
SELECT DISTINCT json_array(value) FROM json_each('[[1],[1]]')
SELECT json_array((SELECT value)) FROM json_each('[[1]]') GROUP BY key
SELECT json_group_array(json(value)) OVER () FROM json_each('[[1],[2]]')
SELECT json_array(json(value)), row_number() OVER () FROM json_each('[[1],[2]]')
SELECT json_array((SELECT value)), row_number() OVER () FROM json_each('[[1],[2]]')
SELECT json_array(max(json(value)) OVER ()) FROM json_each('[[1],[2]]')
SELECT json_group_array(max(value)) OVER () FROM json_each('[[1],[2]]') GROUP BY type
SELECT json_array(max(value)), row_number() OVER () FROM json_each('[[1],[2]]')
SELECT json_array(json_group_array(value)), row_number() OVER () FROM json_each('[[1],[2]]')
SELECT json_array(json_group_array(value) OVER ()) FROM json_each('[[1],[2]]')
SELECT value->0, row_number() OVER (ORDER BY json_array(value)) FROM json_each('[[1],[2]]')
SELECT json_group_array(v) OVER () FROM (SELECT value v FROM json_each('[[1],[2]]'))
SELECT json_array((SELECT +value FROM json_each('[[1]]')))
SELECT json_array((SELECT coalesce(NULL,value) FROM json_each('[[1]]')))
SELECT json_array((SELECT CASE WHEN 1 THEN value END FROM json_each('[[1]]')))
SELECT json_array((SELECT value FROM json_each('[[1],[2]]') LIMIT 1 OFFSET 1))
SELECT json_array((SELECT value FROM json_each('[[1],[2]]') WHERE key=1))
SELECT json_array((SELECT DISTINCT value FROM json_each('[[1],[2]]')))
SELECT json_array((SELECT value FROM json_each('[[1],[2]]') ORDER BY 1))
SELECT json_array((SELECT max(value) FROM json_each('[[1],[2]]') GROUP BY type))
SELECT json_array((SELECT min(value) FROM json_each('[[1],"x"]')))
SELECT json_array((SELECT max(value) FROM json_each('[[1],"x"]')))
SELECT json_array((SELECT max(json(value)) FROM json_each('[[1],[2]]')))
SELECT json_array((SELECT value)) FROM json_each('[[1],[2]]')
SELECT json_array((SELECT (SELECT value))) FROM json_each('[[1],[2]]')
SELECT json_array((SELECT 'x' UNION ALL SELECT value FROM json_each('[[1]]') LIMIT 1 OFFSET 1))
SELECT json_array((SELECT value FROM json_each('[[1]]') UNION SELECT 'zz'))
SELECT json_array((SELECT value FROM json_each('[[1]]') UNION ALL SELECT 'zz' ORDER BY 1))
SELECT json_array((SELECT value FROM json_each('[[1]]') EXCEPT SELECT 'zz'))
SELECT json_array((SELECT json('[1]') UNION ALL SELECT json('[2]')))
SELECT json_array((SELECT json('[1]') UNION ALL SELECT 2))
SELECT json_array((SELECT 1 UNION ALL SELECT json('[1]') LIMIT 1 OFFSET 1))
SELECT json_array((SELECT json('[1]') UNION SELECT 2))
SELECT json_array((SELECT json('[1]') UNION SELECT 'a'))
SELECT json_array((SELECT json('[1]') UNION SELECT '[1]')), json_array((SELECT '[1]' UNION SELECT json('[1]')))
SELECT json_array((SELECT json('[1]') INTERSECT SELECT json('[1]'))), json_array((SELECT json('[1]') INTERSECT SELECT '[1]')), json_array((SELECT '[1]' INTERSECT SELECT json('[1]')))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json(a) FROM t UNION ALL SELECT 2)),json_array((SELECT json(a) FROM t UNION SELECT 'z')),json_array((SELECT json(a) FROM t EXCEPT SELECT 'z')),json_array((SELECT json(a) FROM t INTERSECT SELECT a FROM t))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json(a) FROM t UNION ALL SELECT a FROM t)), json_array((SELECT a FROM t UNION ALL SELECT json(a) FROM t LIMIT 1 OFFSET 1))
SELECT coalesce((SELECT value),1), json_array(coalesce((SELECT value),1)), json_array(max((SELECT value),'')) FROM json_each('[[1],[2]]')
SELECT json_quote((SELECT value FROM json_each('[[1]]')))
SELECT json_set('{}','$.a',(SELECT value FROM json_each('[[1]]'))), json_object('a',(SELECT value FROM json_each('[[1]]')))
SELECT typeof((SELECT value FROM json_each('[[1]]'))), (SELECT value FROM json_each('[[1]]'))||'x', length((SELECT value FROM json_each('[[1]]'))), (SELECT value FROM json_each('[[1]]'))='[1]'
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],[2]]');SELECT json_array((SELECT value FROM json_each(t.a))) FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],[2]]');SELECT json_array((SELECT value FROM json_each(t.a) WHERE key=1)), json_object('k',(SELECT max(value) FROM json_each(t.a))) FROM t
SELECT json_array((SELECT v FROM (SELECT json('[1]') v)))
SELECT json_array((SELECT '[1]' UNION ALL SELECT '[2]'))
SELECT json_array((SELECT json_group_array(1) UNION ALL SELECT 'x'))
SELECT json_array((SELECT json_extract('[[1]]','$[0]') UNION ALL SELECT 'x')), json_array((SELECT json_extract('["[1]"]','$[0]') UNION ALL SELECT 'x'))
SELECT json_array((SELECT '[[1]]'->0 UNION ALL SELECT 'x'))
SELECT json_array((SELECT json('[1]') UNION ALL SELECT 'x' UNION ALL SELECT 'y')), json_array((SELECT json('[1]') UNION ALL SELECT 'x' UNION ALL SELECT json(2)))
SELECT json_array((SELECT json('[1]') UNION ALL SELECT upper('x'))),json_array((SELECT json('[1]') UNION ALL SELECT upper(json('1'))))
SELECT json_array((SELECT value FROM json_each('[[1]]') UNION ALL SELECT json('[3]')))
SELECT json_array(max(json_extract('[[1]]','$[0]')))
SELECT json_array(max(value) FILTER (WHERE key=0)) FROM json_each('[[1],[2]]')
SELECT json_array(max(DISTINCT value)) FROM json_each('[[1],[2]]')
SELECT max(value), typeof(max(value)), max(value)||'x', length(max(value)), json_array(max(value)) FROM json_each('[[1],[2]]')
SELECT json_array(max(value)), json_array(min(value)) FROM json_each('[1,"a",[2],null]')
SELECT max(value),key FROM json_each('[[1],[5],[3]]')
SELECT json_array(max(coalesce(value,0))) FROM json_each('[[1],[5],[3]]')
SELECT json_array(max(CASE WHEN key=1 THEN value ELSE 'a' END)) FROM json_each('[[1],[5],[3]]')
SELECT json_array(max(value)) FROM json_each('[[1],[5],[3]]') HAVING max(value)>'a'
SELECT json_array(max(value)) FROM json_each('[[1],[5],[3]]') ORDER BY max(value)
SELECT json_array(max(value ORDER BY key)) FROM json_each('[[1],[5],[3]]')
SELECT json_array(max(v)) FROM (SELECT json('[1]') v)
SELECT json_array(max(value COLLATE nocase)) FROM json_each('["a",[5],[3]]')
CREATE TABLE t(a);INSERT INTO t VALUES('{"b":[1]}');SELECT json_array(max(json_extract(a,'$.b'))), json_array(max(a->'$.b')),json_array(max(a->>'$.b')) FROM t
CREATE TABLE t(i,a);INSERT INTO t VALUES(1,'{"b":[1]}');SELECT json_array(max(json_extract(a,'$.b'))), json_array(max(a->'$.b')) FROM t GROUP BY i
SELECT json_array(max(value)) FROM json_each('[]')
SELECT max(value)=max(value), max(value)<'[2]' FROM json_each('[[1],[5],[3]]')
SELECT json_array(group_concat(value)) FROM json_each('[[1],[5],[3]]')
CREATE TABLE t(a);INSERT INTO t VALUES(1);UPDATE t SET a=json_array(v) FROM (SELECT value v FROM json_each('[[1]]'));SELECT a FROM t
CREATE TABLE t(a);INSERT INTO t VALUES(1);UPDATE t SET a=json_array(value) FROM json_each('[[1]]');SELECT a FROM t
CREATE TABLE t(a UNIQUE);INSERT INTO t VALUES('q');INSERT INTO t VALUES('q') ON CONFLICT DO UPDATE SET a=json_array(json('[1]'));SELECT * FROM t
SELECT json_array(value) COLLATE nocase FROM json_each('[[1]]')
SELECT group_concat(json_array(v)) FROM (SELECT value v FROM json_each('[[1],[2]]') ORDER BY key DESC)
SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]') UNION ALL SELECT value FROM json_each('[[2]]') LIMIT 1)
SELECT json_array((VALUES(json('[1]')) UNION ALL VALUES(2)))
SELECT json_array((VALUES(json('[1]')),(3) UNION ALL SELECT 2))
SELECT json_array((VALUES(json('[1]')),(3)))
SELECT json_array((VALUES(json('[1]')) UNION VALUES('a')))
SELECT json_array((VALUES(json('[1]')) EXCEPT VALUES('a')))
SELECT json_array((SELECT json('[1]') UNION ALL VALUES(2),(3)))
SELECT json_array((VALUES(max(1,2)) UNION ALL VALUES(json(3))))
SELECT json_array((VALUES(3) UNION ALL VALUES(json('[4]')) UNION ALL VALUES(1) LIMIT 1 OFFSET 1))
SELECT json_array((VALUES(json('[1]')),(3) UNION ALL SELECT json('[4]') UNION ALL SELECT 2 LIMIT 1 OFFSET 2))
SELECT json_array((SELECT 1 UNION ALL VALUES(json('[1]')),(3) LIMIT 1 OFFSET 1))
SELECT json_array((SELECT json('[1]') EXCEPT VALUES(2),(3)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v), json_group_array(v), subtype(+v), json_array(coalesce(NULL,v)) FROM (SELECT json(a) v FROM t)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(max(v)), json_array((SELECT v)), json_array(json(v)), json_array(v->'$') FROM (SELECT json(a) v FROM t)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT v UNION ALL SELECT 2)) FROM (SELECT json(a) v FROM t)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');CREATE VIEW w AS SELECT json(a) v, a FROM t;SELECT json_object('k',v), v='[1]' FROM w WHERE json_array(v)<>'x'
SELECT subtype((SELECT max(value) FROM json_each('[[1]]'))), row_number() OVER () FROM json_each('[1,2]')
SELECT json_array((SELECT min(value) v FROM json_each('[[3]]') ORDER BY 1))
SELECT json_array(v) FROM (WITH c AS (SELECT v v FROM (SELECT value v FROM json_each('[[3]]')) q WHERE v IS NOT NULL) SELECT v FROM c)
CREATE TABLE t(a);INSERT INTO t VALUES('[[1]]');SELECT json_array(v) FROM (SELECT v FROM (SELECT v FROM (SELECT value v FROM t, json_each(t.a)) WHERE v<>'x'), (SELECT 1 z) WHERE v<>'y')
SELECT subtype(coalesce(v,v)) FROM (SELECT v v FROM (SELECT v FROM (SELECT value v FROM json_each('[[1],"x",3]'))) WHERE v IS NOT NULL) q, (SELECT 1 z)
CREATE TABLE t(a);INSERT INTO t VALUES('[[1]]');SELECT json_group_array(v), row_number() OVER () FROM (SELECT value v FROM t, json_each(t.a)) q, (SELECT 1 z)
SELECT json_array(max(v)) FROM (WITH c AS (SELECT value v FROM json_each('[[3]]') LIMIT 2) SELECT v FROM c)
SELECT json_array((SELECT max(json('[1]')) v FROM json_each('[1]') EXCEPT SELECT 2)), json_array((SELECT json_group_array(1) FROM json_each('[1]') INTERSECT SELECT '[1]'))
SELECT json_quote(v) FROM (SELECT value v FROM json_each('[[1],2]') UNION ALL SELECT 2 v FROM json_each('[1]'))
SELECT json_quote(v), k FROM (SELECT value v, key k FROM json_each('[[1],2]') UNION ALL SELECT value, rowid FROM json_each('[[1]]'))
CREATE TABLE t(a,b AS (json(a)),c INT AS (json(b)));INSERT INTO t(a) VALUES('[1]');SELECT json_array(b,c) FROM t GROUP BY a
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t(a) VALUES('[1]');SELECT json_array(b),row_number() OVER () FROM t
"#;

/// The hidden columns' values, and joins on column names.
const COLUMNS: &str = r#"
SELECT json_array(x.value) FROM json_each('[[1]]') x NATURAL JOIN json_each('[[1]]') y
SELECT json_array(value) FROM json_each('[[1]]') x JOIN json_each('[[1]]') y USING(value)
SELECT json='[1]', json||'' FROM json_each('[1]')
SELECT root='$', root FROM json_each('[1]')
SELECT v=2 FROM (SELECT value v FROM json_each('["2"]'))
CREATE TABLE t(root);INSERT INTO t VALUES('$');SELECT value FROM t NATURAL JOIN json_each('[1]')
CREATE TABLE t(value);INSERT INTO t VALUES(1);SELECT * FROM t NATURAL JOIN json_each('[1,2]')
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]');SELECT * FROM t NATURAL JOIN json_each(t.a)
"#;

/// RIGHT and FULL joins of a call that reads the table before it.
const RIGHT: &str = r#"
SELECT json_array(value) FROM json_each('[[1]]') x FULL JOIN json_each('[[1]]') y USING(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each(t.a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each(t.a) ON 1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t FULL JOIN json_each(t.a) ON 1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM json_each(t.a) RIGHT JOIN t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each(t.a) ON value=1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t FULL JOIN json_each(t.a) ON value=1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each('[1,9]') ON value=1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each('[1,9]') ON 0
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t FULL JOIN json_each('[1,9]') ON 0
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM json_each('[1,9]') RIGHT JOIN t ON value=1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value,u.x FROM t RIGHT JOIN json_each(t.a) ON 1 LEFT JOIN (SELECT 3 x) u ON u.x=value
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT * FROM t RIGHT JOIN json_each('[1,9]') ON 0 WHERE value=9
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT * FROM t RIGHT JOIN json_each(t.a) ON 1 RIGHT JOIN (SELECT 1 z) ON 0
CREATE TABLE t(value);INSERT INTO t VALUES(1),(5);SELECT value,* FROM t RIGHT JOIN json_each('[1,9]') USING(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');CREATE TABLE u(b);INSERT INTO u VALUES(1),(7);SELECT a,value,b FROM t JOIN json_each(t.a) RIGHT JOIN u ON b=value
SELECT json_array(v) FROM (SELECT 1) RIGHT JOIN (SELECT value v FROM json_each('[[1],[2]]')) ON 1
"#;

/// Arguments from constraints on the hidden `json` and `root` columns.
#[cfg(feature = "json_constraints")]
const HIDDEN: &str = r#"
SELECT * FROM json_each WHERE json='[1,2]'
SELECT value FROM json_each WHERE json='{"a":[1,2]}' AND root='$.a'
SELECT value FROM json_each WHERE root='$.a'
SELECT value FROM json_each
SELECT value FROM json_each('{"a":[1,2]}') WHERE root='$.a'
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t JOIN json_each ON json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t LEFT JOIN json_each ON json=a
SELECT value FROM json_each WHERE '[1,2]'=json
SELECT value FROM json_each WHERE json IN ('[1,2]','[3]')
SELECT value FROM json_each WHERE json='[1,2]' AND value>1
SELECT value FROM json_each WHERE json='[1,2]' OR json='[3]'
SELECT value FROM json_each WHERE json IS '[1,2]'
SELECT value FROM json_each WHERE json='[1'
SELECT fullkey FROM json_tree WHERE json='[1,[2]]'
SELECT (SELECT value FROM json_each WHERE json=x.a) FROM (SELECT '[7]' a) x
SELECT value FROM json_each('[1]') WHERE json='[1]'
SELECT value FROM json_each('[1]') WHERE json='[2]'
SELECT value FROM json_each AS e WHERE e.json='[4]'
SELECT value FROM main.json_each WHERE json='[4]'
SELECT value FROM json_each WHERE json>'[1]'
SELECT count(*) FROM json_each WHERE json='[1,2]' AND root='$[0]'
SELECT value FROM json_each WHERE json='[1,2]' AND json='[1,2]'
SELECT value FROM json_each WHERE json='[1,2]' AND json='[3]'
SELECT value FROM json_each WHERE json=(SELECT '[1,2]')
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM json_each JOIN t ON json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM t, json_each WHERE json=a
CREATE TABLE t(json);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM t JOIN json_each USING(json)
CREATE TABLE t(json);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM t NATURAL JOIN json_each
SELECT value, typeof(value) FROM json_each WHERE json='1e2'
SELECT value, typeof(value) FROM json_each WHERE json IN ('1e2','2.0','[1]')
SELECT value FROM json_each WHERE json IN (SELECT '[3]' UNION ALL SELECT '[1,2]' UNION ALL SELECT '[3]')
SELECT value FROM json_each WHERE json='{"a":[1],"b":[2]}' AND root IN ('$.b','$.a')
SELECT value FROM json_each WHERE json NOT IN ('[1]')
SELECT value FROM json_each WHERE (json,root)=('[[5]]','$[0]')
SELECT value FROM json_each WHERE json IN ('[1,2]')
SELECT value FROM json_each WHERE json IN (NULL,'[1]')
SELECT value FROM json_each WHERE json='[1,2]' OR value=7
SELECT value FROM json_each WHERE json LIKE '[1]'
SELECT value FROM json_each WHERE json='[1,2]' COLLATE nocase
SELECT value FROM json_each WHERE json BETWEEN '[1]' AND '[1]'
SELECT value FROM json_each('[1,2]') WHERE json IN ('[3]','[1,2]')
SELECT value FROM json_each('[1,2]','$') WHERE root='$'
SELECT value FROM json_each('{"a":[1],"b":[2]}','$.a') WHERE root='$.b'
SELECT value FROM json_each WHERE root='$.a' AND json='{"a":[1],"b":[2]}'
SELECT value FROM json_each WHERE json=NULL
SELECT value FROM json_each WHERE json='[1]' AND root=NULL
SELECT value FROM json_each WHERE json='[' OR 1
SELECT count(*) FROM json_tree WHERE json='{"a":[1,[2]]}' AND atom IS NOT NULL
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,(SELECT group_concat(value) FROM json_each WHERE json=t.a) FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a FROM t WHERE EXISTS(SELECT 1 FROM json_each WHERE json=t.a AND value=3)
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');DELETE FROM t WHERE 3 IN (SELECT value FROM json_each WHERE json=a);SELECT * FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');UPDATE t SET a=value FROM json_each WHERE json=a;SELECT * FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t LEFT JOIN json_each ON json=a AND value=3
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t LEFT JOIN json_each WHERE json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t JOIN json_each ON json=a JOIN json_each e2 ON e2.json=a
CREATE VIEW v AS SELECT value FROM json_each WHERE json='[7]';SELECT * FROM v
WITH x AS (SELECT value FROM json_each WHERE json='[7]') SELECT * FROM x
SELECT value FROM (SELECT * FROM json_each) WHERE json='[7]'
SELECT * FROM json_each j WHERE j.json='[7]' AND j.root='$'
SELECT rowid,value FROM json_each WHERE json='[7,8]' ORDER BY rowid DESC LIMIT 1
SELECT value FROM json_each WHERE json='[7,8]' GROUP BY value HAVING json='[7,8]'
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM t CROSS JOIN json_each WHERE json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each CROSS JOIN t WHERE json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each LEFT JOIN t ON json=a
SELECT value FROM json_each WHERE json=5
SELECT value FROM json_each WHERE json='["a"]' AND value='a' AND key=0
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each ON json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each ON json='[1,9]' AND a='[3]'
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT t.a,value FROM t RIGHT JOIN json_each WHERE json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM t JOIN json_each ON root='$' WHERE json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each JOIN t ON json=a AND value>1
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each CROSS JOIN t ON json=a
CREATE TABLE t(a);CREATE TABLE u(b);INSERT INTO u VALUES(1);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value,b FROM json_each JOIN t ON json=a LEFT JOIN u ON b=value
CREATE TABLE t(a);CREATE TABLE u(b);INSERT INTO u VALUES(1);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value,b FROM u LEFT JOIN json_each ON value=b JOIN t ON json=a
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');UPDATE t SET a=value FROM json_each WHERE json=a AND value=2;SELECT * FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');UPDATE t SET a=value FROM json_each WHERE json='[5]' AND value=5;SELECT * FROM t
SELECT value FROM json_each('{"a":[1,2]}') WHERE root LIKE '$'
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each JOIN t USING(json)
CREATE TABLE t(json);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each JOIN t USING(json)
CREATE TABLE t(json);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT value FROM json_each NATURAL JOIN t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');DELETE FROM t WHERE EXISTS(SELECT 1 FROM json_each WHERE json=a AND value=3);SELECT * FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT (SELECT group_concat(value) FROM json_each WHERE json=t.a) FROM t
CREATE TABLE t(a);INSERT INTO t VALUES('[1,2]'),('[3]');SELECT a FROM t WHERE 3 IN (SELECT value FROM json_each WHERE json=a)
SELECT value FROM json_each AS j WHERE j.json='[1,2]' AND j.value>1
SELECT value FROM json_tree WHERE json='[1,[2]]' AND root='$[1]'
CREATE VIEW v AS SELECT value FROM json_each WHERE json='[[7]]';SELECT json_array(value) FROM v
WITH c AS (SELECT value FROM json_each WHERE json='[[7]]') SELECT json_array(value) FROM c
WITH c AS MATERIALIZED (SELECT value FROM json_each WHERE json='[[7]]') SELECT json_array(value) FROM c
SELECT value, hex(json) FROM json_each WHERE json=jsonb('[4]')
"#;

/// Generated columns that return JSON, read by a query.
const GENERATED: &str = r#"
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',5);CREATE INDEX i ON t(b);SELECT json_array(b),c FROM t WHERE b='[1]'
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',5);CREATE INDEX i ON t(c);SELECT json_array(b),c FROM t WHERE c=5
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',5);CREATE INDEX i ON t(c,b);SELECT json_array(b),c,a FROM t WHERE c=5
CREATE TABLE t(a,b INT AS (json(a)));INSERT INTO t VALUES('1'),('[1]'),('"x"'),(NULL);SELECT subtype(b),json_array(b) FROM t
CREATE TABLE t(a,b REAL AS (json(a)));INSERT INTO t VALUES('1'),('1.5');SELECT subtype(b),json_array(b) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(b) FROM t ORDER BY b
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(b) x FROM t ORDER BY x
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT DISTINCT json_array(b) x FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(b),count(*) FROM t GROUP BY b
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(b),count(*) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(b),count(*) FROM t GROUP BY rowid
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_group_array(b) FROM t GROUP BY rowid
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_group_array(b ORDER BY a) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_group_array(DISTINCT b) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(v) FROM (SELECT b v FROM t LIMIT 5)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(v) FROM (SELECT b v FROM t UNION ALL SELECT a FROM t)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');CREATE VIEW w AS SELECT * FROM t;SELECT json_array(a,b) FROM w
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_array(max(b)),json_array(min(b,'x')),json_array(+b),json_array(coalesce(NULL,b)),json_array(b||'') FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array((SELECT b)),(SELECT json_array(b)),(SELECT json_array(max(b))) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(y.b),json_array(x.b) FROM t x JOIN t y ON x.b=y.b
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(y.b),json_array(x.b) FROM t x JOIN t y ON x.a=y.a AND y.b>''
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');WITH c AS MATERIALIZED (SELECT * FROM t) SELECT json_array(b) FROM c
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(x.b) FROM t x RIGHT JOIN (SELECT 1 z) y ON 1
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(x.b) FROM (SELECT 1 z) y FULL JOIN t x ON 1
CREATE TABLE t(a,b AS (a->'$.x'),c AS (a->>'$.x'));INSERT INTO t VALUES('{"x":[1]}');SELECT json_array(b,c),json_object('b',b),json_insert('{}','$.q',b) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT value,json_array(b) FROM t,json_each(b)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');CREATE INDEX i ON t(a,json_array(b));SELECT json_array(b) FROM t WHERE a='[2]'
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT count(*) FROM t WHERE json_array(b)='[[2]]';SELECT count(*) FROM t GROUP BY 1 HAVING json_array(b)='[[2]]'
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT a FROM t ORDER BY json_array(b);DELETE FROM t WHERE json_array(b)='[[2]]';SELECT count(*) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');UPDATE t SET a=json_array(b) WHERE b='[1]' RETURNING json_array(b),a;SELECT a,b FROM t
CREATE TABLE t(a,b AS (json(a)) COLLATE nocase);INSERT INTO t VALUES('[2]');SELECT json_array(b),json_array(v) FROM t,(SELECT b v FROM t)
CREATE TABLE t(k PRIMARY KEY,a,b AS (json(a))) WITHOUT ROWID;INSERT INTO t VALUES(1,'[2]');SELECT json_array(b) FROM t
CREATE TEMP TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b) FROM t
ATTACH ':memory:' AS z;CREATE TABLE z.t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b) FROM t;SELECT json_array(b) FROM z.t,(SELECT 1)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]'),('[1]');SELECT json_group_array(b) OVER (ORDER BY a),json_array(b),json_array(max(b) OVER ()) FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(v) FROM t LEFT JOIN (SELECT b v FROM t) ON 1
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(CASE WHEN a THEN 1 ELSE b END),json_array(iif(1,b,2)),json_quote(b),json_set('[]','$[0]',b),jsonb_array(b)=jsonb('[[2]]') FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b) FROM t INDEXED BY i;
CREATE TABLE t(a,b AS (jsonb(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b),subtype(b) FROM t;
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');CREATE INDEX i ON t(json_array(b));SELECT json_array(b) FROM t;PRAGMA integrity_check
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');CREATE INDEX i ON t(a) WHERE json_array(b)='[[2]]';SELECT count(*) FROM t WHERE json_array(b)='[[2]]' AND a='[2]';PRAGMA integrity_check
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b) FROM t WHERE b IN ('[2]') OR a='[2]'
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[2]');SELECT json_array(b) FROM t WHERE b='[2]'
"#;

/// A JSON value on its way into a table: what CHECK, generated columns,
/// RETURNING, upserts, triggers and indexes see of it.
const WRITES: &str = r#"
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r BEFORE INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(json_array(old.a,new.a));END;INSERT INTO t VALUES(json('[2]'));UPDATE t SET a=json('[3]');SELECT x FROM l
CREATE TABLE t(a);INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t VALUES(1);UPDATE t SET a=json('[2]') RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t VALUES(1),(json('[2]')) RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t SELECT json('[2]') RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t SELECT json('[2]') FROM (SELECT 1) RETURNING json_array(a)
CREATE TABLE t(a);CREATE TABLE s(x);INSERT INTO s VALUES('[1]'),('[2]');INSERT INTO t SELECT json(x) FROM s RETURNING json_array(a)
CREATE TABLE t(a,b);INSERT INTO t(b) SELECT value FROM json_each('[[1],[2]]') RETURNING json_array(b)
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,1);INSERT INTO t VALUES(1,json('[2]')) ON CONFLICT(i) DO UPDATE SET a=json_array(excluded.a);SELECT a FROM t
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,1);INSERT INTO t VALUES(1,json('[2]')) ON CONFLICT(i) DO UPDATE SET a=excluded.a RETURNING json_array(a)
CREATE TABLE t(a, b AS (json_array(a)));INSERT INTO t(a) VALUES(json('[2]')) RETURNING b;SELECT b FROM t
CREATE TABLE t(a, b AS (json_array(a)) STORED);INSERT INTO t(a) VALUES(json('[2]')) RETURNING b;SELECT b FROM t
CREATE TABLE t(a, b AS (json_array(a)) STORED);INSERT INTO t(a) VALUES(1);UPDATE t SET a=json('[2]');SELECT b FROM t
CREATE TABLE t(a DEFAULT (json('[7]')),c);INSERT INTO t(c) VALUES(1) RETURNING json_array(a)
CREATE TABLE t(a TEXT);INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a)
CREATE TABLE t(a INT);INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a),subtype(a)
CREATE TABLE t(a INT);INSERT INTO t VALUES(json('2')) RETURNING json_array(a),subtype(a)
CREATE TABLE t(a,b);INSERT INTO t VALUES(json('[2]'),1);UPDATE t SET b=2 RETURNING json_array(a)
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t WHEN json_array(new.a)='[[2]]' BEGIN INSERT INTO l VALUES(1);END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES((SELECT json_array(new.a))),(json_array((SELECT new.a))),(json_array(new.a||'')),(json_array(max(new.a,'')));END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE VIEW v AS SELECT 1 a;CREATE TABLE l(x);CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO v VALUES(json('[2]'));SELECT x FROM l
CREATE VIEW v AS SELECT json('[1]') a;CREATE TABLE l(x);CREATE TRIGGER r INSTEAD OF UPDATE ON v BEGIN INSERT INTO l VALUES(json_array(old.a,new.a));END;UPDATE v SET a=json('[2]');SELECT x FROM l
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET (a,b)=(json('[2]'),json('[3]')) RETURNING json_array(a,b)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET (a,b)=(SELECT json('[2]'),json('[3]')) RETURNING json_array(a,b)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET a=(SELECT json('[2]')),b=(SELECT value FROM json_each('[[3]]')) RETURNING json_array(a,b)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET a=value FROM json_each('[[3]]') RETURNING json_array(a,b)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET a=json(value) FROM json_each('[[3]]') RETURNING json_array(a,b)
CREATE TABLE t(a UNIQUE);INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a)
CREATE TABLE t(a,b,PRIMARY KEY(b)) WITHOUT ROWID;INSERT INTO t VALUES(json('[2]'),1) RETURNING json_array(a);UPDATE t SET a=json('[3]') RETURNING json_array(a)
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_object('n',new.a));END;INSERT INTO t SELECT json_group_array(value) FROM json_each('[1,2]');SELECT x FROM l
CREATE TABLE t(a);CREATE TABLE u(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO u VALUES(new.a);END;CREATE TRIGGER r2 AFTER INSERT ON u BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a CHECK(json_array(a)<>'[[2]]'));INSERT INTO t VALUES(json('[3]'));UPDATE t SET a=json('[2]')
CREATE TABLE t(a,b);INSERT INTO t VALUES(json('[2]'),json('[3]')) RETURNING json_array(a,b),json_group_array(a)
CREATE TABLE t(a);INSERT INTO t SELECT json('[2]') UNION ALL SELECT json('[3]') RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t SELECT json('[2]') ORDER BY 1 RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t WITH c AS (SELECT json('[2]') x) SELECT x FROM c RETURNING json_array(a)
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO t SELECT json('[2]');SELECT x FROM l
CREATE TABLE t(a);INSERT INTO t VALUES(1);INSERT INTO t SELECT json('['||a||']') FROM t RETURNING json_array(a)
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER DELETE ON t BEGIN INSERT INTO l VALUES(json_array(old.a));END;INSERT INTO t VALUES(json('[2]'));DELETE FROM t;SELECT x FROM l
CREATE TABLE t(a,b AS (json(a)));CREATE TABLE l(x);CREATE TRIGGER r AFTER DELETE ON t BEGIN INSERT INTO l VALUES(json_array(old.b));END;INSERT INTO t VALUES('[2]');DELETE FROM t;SELECT x FROM l
CREATE TABLE t(a,b AS (json(a)) STORED);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.b));END;CREATE TRIGGER r2 AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(json_array(old.b,new.b));END;INSERT INTO t VALUES('[2]');UPDATE t SET a='[3]';SELECT x FROM l
CREATE TABLE t(a,b AS (json(a)));CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.b));END;CREATE TRIGGER r2 AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(json_array(old.b,new.b));END;INSERT INTO t VALUES('[2]');UPDATE t SET a='[3]';SELECT x FROM l
CREATE VIEW v AS SELECT value a,1 b FROM json_each('[[1]]');CREATE TABLE l(x);CREATE TRIGGER r INSTEAD OF UPDATE ON v BEGIN INSERT INTO l VALUES(json_array(old.a,new.a,new.b));END;UPDATE v SET a=a;UPDATE v SET b=a;UPDATE v SET b=json(a);SELECT x FROM l
CREATE VIEW v AS SELECT 1 a,2 b;CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN SELECT 1;END;INSERT INTO v(b,a) VALUES(json('[2]'),3) RETURNING json_array(a,b);INSERT INTO v VALUES(json('[2]'),3),(1,2) RETURNING json_array(a,b);INSERT INTO v SELECT json('[2]'),3 RETURNING json_array(a,b)
CREATE TEMP TABLE t(a,b AS (json(a)));INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a,b);UPDATE t SET a=json('[3]') RETURNING json_array(a,b);DELETE FROM t RETURNING json_array(a,b)
ATTACH ':memory:' AS z;CREATE TABLE z.t(a,b AS (json(a)));INSERT INTO z.t VALUES(json('[2]')) RETURNING json_array(a,b);UPDATE z.t SET a=json('[3]') RETURNING json_array(a,b);DELETE FROM z.t RETURNING json_array(a,b)
CREATE TEMP TABLE t(a);CREATE TABLE s(x);INSERT INTO s VALUES('[1]');INSERT INTO t VALUES((SELECT max(json(x)) FROM s)) RETURNING json_array(a);INSERT INTO t VALUES(coalesce(json('[5]'),(SELECT x FROM s))) RETURNING json_array(a),a
CREATE TABLE t(a,b,c);INSERT INTO t(c,a) VALUES(json('[1]'),json('[2]')) RETURNING json_array(a,b,c),a,c;INSERT INTO t(b) VALUES(json('{"x":1}')) RETURNING json_array(a,b,c);SELECT a,b,c FROM t
CREATE TABLE t(i INTEGER PRIMARY KEY,b);INSERT INTO t VALUES(json('5'),json('6')) RETURNING json_array(i,b),i;UPDATE t SET i=json('7') RETURNING json_array(i,b),i;UPDATE t SET rowid=json('8'),b=json('[1]') RETURNING json_array(i,b),i;INSERT INTO t(rowid,b) VALUES(json('9'),2);SELECT i,b FROM t
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET a=json('[1]'),a=5 RETURNING json_array(a);UPDATE t SET a=5,a=json('[1]') RETURNING json_array(a);UPDATE t SET a=json('[1]'),b=a RETURNING json_array(a,b)
CREATE TABLE t(a UNIQUE,b);INSERT INTO t VALUES('[1]',2);INSERT INTO t VALUES(json('[1]'),3) ON CONFLICT(a) DO UPDATE SET b=json_array(excluded.a,t.a,excluded.b) WHERE json_array(excluded.a)='[[1]]' RETURNING json_array(a,b),b
CREATE TABLE t(a,b AS (json(a)) UNIQUE,c);INSERT INTO t VALUES('[1]',2);INSERT INTO t VALUES('[1]',3) ON CONFLICT(b) DO UPDATE SET c=json_array(excluded.b,t.b,b) RETURNING c
CREATE TABLE t(a,b AS (json_array(a)) STORED);INSERT INTO t(a) VALUES(1);UPDATE t SET a=json('[2]');UPDATE t SET a=a;SELECT b FROM t
CREATE TABLE t(a,b AS (json_array(a)) STORED CHECK(b<>'[[2]]'));INSERT INTO t(a) VALUES(json('[2]'))
CREATE TABLE t(a DEFAULT (json_array(random()>5)),b DEFAULT '[1]');INSERT INTO t DEFAULT VALUES RETURNING json_array(json_type(a),b),json_array(a) LIKE '[[%'
PRAGMA recursive_triggers=1;CREATE TABLE t(a PRIMARY KEY,b AS (json(a)));CREATE TABLE l(x);CREATE TRIGGER d AFTER DELETE ON t BEGIN INSERT INTO l VALUES(json_array(old.a,old.b));END;CREATE TRIGGER i AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a,new.b));END;INSERT INTO t VALUES('[1]');REPLACE INTO t VALUES(json('[1]'));SELECT x FROM l
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r BEFORE UPDATE ON t WHEN json_array(new.a)='[[3]]' BEGIN INSERT INTO l VALUES(json_array(old.a,new.a));END;INSERT INTO t VALUES(1),(2);UPDATE t SET a=json('['||(a+1)||']');SELECT x FROM l;SELECT a FROM t
CREATE TABLE t(a,b);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_object('a',new.a,'b',new.b));END;INSERT INTO t VALUES(json('[2]'),jsonb('[3]'));SELECT x FROM l
CREATE TABLE t(a);INSERT INTO t VALUES(json('[2]')) RETURNING (SELECT json_array(a)),json_array((SELECT a)),json_array((SELECT max(a) FROM t x)),(SELECT json_group_array(t.a) FROM json_each('[1,2]'))
CREATE TABLE t(a);INSERT INTO t VALUES(json('[2]')||'x') RETURNING json_array(a),a;INSERT INTO t VALUES(jsonb('[2]')) RETURNING json_array(a);INSERT INTO t VALUES(json(NULL)) RETURNING json_array(a);INSERT INTO t VALUES(json_extract('{"a":5}','$.a')) RETURNING json_array(a),typeof(a);INSERT INTO t VALUES(json_extract('{"a":"x"}','$.a')) RETURNING json_array(a),a
CREATE TABLE t(a) STRICT
CREATE TABLE t(a TEXT,b INT) STRICT;INSERT INTO t VALUES(json('[1]'),json('5')) RETURNING json_array(a,b),typeof(b)
CREATE TABLE p(a PRIMARY KEY);CREATE TABLE c(x REFERENCES p ON UPDATE CASCADE);PRAGMA foreign_keys=1;INSERT INTO p VALUES('[1]');INSERT INTO c VALUES(json('[1]')) RETURNING json_array(x);UPDATE p SET a=json('[2]');SELECT x FROM c;SELECT json_array(x) FROM c
CREATE TABLE t(a);WITH c AS (SELECT 1) INSERT INTO t VALUES(json('[2]')) RETURNING json_array(a)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET (a,b)=(json('[1]'),3) RETURNING json_array(a,b);UPDATE t SET (a,b)=(SELECT 1,2) RETURNING json_array(a,b);UPDATE t SET b=(SELECT json_group_array(a) FROM t) RETURNING json_array(a,b)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1),('[2]',2);UPDATE t SET c=x.b FROM t x WHERE x.rowid=t.rowid RETURNING json_array(c);UPDATE t SET c=json_array(x.b,t.b) FROM t x WHERE x.rowid=t.rowid;SELECT c FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]'),('[2]');CREATE INDEX i ON t(json_array(b));DELETE FROM t WHERE json_array(b)='[[1]]';UPDATE t SET a='[3]' WHERE json_array(b)='[[2]]';SELECT a FROM t;PRAGMA integrity_check;SELECT a FROM t ORDER BY json_array(b)
CREATE TABLE t(a,b AS (json(a)));CREATE UNIQUE INDEX i ON t(json_array(b));INSERT INTO t VALUES('[1]');INSERT INTO t VALUES('[1]') ON CONFLICT(json_array(b)) DO NOTHING;INSERT OR REPLACE INTO t VALUES('[1]');SELECT count(*) FROM t;PRAGMA integrity_check
SELECT json_array(value),count(*) FROM json_each('[[1],[1],[2]]') GROUP BY json_array(value)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]'),('[1]'),('[2]');SELECT json_array(b),count(*) FROM t GROUP BY json_array(b)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]'),('[1]'),('[2]');SELECT json_array(b),count(*) FROM t GROUP BY 1 ORDER BY json_array(b) DESC
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');UPDATE t SET a=b RETURNING json_array(a)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);UPDATE t SET c=b RETURNING json_array(c),json_array(b)
CREATE TABLE t(a DEFAULT (json('[7]')),c);INSERT INTO t(c) VALUES(1),(2) RETURNING json_array(a)
CREATE TABLE t(a DEFAULT (json('[7]')),c);INSERT INTO t(c) SELECT value FROM json_each('[1]') RETURNING json_array(a)
CREATE TABLE t(a DEFAULT (json('[7]')),c);INSERT INTO t DEFAULT VALUES RETURNING json_array(a)
CREATE TABLE t(a NOT NULL ON CONFLICT REPLACE DEFAULT (json('[7]')),c);INSERT INTO t(a) VALUES(NULL) RETURNING json_array(a)
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');DELETE FROM t RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)) STORED);INSERT INTO t VALUES('[1]');DELETE FROM t RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)) STORED);INSERT INTO t VALUES('[1]') RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)) STORED);INSERT INTO t VALUES('[1]'),('[2]') RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)) STORED,c);INSERT INTO t VALUES('[1]',1);UPDATE t SET c=2 RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)) STORED,c);INSERT INTO t VALUES('[1]',1);UPDATE t SET a='[2]' RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);SELECT json_array(v) FROM (SELECT +b v FROM t);SELECT json_array(v) FROM (SELECT coalesce(b,1) v FROM t)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);SELECT json_array(b),c FROM t WHERE b='[1]' OR c=1
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);CREATE INDEX j ON t(c);SELECT json_array(b),c FROM t WHERE b='[1]' OR c=1
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);SELECT json_array(b) FROM t ORDER BY b
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);SELECT json_group_array(b) FROM t GROUP BY b
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);UPDATE t SET c=json_array(b) WHERE b='[1]';SELECT c FROM t;DELETE FROM t WHERE b='[1]' RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);UPDATE t SET c=json_array(b);SELECT c FROM t;DELETE FROM t RETURNING json_array(b)
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);SELECT json_array(b) FROM t WHERE c IN (SELECT c FROM t WHERE json_array(b)='[[1]]')
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1),('[2]',1);SELECT DISTINCT json_array(b) FROM t WHERE EXISTS(SELECT 1 FROM t x WHERE json_array(x.b)=json_array(t.b))
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);SELECT json_array((SELECT b FROM t UNION ALL SELECT 1)),json_array((SELECT b FROM t EXCEPT SELECT 1)),json_array((SELECT max(b) FROM t)),json_array((SELECT b FROM t ORDER BY a))
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);SELECT json_array(x) FROM (SELECT b x,row_number() OVER () FROM t);SELECT json_array(b),json_array(max(b)) FROM t GROUP BY c;SELECT json_array(max(b)),sum(c) OVER () FROM t
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);SELECT json_array(x.b) FROM t x JOIN t y USING(a);SELECT json_array(b) FROM t x NATURAL JOIN t y;SELECT json_array(b) FROM t x FULL JOIN t y USING(b)
CREATE TABLE t(a,b AS (json(a)),c AS (coalesce(b,1)),d AS (json_array(c)));INSERT INTO t VALUES('[1]');SELECT json_array(c),d FROM t
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');SELECT json_array(b) FROM t LIMIT 1;SELECT json_array(b) FROM t ORDER BY a LIMIT 1;SELECT json_array(b) FROM t ORDER BY rowid DESC LIMIT 1
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l SELECT json_array(new.a) FROM t;INSERT INTO l SELECT json_array(x) FROM (SELECT new.a x);INSERT INTO l SELECT json_group_array(new.a) FROM t;UPDATE l SET x=json_array(new.a) WHERE rowid=1;END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a);CREATE INDEX i ON t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l SELECT count(*) FROM t WHERE a=new.a;INSERT INTO l VALUES(new.a);INSERT INTO l VALUES(new.a||'x');INSERT INTO l VALUES(typeof(new.a));END;INSERT INTO t VALUES(json('[2]'));SELECT x FROM l
CREATE TABLE t(a,b AS (a->'$.x'));INSERT INTO t VALUES('{"x":{"y":1}}');SELECT json_object('x',b),json_insert('[]','$[#]',b),b FROM t WHERE b->>'y'=1
CREATE TABLE t(i INTEGER PRIMARY KEY,a,UNIQUE(a));INSERT INTO t VALUES(1,'[1]');REPLACE INTO t VALUES(2,json('[1]')) RETURNING json_array(a);INSERT OR IGNORE INTO t VALUES(3,json('[3]')) RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t VALUES((SELECT json('[1]'))) RETURNING json_array(a);INSERT INTO t VALUES((SELECT value FROM json_each('[[1]]'))) RETURNING json_array(a);INSERT INTO t VALUES(coalesce(NULL,json('[1]'))) RETURNING json_array(a);INSERT INTO t VALUES(json('[1]')||'') RETURNING json_array(a)
CREATE TABLE t(a);INSERT INTO t VALUES(1);UPDATE t SET a=(SELECT json_group_array(1) FROM t) RETURNING json_array(a)
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);UPDATE t SET (b,a)=(SELECT json('[2]'),value FROM json_each('[[3]]')) RETURNING json_array(a,b);UPDATE t SET (b,a)=(SELECT value,json('[2]') FROM json_each('[[3]]')) RETURNING json_array(a,b);UPDATE t SET (b,a)=(SELECT 1,json('[2]') UNION ALL SELECT 2,3) RETURNING json_array(a,b)
CREATE TABLE t(a,b AS (json(a)),c CHECK(json_array(b)='[[1]]' OR c));INSERT INTO t VALUES('[1]',0);SELECT count(*) FROM t;UPDATE t SET a='[2]'
CREATE TABLE t(a);CREATE TABLE l(x);CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a));END;INSERT INTO t VALUES(json('[2]')),(json('[3]'));SELECT x FROM l
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');CREATE TABLE u AS SELECT json_array(b) x FROM t;SELECT x FROM u;INSERT INTO u SELECT json_array(b) FROM t;SELECT count(*) FROM u WHERE x='[[1]]'
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');WITH RECURSIVE c(n,x) AS (SELECT 1,json_array(b) FROM t UNION ALL SELECT n+1,json_array(b) FROM t,c WHERE n<2) SELECT x FROM c
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');CREATE VIEW v AS SELECT b, json_array(b) c FROM t;SELECT json_array(b),c FROM v;SELECT json_array(b) FROM (SELECT * FROM v WHERE b>'') WHERE c>''
CREATE TABLE t(a,b AS (json(a)));INSERT INTO t VALUES('[1]');SELECT json_array(b) FROM t WHERE json_array(b)='[[1]]' AND rowid=1;SELECT x.a FROM t x JOIN t y ON json_array(x.b)=json_array(y.b) AND json_array(x.b)='[[1]]';SELECT x.a FROM t x LEFT JOIN t y ON json_array(y.b)='[[1]]' WHERE json_array(y.b)='[[1]]'
"#;

/// JSON expressions the query groups by.
const GROUPED: &str = r#"
SELECT json_array(json('[1]')) FROM json_each('[1,2]') GROUP BY json('[1]')
SELECT json_array(v) FROM (SELECT json('[1]') v FROM json_each('[1,2]')) GROUP BY v
SELECT json_array(json(value)) FROM json_each('[1,"[2]"]') GROUP BY json(value)
SELECT json_array(v),v FROM (SELECT json(value) v FROM json_each('[1,"[2]"]')) GROUP BY v
SELECT json_array(CASE WHEN 1 THEN json(value) END) FROM json_each('[1,"[2]"]') GROUP BY json(value)
SELECT (SELECT json(value) FROM json_each('["[2]"]') GROUP BY json(value)),json_array((SELECT json(value) FROM json_each('["[2]"]') GROUP BY json(value)))
SELECT json_array((SELECT value FROM json_each('[[3]]') GROUP BY value))
SELECT json_quote(CASE WHEN 2 IS NULL THEN 1 ELSE value END) FROM json_each('[[1],[2]]') GROUP BY value
SELECT json_array(json_array(value)) FROM json_each('[[1],[2]]') GROUP BY json_array(value)
SELECT json_array(json(value)) FROM json_each('["[1]"]') GROUP BY value||'' HAVING json(value)='[1]' ORDER BY json(value)
SELECT json_array(json(value)) FROM json_each('["[1]","[2]"]') GROUP BY json(value) ORDER BY json(value) DESC
CREATE TABLE t(i INTEGER PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');SELECT i,json_group_array(v) FROM (SELECT i,value v FROM t,json_each(t.a)) GROUP BY +i
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],2]'),('[[5]]');SELECT json_group_array(v) FROM (SELECT value v FROM t, json_each(t.a) LIMIT 1)
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],2]'),('[[5]]');SELECT json_array(v) FROM (SELECT v FROM (SELECT v v FROM (SELECT value v FROM t, json_each(t.a)) q LIMIT 1))
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],2]'),('[[5]]');SELECT json_array((SELECT value v FROM t, json_each(t.a) UNION ALL SELECT v v LIMIT 1)) FROM (SELECT '[1]' v)
SELECT json_array((SELECT json('[1]') v UNION SELECT '[1]' v))
SELECT json_array((SELECT '[1]' UNION SELECT json('[1]')))
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],2]'),('[[5]]');SELECT json_array(CAST(value AS TEXT)) FROM t, json_each(t.a)
CREATE TABLE t(a);INSERT INTO t VALUES('[[1],2]'),('[[5]]');SELECT json_group_array(CAST(value AS TEXT)) FROM t, json_each(t.a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT value FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT value FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(value) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(value) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+value) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+value) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,value,2) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,value,2) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(value)) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(value)) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(value) FROM json_each('[[1]]') GROUP BY value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(value) FROM json_each('[[1]]') GROUP BY value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT +value FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT +value FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+value) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+value) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(++value) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(++value) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,+value,2) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,+value,2) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,+value,2)) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,+value,2)) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(+value)) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(+value)) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(+value) FROM json_each('[[1]]') GROUP BY +value
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(+value) FROM json_each('[[1]]') GROUP BY +value))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT +value v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json(value) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json(value) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json(value)) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(json(value)) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+json(value)) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+json(value)) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,json(value),2) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,json(value),2) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,json(value),2)) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,json(value),2)) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(json(value))) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(json(value))) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(json(value)) FROM json_each('[[1]]') GROUP BY json(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(json(value)) FROM json_each('[[1]]') GROUP BY json(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT json(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(value) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(value) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT json_array(value) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,json_array(value),2) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,json_array(value),2) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,json_array(value),2)) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,json_array(value),2)) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(json_array(value))) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(json_array(value))) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(json_array(value)) FROM json_each('[[1]]') GROUP BY json_array(value)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,value,2) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,value,2) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,iif(1,value,2),2) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,iif(1,value,2),2) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,iif(1,value,2),2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,iif(1,value,2),2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(iif(1,value,2))) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(iif(1,value,2))) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(iif(1,value,2)) FROM json_each('[[1]]') GROUP BY iif(1,value,2)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT iif(1,value,2) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT CAST(value AS TEXT) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT CAST(value AS TEXT) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,CAST(value AS TEXT),2) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,CAST(value AS TEXT),2) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,CAST(value AS TEXT),2)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,CAST(value AS TEXT),2)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(CAST(value AS TEXT))) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(CAST(value AS TEXT))) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(CAST(value AS TEXT)) FROM json_each('[[1]]') GROUP BY CAST(value AS TEXT)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT CAST(value AS TEXT) v FROM json_each('[[1]]')) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json(a) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json(a) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(json(a)) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+json(a)) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+json(a)) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,json(a),2) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,json(a),2) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,json(a),2)) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,json(a),2)) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(json(a))) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(json(a))) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(json(a)) FROM t GROUP BY json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(json(a)) FROM t GROUP BY json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json(a)) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(json(a)) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(json_array(json(a))) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(json_array(json(a))) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+json_array(json(a))) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+json_array(json(a))) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,json_array(json(a)),2) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,json_array(json(a)),2) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,json_array(json(a)),2)) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,json_array(json(a)),2)) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(json_array(json(a)))) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(json_array(json(a)))) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(json_array(json(a))) FROM t GROUP BY json_array(json(a))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(json_array(json(a))) FROM t GROUP BY json_array(json(a))))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT json_array(json(a)) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT +json(a) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT +json(a) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT v FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+json(a)) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(+json(a)) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(v) FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(++json(a)) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(++json(a)) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(+v) FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,+json(a),2) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT iif(1,+json(a),2) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT iif(1,v,2) FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,+json(a),2)) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(iif(1,+json(a),2)) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(iif(1,v,2)) FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(+json(a))) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_array(upper(+json(a))) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array(upper(v)) FROM (SELECT +json(a) v FROM t) GROUP BY v
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(+json(a)) FROM t GROUP BY +json(a)
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_array((SELECT json_group_array(+json(a)) FROM t GROUP BY +json(a)))
CREATE TABLE t(a);INSERT INTO t VALUES('[1]');SELECT json_group_array(v) FROM (SELECT +json(a) v FROM t) GROUP BY v
"#;

/// `subtype(X)`.
const SUBTYPE: &str = r#"
SELECT subtype(json('[1]'))
SELECT subtype('x'), subtype(1), subtype(NULL), subtype(json_array(1)), subtype(json_extract('[[1]]','$[0]')), subtype(json_quote('a'))
SELECT subtype(value) FROM json_each('[[1],2]')
SELECT subtype(v) FROM (SELECT json('1') v UNION ALL SELECT '[2]')
SELECT subtype(json_group_array(1))
SELECT subtype()
SELECT subtype(1,2)
CREATE TABLE t(a,b AS (subtype(a)))
CREATE TABLE t(a);CREATE INDEX i ON t(subtype(a))
SELECT subtype(jsonb('[1]')), subtype(json(NULL)),subtype('[1]'->0),subtype('[1]'->>0)
SELECT subtype(max(json('[1]'))), subtype(coalesce(NULL,json('1')))
SELECT subtype(json_type('[1]')), subtype(json_valid('1')), subtype(json_pretty('[1]')), subtype(json_patch('{}','{}')),subtype(json_remove('[1]','$[0]')),subtype(json_remove('[1]'))
"#;

/// What an engine printed for a script, and whether it all ran.
type Run = (String, bool);

/// The statements of `script`: a trigger's program is part of its own.
fn statements(script: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut open = false;
    for part in script.split(';') {
        match out.last_mut() {
            Some(s) if open => {
                s.push(';');
                s.push_str(part);
                open = part != "END";
            }
            _ => {
                open = part.contains(" TRIGGER ") && part.contains(" BEGIN ");
                out.push(part.to_string());
            }
        }
    }
    out
}

/// `script` on hipp, printed as the shell's list mode does.
fn hipp_run(script: &str) -> Run {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut out = String::new();
        for sql in statements(script) {
            let Ok(mut q) = db.prepare(&sql).await else {
                return (out, false);
            };
            loop {
                match q.step().await {
                    Ok(Step::Row) => {}
                    Ok(Step::Done) => break,
                    Err(_) => return (out, false),
                }
                for i in 0..q.column_count() {
                    if i > 0 {
                        out.push('|');
                    }
                    match q.column_value(i) {
                        Some(Value::Integer(v)) => out.push_str(&v.to_string()),
                        Some(Value::Real(f)) => {
                            let mut t = hipp::arena::AVec::new();
                            hipp::record::render_real(f, &mut t);
                            out.push_str(&String::from_utf8_lossy(t.as_slice()));
                        }
                        Some(Value::Text(b) | Value::Blob(b)) => {
                            out.push_str(&String::from_utf8_lossy(b));
                        }
                        Some(Value::Null) | None => {}
                    }
                }
                out.push('\n');
            }
        }
        (out, true)
    })
}

/// `script` on the pin (`-bail`: it stops at the first error).
fn pin_run(script: &str) -> Run {
    let out = std::process::Command::new(common::oracle())
        .args(["-bail", ":memory:", script])
        .output()
        .expect("oracle runs");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success() && out.stderr.is_empty(),
    )
}

/// Every script of `corpus` agrees with the pin.
fn agree(corpus: &str) {
    let mut bad = String::new();
    for script in corpus.lines().filter(|l| !l.is_empty()) {
        let (h, p) = (hipp_run(script), pin_run(script));
        if h != p {
            bad.push_str(&format!("{script}\n  hipp {h:?}\n  pin  {p:?}\n"));
        }
    }
    assert!(bad.is_empty(), "\n{bad}");
}

#[test]
fn nested_values_keep_their_subtype_as_on_the_pin() {
    agree(NESTED);
}

/// Only the join planner reads a join in the order of an index.
#[cfg(feature = "planner")]
#[test]
fn a_group_by_an_index_delivers_keeps_the_subtype() {
    agree(
        "CREATE TABLE t(i PRIMARY KEY,a);INSERT INTO t VALUES(1,'[[1],[2]]'),(2,'[[3]]');\
         SELECT i,json_group_array(value) FROM t,json_each(t.a) GROUP BY i",
    );
}

#[test]
fn json_each_column_names_and_hidden_values() {
    agree(COLUMNS);
}

#[test]
fn right_and_full_joins_of_lateral_calls() {
    agree(RIGHT);
}

#[test]
fn generated_columns_that_return_json() {
    agree(GENERATED);
}

#[test]
fn a_value_being_written_keeps_its_subtype() {
    agree(WRITES);
}

/// The pin reads `max(b)` from the end of the index, which has the
/// column's value.
#[cfg(feature = "planner")]
#[test]
fn an_index_holds_a_generated_column_without_its_subtype() {
    agree(
        r#"
CREATE TABLE t(a,b AS (json(a)),c);INSERT INTO t VALUES('[1]',1);CREATE INDEX i ON t(b);SELECT json_array(max(b)) FROM t;SELECT json_array(max(a)) FROM t;SELECT json_array(min(b)),count(*) FROM t
"#,
    );
}

#[cfg(feature = "temp_triggers")]
#[test]
fn temp_triggers_see_the_subtype() {
    agree(
        r#"
CREATE TABLE t(i INTEGER PRIMARY KEY,a);CREATE TABLE l(x);CREATE TEMP TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES(json_array(new.a));END;CREATE TEMP TRIGGER r2 AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(json_array(old.a,new.a));END;INSERT INTO t VALUES(1,json('[2]'));UPDATE t SET a=json('[3]');INSERT INTO t VALUES(1,json('[4]')) ON CONFLICT DO UPDATE SET a=excluded.a;SELECT x FROM l
"#,
    );
}

#[test]
fn json_group_by_terms() {
    agree(GROUPED);
}

/// The pin files an inserted JSON value under the key of the JSON
/// array, and its own `integrity_check` then misses the row; hipp files
/// what a later read of the column computes.
#[test]
fn an_index_on_a_json_expression_matches_the_stored_row() {
    let run = hipp_run(
        "CREATE TABLE t(a);CREATE INDEX i ON t(json_array(a));\
         INSERT INTO t VALUES(json('[1]'));PRAGMA integrity_check;\
         SELECT count(*) FROM t WHERE json_array(a)='[\"[1]\"]'",
    );
    assert_eq!(format!("{run:?}").matches("ok").count(), 1, "{run:?}");
}

#[test]
fn subtype_function() {
    agree(SUBTYPE);
}

#[cfg(feature = "json_constraints")]
#[test]
fn hidden_columns_give_the_call_its_arguments() {
    agree(HIDDEN);
}

fn refused(sql: &str) {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let r = db.prepare(sql).await;
        assert!(matches!(r, Err(hipp::Error::Unsupported)), "{sql}");
    });
}

/// The pin pushes the reader's constraint down into the subquery; hipp
/// refuses it rather than find no rows.
#[test]
fn hidden_columns_shown_by_a_subquery_are_refused() {
    refused("SELECT value FROM (SELECT json, value FROM json_each) WHERE json = '[7]'");
}

/// Without `json_constraints` a clause that would give the call its
/// arguments is refused; a call that is given them is not.
#[cfg(not(feature = "json_constraints"))]
#[test]
fn hidden_column_constraints_are_refused_without_the_feature() {
    refused("SELECT value FROM json_each WHERE json = '[7]'");
    refused("SELECT value FROM json_each() WHERE json IN ('[7]', '[8]')");
    refused("SELECT value FROM json_each('{\"a\":[1]}') WHERE root = '$.a'");
    refused("SELECT value FROM (SELECT '[1]' a) x JOIN json_each ON json = x.a");
    agree(
        "SELECT value FROM json_each\nSELECT value FROM json_each('[1]') WHERE json = '[1]'\n\
         SELECT value FROM json_each('[1]', '$') WHERE root = '$'\n\
         SELECT value FROM json_each('[1]') WHERE root = '$' AND value > 0",
    );
}
