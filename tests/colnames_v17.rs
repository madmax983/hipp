//! Result column names and declared types on the library API (v0.17,
//! `sql`): `Statement::column_name` / `Statement::column_decltype`,
//! the pin's `sqlite3_column_name` / `sqlite3_column_decltype`.
//!
//! The expected names and types below were read from SQLite 3.54.1
//! itself (the pin's amalgamation as the `apsw` 3.54.1.0 package
//! bundles it: `Cursor.getdescription()` is `sqlite3_column_name` and
//! `sqlite3_column_decltype`), so this file is a claim test without
//! the oracle binary. `names_match_the_pin_shell` also checks the
//! names against the pinned shell's `-header` output when the
//! oracle is the pin.
#![cfg(feature = "sql")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

type Expect = &'static [(
    &'static str,
    &'static [(&'static str, Option<&'static str>)],
)];

const CORE_SETUP: &str = "CREATE TABLE t(Ab varchar(10), b INT, c, id integer primary key);\nCREATE TABLE u(x Text, b real);\nCREATE TABLE n(a, b);\nCREATE TABLE q(a \"my type\", d \"a\"\"b\", e varchar ( 10 ), g [blob]);\nCREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\nCREATE TABLE g(a INT, b TEXT GENERATED ALWAYS AS (a||''));\nINSERT INTO t VALUES (1,1,1,1);\nINSERT INTO u VALUES (1,1);\nINSERT INTO n VALUES (1,1);\nINSERT INTO q VALUES (1,1,1,1);\nINSERT INTO w VALUES ('a',1);\nINSERT INTO g(a) VALUES (1);\nCREATE VIEW v AS SELECT ab, b+1, c AS cc FROM t;\nCREATE VIEW v2(p, q) AS SELECT ab, b FROM t;\nCREATE VIEW vv AS SELECT * FROM v;\nCREATE TEMP VIEW tv AS SELECT x, b FROM u;\nCREATE TEMP TABLE tt(z num);\nINSERT INTO tt VALUES (5)";

const CORE: Expect = &[
    (
        "SELECT ab, B, c, rowid, id, b+1, ab COLLATE nocase, (ab), +ab FROM t",
        &[
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
            ("id", Some("INTEGER")),
            ("b+1", None),
            ("ab COLLATE nocase", None),
            ("Ab", Some("varchar(10)")),
            ("+ab", None),
        ],
    ),
    (
        "SELECT oid, _rowid_, T.AB, main.t.b FROM t AS T",
        &[
            ("id", Some("INTEGER")),
            ("id", Some("INTEGER")),
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
        ],
    ),
    (
        "SELECT x FROM (SELECT ab AS x FROM t)",
        &[("x", Some("varchar(10)"))],
    ),
    (
        "SELECT * FROM (SELECT AB, b, b FROM t)",
        &[
            ("AB", Some("varchar(10)")),
            ("b", Some("INT")),
            ("b:1", Some("INT")),
        ],
    ),
    (
        "SELECT * FROM (SELECT t.ab, main.t.B, \"c\", [id] FROM t)",
        &[
            ("ab", Some("varchar(10)")),
            ("B", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
        ],
    ),
    (
        "SELECT * FROM (SELECT ab COLLATE nocase FROM t)",
        &[("ab", None)],
    ),
    (
        "SELECT * FROM (SELECT rowid, oid FROM t)",
        &[("rowid", Some("INTEGER")), ("oid", Some("INTEGER"))],
    ),
    (
        "SELECT * FROM v",
        &[("Ab", Some("varchar(10)")), ("b+1", None), ("cc", None)],
    ),
    (
        "SELECT ab, \"b+1\", cc FROM v",
        &[("Ab", Some("varchar(10)")), ("b+1", None), ("cc", None)],
    ),
    (
        "SELECT * FROM v2",
        &[("p", Some("varchar(10)")), ("q", Some("INT"))],
    ),
    (
        "SELECT * FROM vv",
        &[("Ab", Some("varchar(10)")), ("b+1", None), ("cc", None)],
    ),
    (
        "SELECT * FROM tv",
        &[("x", Some("TEXT")), ("b", Some("REAL"))],
    ),
    (
        "SELECT * FROM tt, temp.tt AS t2",
        &[("z", Some("num")), ("z", Some("num"))],
    ),
    (
        "SELECT * FROM q",
        &[
            ("a", Some("my type")),
            ("d", Some("a\"b")),
            ("e", Some("varchar ( 10 )")),
            ("g", Some("BLOB")),
        ],
    ),
    ("SELECT * FROM w", &[("k", Some("TEXT")), ("v", None)]),
    (
        "SELECT * FROM g",
        &[("a", Some("INT")), ("b", Some("TEXT"))],
    ),
    (
        "SELECT * FROM (SELECT a, b AS a FROM g)",
        &[("a", Some("INT")), ("a:1", Some("TEXT"))],
    ),
    ("SELECT rowid FROM u", &[("rowid", Some("INTEGER"))]),
    (
        "SELECT (SELECT b FROM t), (SELECT b+0 FROM t), (SELECT 'x' UNION SELECT b FROM t), EXISTS (SELECT b FROM t) FROM t",
        &[
            ("(SELECT b FROM t)", Some("INT")),
            ("(SELECT b+0 FROM t)", None),
            ("(SELECT 'x' UNION SELECT b FROM t)", Some("INT")),
            ("EXISTS (SELECT b FROM t)", None),
        ],
    ),
    (
        "SELECT * FROM (SELECT b FROM t UNION SELECT x FROM u)",
        &[("b", Some("TEXT"))],
    ),
    (
        "SELECT b FROM t UNION SELECT x FROM u",
        &[("b", Some("INT"))],
    ),
    (
        "SELECT x FROM (SELECT b AS x FROM t UNION ALL SELECT 2.5)",
        &[("x", None)],
    ),
    (
        "WITH w AS (SELECT ab, c FROM t) SELECT * FROM w",
        &[("ab", Some("varchar(10)")), ("c", None)],
    ),
    (
        "WITH w(p,q) AS (SELECT ab, c FROM t) SELECT * FROM w",
        &[("p", Some("varchar(10)")), ("q", None)],
    ),
    (
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<2) SELECT * FROM c",
        &[("x", None)],
    ),
    (
        "SELECT * FROM t JOIN u USING (b)",
        &[
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
            ("x", Some("TEXT")),
        ],
    ),
    (
        "SELECT * FROM n NATURAL JOIN t",
        &[
            ("a", None),
            ("b", None),
            ("Ab", Some("varchar(10)")),
            ("c", None),
            ("id", Some("INTEGER")),
        ],
    ),
    (
        "SELECT u.*, t.ab FROM t, u",
        &[
            ("x", Some("TEXT")),
            ("b", Some("REAL")),
            ("Ab", Some("varchar(10)")),
        ],
    ),
    (
        "SELECT * FROM (SELECT * FROM t) JOIN n USING (b)",
        &[
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
            ("a", None),
        ],
    ),
    (
        "SELECT   ab  ,  b   +   1, 1, 'x', NULL, x'00' FROM t",
        &[
            ("Ab", Some("varchar(10)")),
            ("b   +   1", None),
            ("1", None),
            ("'x'", None),
            ("NULL", None),
            ("x'00'", None),
        ],
    ),
    (
        "SELECT CAST(b AS TEXT), max(b), count(*) AS n FROM t",
        &[("CAST(b AS TEXT)", None), ("max(b)", None), ("n", None)],
    ),
    (
        "SELECT * FROM (VALUES (1, 2))",
        &[("column1", None), ("column2", None)],
    ),
    ("VALUES (1, 2)", &[("column1", None), ("column2", None)]),
    (
        "INSERT INTO t(ab) VALUES (1) RETURNING ab, rowid, b+1, *",
        &[
            ("Ab", Some("varchar(10)")),
            ("id", Some("INTEGER")),
            ("b+1", None),
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
        ],
    ),
    (
        "UPDATE t SET b = 2 WHERE id = 1 RETURNING *, oid",
        &[
            ("Ab", Some("varchar(10)")),
            ("b", Some("INT")),
            ("c", None),
            ("id", Some("INTEGER")),
            ("id", Some("INTEGER")),
        ],
    ),
    (
        "DELETE FROM w RETURNING k, v*2",
        &[("k", Some("TEXT")), ("v*2", None)],
    ),
    (
        "PRAGMA table_info(t)",
        &[
            ("cid", None),
            ("name", None),
            ("type", None),
            ("notnull", None),
            ("dflt_value", None),
            ("pk", None),
        ],
    ),
    ("PRAGMA user_version", &[("user_version", None)]),
    (
        "SELECT * FROM pragma_table_info('t')",
        &[
            ("cid", None),
            ("name", None),
            ("type", None),
            ("notnull", None),
            ("dflt_value", None),
            ("pk", None),
        ],
    ),
    (
        "SELECT * FROM sqlite_schema",
        &[
            ("type", Some("TEXT")),
            ("name", Some("TEXT")),
            ("tbl_name", Some("TEXT")),
            ("rootpage", Some("INT")),
            ("sql", Some("TEXT")),
        ],
    ),
];

#[cfg(all(
    feature = "fts5",
    feature = "rtree",
    feature = "json",
    feature = "attach",
    feature = "window",
    feature = "explain"
))]
const MAX_SETUP: &str = "CREATE TABLE t(a INT);\nINSERT INTO t VALUES (1);\nCREATE VIRTUAL TABLE f USING fts5(x, y);\nINSERT INTO f VALUES ('a','b');\nCREATE VIRTUAL TABLE r USING rtree(id, a, b);\nINSERT INTO r VALUES (1,1,2);\nATTACH ':memory:' AS aux;\nCREATE TABLE aux.m(m INT, n);\nINSERT INTO aux.m VALUES (1,2);\nCREATE VIEW aux.mv AS SELECT n AS nn, m FROM m;\nCREATE VIEW vj AS SELECT * FROM json_each('[1,2]');\nCREATE VIEW vk AS SELECT key AS k, value, j.type FROM json_each('[1]') AS j;\nCREATE VIEW va AS SELECT a AS x FROM t";

#[cfg(all(
    feature = "fts5",
    feature = "rtree",
    feature = "json",
    feature = "attach",
    feature = "window",
    feature = "explain"
))]
const MAX: Expect = &[
    (
        "SELECT *, f, rank, rowid FROM f",
        &[
            ("x", None),
            ("y", None),
            ("f", Some("")),
            ("rank", Some("")),
            ("rowid", Some("INTEGER")),
        ],
    ),
    (
        "SELECT * FROM r",
        &[
            ("id", Some("INT")),
            ("a", Some("REAL")),
            ("b", Some("REAL")),
        ],
    ),
    (
        "SELECT * FROM json_each('[1]')",
        &[
            ("key", None),
            ("value", None),
            ("type", None),
            ("atom", None),
            ("id", None),
            ("parent", None),
            ("fullkey", None),
            ("path", None),
        ],
    ),
    (
        "SELECT * FROM m, aux.m AS m2",
        &[
            ("m", Some("INT")),
            ("n", None),
            ("m", Some("INT")),
            ("n", None),
        ],
    ),
    ("SELECT * FROM mv", &[("nn", None), ("m", Some("INT"))]),
    (
        "SELECT row_number() OVER (), a FROM t",
        &[("row_number() OVER ()", None), ("a", Some("INT"))],
    ),
    (
        "EXPLAIN QUERY PLAN SELECT * FROM t",
        &[
            ("id", None),
            ("parent", None),
            ("notused", None),
            ("detail", None),
        ],
    ),
    (
        "SELECT * FROM vj",
        &[
            ("key", None),
            ("value", None),
            ("type", None),
            ("atom", None),
            ("id", None),
            ("parent", None),
            ("fullkey", None),
            ("path", None),
        ],
    ),
    (
        "SELECT * FROM vk",
        &[("k", None), ("value", None), ("type", None)],
    ),
    (
        "SELECT * FROM (WITH va AS (SELECT a AS cb FROM t) SELECT * FROM va)",
        &[("cb", Some("INT"))],
    ),
    (
        "WITH va AS (SELECT a AS cb FROM t) SELECT * FROM (SELECT * FROM va)",
        &[("cb", Some("INT"))],
    ),
    ("SELECT * FROM (SELECT * FROM va)", &[("x", Some("INT"))]),
];

fn open() -> Connection<MemStorage> {
    block_on(Connection::open(MemStorage::new(), Config::default())).expect("open")
}

fn exec(db: &mut Connection<MemStorage>, setup: &str) {
    for sql in setup.split(";\n") {
        let mut st = block_on(db.prepare(sql)).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        while let Step::Row = block_on(st.step()).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {}
    }
}

fn utf8(b: Option<&[u8]>) -> Option<String> {
    b.map(|b| String::from_utf8(b.to_vec()).expect("utf-8"))
}

/// Every query's names and declared types, before its first step and
/// after its last.
fn check(setup: &str, cases: Expect) {
    let mut db = open();
    exec(&mut db, setup);
    let mut bad = Vec::new();
    for (sql, want) in cases {
        let mut st = block_on(db.prepare(sql)).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let got = |st: &hipp::Statement<'_, MemStorage>| -> Vec<(Option<String>, Option<String>)> {
            (0..st.column_count())
                .map(|i| (utf8(st.column_name(i)), utf8(st.column_decltype(i))))
                .collect()
        };
        let want: Vec<(Option<String>, Option<String>)> = want
            .iter()
            .map(|(n, d)| (Some((*n).to_string()), d.map(str::to_string)))
            .collect();
        let before = got(&st);
        while let Step::Row = block_on(st.step()).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {}
        let after = got(&st);
        if before != want || after != want {
            bad.push(format!("{sql}\n  want {want:?}\n  got  {before:?}"));
        }
        let w = st.column_count();
        assert_eq!(st.column_name(w), None, "{sql}: past the last column");
        assert_eq!(st.column_decltype(w), None, "{sql}: past the last column");
    }
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        cases.len(),
        bad.join("\n")
    );
}

#[test]
fn names_and_types_match_the_pin() {
    check(CORE_SETUP, CORE);
}

#[cfg(all(
    feature = "fts5",
    feature = "rtree",
    feature = "json",
    feature = "attach",
    feature = "window",
    feature = "explain"
))]
#[test]
fn names_and_types_match_the_pin_across_leaves() {
    check(MAX_SETUP, MAX);
}

/// A statement without result columns names none.
#[test]
fn no_columns_no_names() {
    let mut db = open();
    let mut st = block_on(db.prepare("CREATE TABLE t(a INT)")).expect("prepare");
    assert_eq!(st.column_count(), 0);
    assert_eq!(st.column_name(0), None);
    assert_eq!(st.column_decltype(0), None);
    block_on(st.step()).expect("step");
    drop(st);
    let st = block_on(db.prepare("INSERT INTO t VALUES (1)")).expect("prepare");
    assert_eq!(st.column_name(0), None);
}

/// A parameterised statement names its columns before and after it
/// is bound and stepped (regression: a statement whose planning waits
/// for its bindings has no columns until its first step, and must not
/// cache that).
#[cfg(feature = "params")]
#[test]
fn parameterised_statement_names_after_binding() {
    let mut db = open();
    exec(
        &mut db,
        "CREATE TABLE t(a INT, b TEXT);\nINSERT INTO t VALUES (1, 'x')",
    );
    let mut st = block_on(db.prepare("SELECT b AS bee, a, ? FROM t WHERE a = ?")).expect("prepare");
    st.bind_i64(2, 1).expect("bind");
    let mut seen = 0;
    while let Step::Row = block_on(st.step()).expect("step") {
        seen += 1;
        assert_eq!(st.column_name(0), Some(&b"bee"[..]));
        assert_eq!(st.column_decltype(0), Some(&b"TEXT"[..]));
        assert_eq!(st.column_name(1), Some(&b"a"[..]));
        assert_eq!(st.column_decltype(1), Some(&b"INT"[..]));
        assert_eq!(st.column_name(2), Some(&b"?"[..]));
        assert_eq!(st.column_decltype(2), None);
    }
    assert_eq!(seen, 1);
}

/// The names agree with the pinned shell's `.headers on` line (list
/// mode) for every query of the corpus that returns a row there.
#[test]
fn names_match_the_pin_shell() {
    if !common::oracle().exists() || !common::oracle_is_pinned() {
        eprintln!("skipped: the pinned oracle is not available");
        return;
    }
    let path = common::temp_db("colnames-v17");
    let mut setup = String::new();
    for s in CORE_SETUP.split(";\n") {
        setup.push_str(s);
        setup.push_str(";\n");
    }
    let mut db = open();
    exec(&mut db, CORE_SETUP);
    for (sql, _) in CORE {
        // (The writes run on a fresh copy each time: the pin's shell
        // opens the file afresh.)
        let _ = std::fs::remove_file(&path);
        // (`-header`: the shell's one-shot SQL argument takes no
        // dot-commands.)
        let out = std::process::Command::new(common::oracle())
            .arg("-header")
            .arg(&path)
            .arg(format!("{setup}{sql};"))
            .output()
            .expect("oracle runs");
        assert!(
            out.status.success(),
            "{sql}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = String::from_utf8_lossy(&out.stdout).to_string();
        let pin = out.lines().next().unwrap_or_default().to_string();
        let st = block_on(db.prepare(sql)).expect("prepare");
        let ours: Vec<String> = (0..st.column_count())
            .map(|i| utf8(st.column_name(i)).unwrap_or_default())
            .collect();
        assert_eq!(ours.join("|"), pin, "{sql}");
    }
}
