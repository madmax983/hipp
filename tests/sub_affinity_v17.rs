//! v0.17 (#89): the comparison affinity of a FROM subquery's column.
//!
//! A computed column (`count(*)`, `a + 0`, a literal) of a FROM
//! subquery, view or CTE has no affinity (the pin's `SQLITE_AFF_NONE`),
//! so a comparison with a TEXT column is a TEXT one, as the bare
//! expression's is. hipp took it for a typeless table column (BLOB),
//! which converts nothing, and returned the wrong rows.
//!
//! The rows below are SQLite 3.54.1's (its library, through apsw), the
//! same with and without the indexes. With the pin as `HIPP_ORACLE`
//! they are compared with it too.
#![cfg(feature = "sql")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

/// The tables, and a view with computed columns.
const SCHEMA: &[&str] = &[
    "CREATE TABLE t(a, i INTEGER, x TEXT)",
    "INSERT INTO t VALUES (1, 1, '1'), (2, 2, '2')",
    "CREATE TABLE w(f TEXT, g, h INTEGER)",
    "INSERT INTO w VALUES ('2', '2', 2), ('x', 1, 1)",
    "CREATE TABLE n(k TEXT COLLATE NOCASE)",
    "INSERT INTO n VALUES ('A')",
    "CREATE VIEW v AS SELECT count(*) AS n, a + 0 AS m FROM t GROUP BY x",
];

/// Indexes the comparisons may probe.
const INDEXES: &[&str] = &[
    "CREATE INDEX wf ON w(f)",
    "CREATE INDEX wg ON w(g)",
    "CREATE INDEX tx ON t(x)",
];

/// `(query, the pin's rows, sorted)`.
const CASES: &[(&str, &[&str])] = &[
    // The issue's query, and its other operators.
    (
        "SELECT * FROM (SELECT count(*) n FROM t) s, w WHERE s.n = w.f",
        &["2|2|2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE w.f = s.n",
        &["2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE s.n IS w.f",
        &["2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE s.n < w.f",
        &["2|x"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE s.n BETWEEN w.f AND w.f",
        &["2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE s.n IN (w.f, 7)",
        &[],
    ),
    (
        "SELECT s.n, CASE s.n WHEN w.f THEN 'y' ELSE 'n' END FROM (SELECT count(*) n FROM t) s, w",
        &["2|n", "2|y"],
    ),
    // A typeless table column is BLOB, not none: nothing converts.
    (
        "SELECT s.n, w.g FROM (SELECT count(*) n FROM t) s, w WHERE s.n = w.g",
        &[],
    ),
    ("SELECT t.a, w.f FROM t, w WHERE t.a = w.f", &[]),
    (
        "SELECT s.a, w.f FROM (SELECT a FROM t LIMIT 9) s, w WHERE s.a = w.f",
        &[],
    ),
    // IN (SELECT ...), EXISTS and correlated terms.
    (
        "SELECT count(*) FROM (SELECT count(*) n FROM t) s WHERE s.n IN (SELECT f FROM w)",
        &["1"],
    ),
    (
        "SELECT f FROM w WHERE f IN (SELECT n FROM (SELECT count(*) n FROM t))",
        &["2"],
    ),
    (
        "SELECT s.n FROM (SELECT count(*) n FROM t) s WHERE EXISTS (SELECT 1 FROM w WHERE f = s.n)",
        &["2"],
    ),
    (
        "SELECT (SELECT count(*) FROM w WHERE f = s.n) FROM (SELECT count(*) n FROM t) s",
        &["1"],
    ),
    // Views, CTEs, recursion, VALUES and nesting.
    ("SELECT v.m, w.f FROM v, w WHERE v.m = w.f", &["2|2"]),
    (
        "WITH c AS (SELECT count(*) n FROM t) SELECT c.n, w.f FROM c, w WHERE c.n = w.f",
        &["2|2"],
    ),
    (
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 3) SELECT c.n, w.f FROM c, w WHERE c.n = w.f",
        &["2|2"],
    ),
    (
        "SELECT s.column1, w.f FROM (VALUES (2), (3)) s, w WHERE s.column1 = w.f",
        &["2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT n FROM (SELECT count(*) n FROM t)) s, w WHERE s.n = w.f",
        &["2|2"],
    ),
    // Compounds: none when no arm has one, else the arms' own.
    (
        "SELECT s.n, w.f FROM (SELECT 2 n UNION ALL SELECT a + 1 FROM t) s, w WHERE s.n = w.f",
        &["2|2", "2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT 2 n UNION ALL SELECT a FROM t) s, w WHERE s.n = w.f",
        &[],
    ),
    (
        "SELECT s.n, w.g FROM (SELECT 2 n UNION SELECT i FROM t) s, w WHERE s.n = w.g",
        &["1|1", "2|2"],
    ),
    // Outer joins; a CAST keeps its affinity through a merged LEFT JOIN.
    (
        "SELECT w.f, s.n FROM w LEFT JOIN (SELECT count(*) n FROM t) s ON s.n = w.f",
        &["2|2", "x|"],
    ),
    (
        "SELECT w.f, s.n FROM w LEFT JOIN (SELECT a + 0 n FROM t) s ON s.n = w.f",
        &["2|2", "x|"],
    ),
    (
        "SELECT w.f, s.n FROM w LEFT JOIN (SELECT CAST(x AS INTEGER) n FROM t) s ON s.n = w.g",
        &["2|2", "x|1"],
    ),
    (
        "SELECT w.f, s.n FROM w LEFT JOIN (SELECT CAST(a AS TEXT) n FROM t) s ON s.n = w.h",
        &["2|2", "x|1"],
    ),
    (
        "SELECT w.f, s.n FROM w LEFT JOIN (SELECT (SELECT x FROM t LIMIT 1) n FROM t) s ON s.n = 1",
        &["2|1", "2|1", "x|1", "x|1"],
    ),
    // Constant propagation and OR terms.
    (
        "SELECT s.n, w.f FROM (SELECT count(*) n FROM t) s, w WHERE s.n = 2 AND s.n = w.f",
        &["2|2"],
    ),
    (
        "SELECT s.n, w.f FROM (SELECT a + 0 n, i m FROM t) s, w WHERE w.f = s.n OR w.f = s.m",
        &["2|2"],
    ),
    // A literal has no affinity either: no conversion.
    (
        "SELECT typeof(n), n = '2' FROM (SELECT count(*) n FROM t)",
        &["integer|0"],
    ),
];

/// `(query, the pin's rows, sorted)`.
#[cfg(feature = "json")]
const JSON_CASES: &[(&str, &[&str])] = &[
    // A `json_each` column is a table column: BINARY and typeless (BLOB),
    // but for the hidden `json` and `root` (NUMERIC).
    (
        r#"SELECT j.value, w.f FROM json_each('[2,"2"]') j, w WHERE j.value = w.f"#,
        &["2|2"],
    ),
    (
        r#"SELECT j.value, w.g FROM json_each('[1,"2"]') j, w WHERE j.value = w.g"#,
        &["1|1", "2|2"],
    ),
    (
        r#"SELECT s.n, w.f FROM (SELECT value n FROM json_each('[2,"2"]')) s, w WHERE s.n = w.f"#,
        &["2|2"],
    ),
    (
        r#"SELECT typeof(j.value) FROM json_each('[2,"2"]') j, w WHERE w.f = j.value OR w.f = j.atom"#,
        &["text"],
    ),
    (
        r#"SELECT j.value, k.c FROM json_each('["a","A"]') j, (SELECT 'A' COLLATE NOCASE c LIMIT 1) k WHERE j.value = k.c"#,
        &["A|A"],
    ),
    (
        r#"SELECT j.value, n.k FROM json_each('["a","A"]') j, n WHERE j.value = n.k"#,
        &["A|A"],
    ),
    (
        r#"SELECT j.value, n.k FROM json_each('["a","A"]') j, n WHERE n.k = j.value"#,
        &["A|A", "a|A"],
    ),
    (
        "SELECT json = 5, json = '5', root = '$' FROM json_each('5')",
        &["1|1|1"],
    ),
    (
        "SELECT s.a = 5, s.b = '$' FROM (SELECT json a, root b FROM json_each('5')) s",
        &["1|1"],
    ),
    (
        "SELECT key = '0', value = '5', fullkey = '$[0]' FROM json_each('[5]')",
        &["0|0|1"],
    ),
    (
        r#"SELECT count(*) FROM json_each('[2,"2"]') j WHERE j.key = '1'"#,
        &["0"],
    ),
];

/// Every case of this build.
fn cases() -> Vec<(&'static str, &'static [&'static str])> {
    #[allow(unused_mut)]
    let mut out = CASES.to_vec();
    #[cfg(feature = "json")]
    out.extend_from_slice(JSON_CASES);
    out
}

/// `sql`'s rows in the shell's list rendering, sorted.
async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut q = db.prepare(sql).await.expect(sql);
    let mut out = Vec::new();
    while q.step().await.expect(sql) == Step::Row {
        let mut row = Vec::new();
        for i in 0..q.column_count() {
            row.push(match q.column_value(i) {
                Some(Value::Integer(v)) => v.to_string(),
                Some(Value::Text(b)) => core::str::from_utf8(b).expect("utf8").to_string(),
                Some(Value::Null) | None => String::new(),
                Some(v) => panic!("{sql}: unexpected {v:?}"),
            });
        }
        out.push(row.join("|"));
    }
    out.sort();
    out
}

/// Run every case after `setup`, reporting all the wrong ones.
fn check(setup: &[&str]) {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in setup {
            rows(&mut db, s).await;
        }
        let mut bad = Vec::new();
        for (sql, want) in cases() {
            let got = rows(&mut db, sql).await;
            if got != want {
                bad.push(format!("{sql}\n  hipp {got:?}\n  pin  {want:?}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    });
}

#[test]
fn computed_subquery_columns_have_no_affinity() {
    check(SCHEMA);
}

#[test]
#[cfg(feature = "indexes")]
fn index_probes_convert_as_the_comparison_does() {
    let all: Vec<&str> = SCHEMA.iter().chain(INDEXES).copied().collect();
    check(&all);
}

#[test]
fn the_pin_agrees() {
    if !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the 3.54.1 pin");
        return;
    }
    let db = common::temp_db("sub_affinity");
    common::cli(&db, &format!("{};", SCHEMA.join(";")));
    for (sql, want) in cases() {
        let out = common::cli(&db, sql);
        let mut got: Vec<&str> = out.lines().collect();
        got.sort_unstable();
        assert_eq!(got, want, "{sql}");
    }
}
