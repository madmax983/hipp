//! v0.17 double-quoted strings: a double-quoted name that is no column
//! reads as text, in every place SQLite allows it, and ALTER TABLE's
//! RENAME COLUMN / DROP COLUMN rewrite such a text in the stored schema,
//! differentially vs the pinned oracle (SQLite 3.54.1, live).

#![cfg(all(feature = "xl", feature = "std"))]

mod common;
#[path = "common/pair.rs"]
mod pair;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use pair::{lines, same};

/// Queries and DML: a column wins, then a result alias where one may
/// stand, then the text. Brackets, backquotes and a qualifier never fall
/// back.
#[test]
fn queries() {
    let s = lines(
        r#"CREATE TABLE t(a INT, b TEXT, "x y")
        INSERT INTO t VALUES(1,"abc",'q'),(2,"it""s","a")
        INSERT INTO t(a,b) VALUES("nosuch","b")
        INSERT INTO t(a,b) SELECT "zz","a" FROM t LIMIT 1
        SELECT *, typeof(a) FROM t
        SELECT "hello", "a", "A", "x y", "rowid", "true", "current_time" FROM t WHERE a=1
        SELECT a FROM t WHERE b="abc"
        SELECT a FROM t WHERE "nope"='nope' ORDER BY "zzz", a DESC
        SELECT [nope]
        SELECT `nope`
        SELECT "nope"
        SELECT t."nope" FROM t
        SELECT "t"."a", "main"."t"."b" FROM t LIMIT 1
        SELECT count(*), "g" FROM t GROUP BY "g"
        SELECT count("g"), group_concat("g","-") FROM t
        SELECT a AS z FROM t ORDER BY "z"
        SELECT a AS z FROM t WHERE "z"=1
        SELECT a AS z FROM t GROUP BY "q" HAVING "r"='r'
        SELECT (SELECT "b"), (SELECT "nah" FROM t LIMIT 1) FROM t LIMIT 2
        SELECT * FROM (SELECT "k" FROM t LIMIT 1)
        SELECT "k" FROM (SELECT 'a' AS k)
        SELECT "b" FROM (SELECT "zz" AS q, a FROM t) LIMIT 1
        SELECT q FROM (SELECT "b2" AS q, a AS b2 FROM t) LIMIT 1
        SELECT q FROM (SELECT "c" AS q, a AS b2 FROM t) x, (SELECT 5 AS c) LIMIT 1
        WITH w(c) AS (SELECT "c" FROM t) SELECT * FROM w LIMIT 1
        SELECT a FROM t JOIN (SELECT 1 AS c) ON "c"=a
        SELECT a FROM t JOIN (SELECT 1 AS c) ON "cc"='cc'
        SELECT * FROM t JOIN t AS u ON "a"=1
        SELECT sum(a) OVER (ORDER BY "w"), "p" FROM t
        SELECT a FROM t LIMIT "1"
        SELECT a FROM t UNION SELECT "u" ORDER BY 1
        SELECT a FROM t UNION SELECT "u" ORDER BY "nosuch"
        SELECT DISTINCT "d" FROM t
        VALUES("a","b")
        SELECT CASE "x" WHEN "x" THEN "y" END
        SELECT "a" COLLATE nocase = 'A', ("a","b") = ('a','b')
        SELECT json("[1]"), json_extract('{"a":1}',"$.a"), date("2020-01-01")
        SELECT -"5", NOT "1", "5"+1, "a" IS NULL, "3" BETWEEN 1 AND 4
        SELECT EXISTS(SELECT "a"), 5 IN ("5"), "a" IN (SELECT "a" FROM t)
        SELECT iif("true",1,2), "null", "NULL" IS NULL
        SELECT CAST("12abc" AS INT), typeof("x"), hex("ab"), max("a","b")
        SELECT "%_" LIKE "a" ESCAPE "_", "a" GLOB "a*"
        SELECT 1 WHERE "x" IS NOT NULL
        SELECT "sel", a FROM t
        SELECT "sel", a FROM t LIMIT 1 OFFSET 1
        UPDATE t SET b="new" WHERE "a"=2
        UPDATE t SET a="b" WHERE a=1 RETURNING "b","nn"
        DELETE FROM t WHERE "nope"='x'
        DELETE FROM t WHERE b LIKE "n%"
        SELECT * FROM t
        ATTACH ":memory:" AS "m"
        CREATE TABLE m.t2(p)
        INSERT INTO m.t2 VALUES("pp")
        SELECT * FROM m.t2 WHERE p="pp"
        SELECT value FROM json_each("[1,2]")"#,
    );
    same("dq-query", &s);
}

/// A function's name may be quoted.
#[test]
fn quoted_function_names() {
    let s = lines(
        r#"SELECT "abs"(-1), [abs](-2), `abs`(-3)
        SELECT "count"(*)
        SELECT "nosuch"(1)
        SELECT "cast"(1)
        SELECT "raise"(1)"#,
    );
    let r = same("dq-fn", &s);
    assert_eq!(r[0].0, ["1|2|3"]);
}

/// CHECK, DEFAULT, generated columns, index keys and WHERE, views and
/// triggers.
#[test]
fn schema_objects() {
    let s = lines(
        r#"CREATE TABLE c(a, CHECK("zz"<>7), CHECK("a"<>"seven"))
        INSERT INTO c VALUES('seven')
        INSERT INTO c VALUES('eight')
        CREATE TABLE d(a, b AS ("k"||a), c DEFAULT "dd", d DEFAULT ("d2"))
        INSERT INTO d(a) VALUES("v")
        SELECT * FROM d
        PRAGMA table_info(d)
        CREATE INDEX i1 ON c("nosuch")
        CREATE INDEX i2 ON c(a) WHERE a="eight"
        CREATE INDEX i3 ON c("a")
        CREATE INDEX i4 ON c(a||"q")
        CREATE INDEX i5 ON c('nosuch')
        CREATE INDEX i6 ON c("lit" COLLATE nocase DESC, a)
        CREATE UNIQUE INDEX i7 ON c("one")
        INSERT INTO c VALUES('nine')
        DROP INDEX i7
        SELECT a FROM c WHERE a="eight"
        SELECT a FROM c ORDER BY "b", a
        CREATE VIEW v AS SELECT "vv" AS k, a FROM c
        SELECT * FROM v
        CREATE TRIGGER tr AFTER INSERT ON c WHEN "w"='w' BEGIN INSERT INTO d(a) VALUES("trig"); UPDATE d SET a="z"||new.a WHERE a="trig"; SELECT "sel", a FROM c; END
        INSERT INTO c VALUES(1)
        SELECT * FROM d
        CREATE TABLE p("a", 'b', PRIMARY KEY("a"), UNIQUE("zz"))
        CREATE TABLE u(a PRIMARY KEY, b)
        INSERT INTO u VALUES(1,2)
        INSERT INTO u VALUES(1,3) ON CONFLICT("a") DO UPDATE SET b="strs" WHERE "zip"='zip'
        SELECT * FROM u
        SELECT sql FROM sqlite_schema
        PRAGMA integrity_check"#,
    );
    same("dq-schema", &s);
}

/// A view is resolved alone first: a bare name that only the query
/// around it has is unknown, and a quoted one then finds that column.
#[test]
fn a_view_inside_a_correlated_subquery() {
    let s = lines(
        r#"CREATE TABLE t(a,b)
        INSERT INTO t VALUES(1,2)
        CREATE TABLE u(a,c)
        INSERT INTO u VALUES(1,'outer')
        CREATE VIEW v AS SELECT c AS k, a FROM t
        CREATE VIEW w AS SELECT "c" AS k, a FROM t
        SELECT (SELECT k FROM v) FROM u
        SELECT (SELECT k FROM w) FROM u
        SELECT (SELECT k FROM w LIMIT 1) FROM u
        SELECT EXISTS(SELECT 1 FROM w WHERE k='outer') FROM u
        SELECT c IN (SELECT k FROM w) FROM u
        SELECT (SELECT k FROM (SELECT c AS k FROM t)) FROM u
        SELECT (SELECT k FROM (SELECT "c" AS k FROM t)) FROM u"#,
    );
    same("dq-view", &s);
}

/// RENAME COLUMN and DROP COLUMN turn every double-quoted text of the
/// schema into a single-quoted one; RENAME TO leaves them.
#[test]
fn alter_rewrites_the_texts() {
    let s = lines(
        r#"CREATE TABLE t(a INT, b TEXT, c)
        CREATE TABLE o(x, y CHECK("lit"<>'z'), z AS ("it's"||x), w DEFAULT "dfl", CHECK("x"<>"q""q"))
        CREATE INDEX oi ON o("x", y||"s") WHERE "w"<>"part"
        CREATE VIEW v1 AS SELECT "b", "s1", t."b" AS "s2", (SELECT "s3" FROM o) "x" FROM t WHERE "s4"='s4' GROUP BY "s5" ORDER BY "s1"
        CREATE TEMP VIEW tv AS SELECT "b", "tmp" FROM t
        CREATE UNIQUE INDEX ou ON o(x)
        CREATE TRIGGER g AFTER INSERT ON t WHEN "wh"<>new."b" BEGIN INSERT INTO o(x,y) VALUES("v1", new."c") ON CONFLICT(x) DO UPDATE SET y="up1"||"y" WHERE "up2"<>"x"; UPDATE o SET x="set" WHERE "x"="whr"; DELETE FROM o WHERE "x"="del"; SELECT "sel", "b" FROM t; END
        CREATE TEMP TRIGGER tg AFTER INSERT ON t BEGIN UPDATE t SET b="tmpset"||"a"; END
        CREATE TEMP TABLE tt(p CHECK("ttc"<>p), q)
        CREATE INDEX temp.ti ON tt(q||"x2")
        INSERT INTO t VALUES(1,2,3)
        ALTER TABLE t RENAME TO t2
        SELECT sql FROM sqlite_schema
        SELECT sql FROM sqlite_temp_schema
        ALTER TABLE t2 RENAME COLUMN a TO "aa"
        SELECT sql FROM sqlite_schema
        SELECT sql FROM sqlite_temp_schema
        ALTER TABLE t2 DROP COLUMN c
        DROP TRIGGER g
        ALTER TABLE t2 DROP COLUMN c
        CREATE VIEW v7 AS SELECT "late" FROM t2
        ALTER TABLE t2 DROP COLUMN b
        DROP VIEW v1
        DROP VIEW tv
        DROP TRIGGER tg
        ALTER TABLE t2 DROP COLUMN b
        SELECT sql FROM sqlite_schema
        SELECT * FROM v7
        SELECT * FROM o
        ALTER TABLE tt RENAME COLUMN p TO pp
        SELECT sql FROM sqlite_temp_schema
        PRAGMA integrity_check"#,
    );
    same("dq-alter", &s);
}

/// An index on a lone text stops them, as on the pin; so does a text that
/// the new name would capture where the pin says so.
#[test]
fn alter_with_index_texts() {
    let s = lines(
        r#"CREATE TABLE u(a INTEGER PRIMARY KEY, c, CHECK(rowid>0), CHECK("oid">0), g AS (a+1))
        CREATE INDEX i2 ON u('c' COLLATE nocase, ('c'), c||'c') WHERE "rowid">1 AND u.oid<9 AND 'c'<>'a'
        CREATE TABLE p(x, y, CHECK(rowid>0))
        CREATE INDEX i3 ON p(x) WHERE rowid>1
        ALTER TABLE u RENAME COLUMN a TO id
        SELECT sql FROM sqlite_schema
        ALTER TABLE u RENAME COLUMN c TO cc
        ALTER TABLE p RENAME COLUMN x TO "q c"
        SELECT sql FROM sqlite_schema
        CREATE INDEX i4 ON p('y')
        ALTER TABLE p DROP COLUMN y
        DROP INDEX i4
        CREATE INDEX lone ON p("nocol")
        ALTER TABLE u ADD COLUMN q
        ALTER TABLE u RENAME COLUMN q TO r
        ALTER TABLE u DROP COLUMN q
        DROP INDEX lone
        CREATE INDEX lone ON p(("nocol") COLLATE nocase)
        ALTER TABLE u DROP COLUMN q
        DROP INDEX lone
        ALTER TABLE u DROP COLUMN q
        CREATE VIEW v2 AS SELECT "z" AS k FROM p
        ALTER TABLE p RENAME COLUMN y TO "z"
        SELECT sql FROM sqlite_schema
        SELECT * FROM v2"#,
    );
    same("dq-index", &s);
}

fn names(sql: &str) -> String {
    const SETUP: &str = "CREATE TABLE t(a,b,x); INSERT INTO t VALUES(1,'a','x');
        CREATE VIEW vv AS SELECT x COLLATE nocase, \"zork\", \"b\" FROM t;";
    let out = std::process::Command::new(common::oracle())
        .args([":memory:", "-header", SETUP, sql])
        .output()
        .expect("oracle runs");
    assert!(out.stderr.is_empty(), "{sql}: {out:?}");
    let pin = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let ours = block_on(async {
        let fs = FileStorage::open(common::temp_db("dq-names")).expect("fs open");
        let mut c = Connection::open(fs, Config::default()).await.expect("open");
        for s in SETUP.split(';').filter(|s| !s.trim().is_empty()) {
            let mut q = c.prepare(s).await.expect("setup");
            while q.step().await.expect("setup") != Step::Done {}
        }
        let q = c.prepare(sql).await.expect("prepare");
        (0..q.column_count())
            .map(|i| String::from_utf8_lossy(q.column_name(i).unwrap_or_default()).into_owned())
            .collect::<Vec<_>>()
            .join("|")
    });
    assert_eq!(ours, pin, "{sql}");
    ours
}

/// What a column written as a text, or under COLLATE, is called.
#[test]
fn column_names() {
    assert_eq!(names("SELECT \"nah\", \"a\" FROM t"), "\"nah\"|a");
    assert_eq!(names("SELECT * FROM (SELECT \"nah\" FROM t)"), "nah");
    names("SELECT x COLLATE nocase, \"zork\" COLLATE nocase, \"zork\" FROM t");
    // (An older bug: such a column lost its name.)
    assert_eq!(names("SELECT x FROM (SELECT x COLLATE nocase FROM t)"), "x");
    names("SELECT * FROM (SELECT x COLLATE nocase, \"zork\" COLLATE nocase FROM t LIMIT 1)");
    names("SELECT * FROM vv");
    names("WITH q AS (SELECT x COLLATE nocase, \"zork\" FROM t) SELECT * FROM q");
}

#[test]
fn conflict_targets() {
    same(
        "dq-target",
        &lines(
            "CREATE TABLE k(a, b)
             CREATE UNIQUE INDEX k1 ON k(a, \"zz\")
             CREATE UNIQUE INDEX k2 ON k(\"b\")
             INSERT INTO k VALUES(1, 2)
             INSERT INTO k VALUES(1, 3) ON CONFLICT(a, \"zz\") DO UPDATE SET b=9
             INSERT INTO k VALUES(1, 3) ON CONFLICT(a, 'zz') DO UPDATE SET b=8
             INSERT INTO k VALUES(1, 3) ON CONFLICT(\"a\", \"zz\") DO UPDATE SET b=\"b\"+1
             INSERT INTO k VALUES(4, 9) ON CONFLICT(\"b\") DO UPDATE SET b=\"tt\"
             INSERT INTO k VALUES(5, 10) ON CONFLICT(\"rowid\") DO NOTHING
             INSERT INTO k VALUES(6, 'tt') ON CONFLICT(\"q\") DO NOTHING
             SELECT * FROM k",
        ),
    );
}
