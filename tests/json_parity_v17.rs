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

/// `script` on hipp, printed as the shell's list mode does.
fn hipp_run(script: &str) -> Run {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut out = String::new();
        for sql in script.split(';') {
            let Ok(mut q) = db.prepare(sql).await else {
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
