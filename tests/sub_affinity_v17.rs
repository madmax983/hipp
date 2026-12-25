//! v0.17 (#89): the comparison affinity and collation (#108) of a FROM
//! subquery's column.
//!
//! A computed column (`count(*)`, `a + 0`, a literal) of a FROM
//! subquery, view or CTE has no affinity (the pin's `SQLITE_AFF_NONE`),
//! so a comparison with a TEXT column is a TEXT one, as the bare
//! expression's is. hipp took it for a typeless table column (BLOB),
//! which converts nothing, and returned the wrong rows.
//!
//! Its collation likewise is the column's, implicit, when the pin
//! substitutes its expression into the reader (#108).
//!
//! A column the reader does keep is fixed by a `col = constant` term to
//! that constant (the pin's `propagateConstants`, #112). The terms of an
//! EXISTS that becomes a join are pushed into its arms (#111).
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
    "CREATE TABLE c(x TEXT COLLATE NOCASE, y TEXT)",
    "INSERT INTO c VALUES ('a', 'a'), ('A', 'A'), ('b', 'B')",
    "CREATE TABLE d(k TEXT COLLATE NOCASE, b TEXT)",
    "INSERT INTO d VALUES ('A', 'A')",
    "CREATE TABLE e(r, s TEXT)",
    "INSERT INTO e VALUES (2.0, '2.0'), (2, '2')",
    "CREATE VIEW cv AS SELECT y || '' AS m FROM c",
    "CREATE VIEW v AS SELECT count(*) AS n, a + 0 AS m FROM t GROUP BY x",
];

/// Indexes the comparisons may probe.
const INDEXES: &[&str] = &[
    "CREATE INDEX wf ON w(f)",
    "CREATE INDEX wg ON w(g)",
    "CREATE INDEX tx ON t(x)",
    "CREATE INDEX dk ON d(k)",
    "CREATE INDEX cx ON c(x)",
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
const COLL_CASES: &[(&str, &[&str])] = &[
    // #108: a merged subquery's expression keeps the column's implicit collation, BINARY for an expression with none.
    (
        "SELECT s.m FROM (SELECT y || '' m FROM c) s, d WHERE s.m = d.k",
        &["A"],
    ),
    (
        "SELECT s.m FROM (SELECT y || '' m FROM c) s, d WHERE d.k = s.m",
        &["A", "a"],
    ),
    ("SELECT s.m FROM cv s, d WHERE s.m = d.k", &["A"]),
    (
        "SELECT d.b, s.m FROM d LEFT JOIN (SELECT y || '' m FROM c) s ON s.m = d.k",
        &["A|A"],
    ),
    (
        "SELECT s.m FROM (SELECT y || '' m FROM c) s, d WHERE s.m <> d.k",
        &["B", "a"],
    ),
    (
        "SELECT s.m FROM (SELECT y || '' m FROM c) s WHERE EXISTS (SELECT 1 FROM d WHERE s.m = d.k)",
        &["A"],
    ),
    // A COLLATE of the subquery's own is implicit to the reader: it loses to a column on the left, wins from the left.
    (
        "SELECT s.m FROM (SELECT y COLLATE NOCASE m FROM c) s, d WHERE d.b = s.m",
        &["A"],
    ),
    (
        "SELECT s.m FROM (SELECT y COLLATE NOCASE m FROM c) s, d WHERE s.m = d.b",
        &["A", "a"],
    ),
    (
        "SELECT s.m FROM (SELECT y COLLATE NOCASE || '' m FROM c) s, d WHERE d.b = s.m",
        &["A"],
    ),
    (
        "SELECT s.m FROM (SELECT x COLLATE BINARY m FROM c) s, d WHERE d.k = s.m",
        &["A", "a"],
    ),
    (
        "SELECT s.m FROM (SELECT x COLLATE BINARY m FROM c) s, d WHERE s.m = d.k",
        &["A"],
    ),
    // A term pushed down into a kept subquery.
    (
        "SELECT a, b FROM (SELECT x a, y || '' b FROM c GROUP BY 1, 2) WHERE a = b",
        &["A|A", "a|a", "b|B"],
    ),
    (
        "SELECT a, b FROM (SELECT DISTINCT x a, y || '' b FROM c) WHERE a = b",
        &["A|A", "a|a", "b|B"],
    ),
    (
        "SELECT a, b FROM (SELECT DISTINCT x a, y || '' b FROM c) WHERE b = a",
        &["A|A", "a|a"],
    ),
    (
        "SELECT a, b FROM (SELECT x a, y || '' b FROM c UNION ALL SELECT x, y FROM c) WHERE a = b",
        &["A|A", "A|A", "a|a", "a|a", "b|B", "b|B"],
    ),
];

/// `(query, the pin's rows, sorted)`.
const FIXED_CASES: &[(&str, &[&str])] = &[
    // #112: `col = constant` stands the constant in for a computed subquery column, so TEXT comparisons read 2, not 2.0.
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n = e.s AND m.n = 2",
        &["2.0|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE 2 = m.n AND m.n <= e.s",
        &["2.0|2", "2.0|2.0"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n IS e.s AND m.n = abs(-2)",
        &["2.0|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n IN (2) AND m.n = e.s",
        &["2.0|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE (m.n = e.s OR m.n = 7) AND m.n = 2",
        &["2.0|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m JOIN e ON m.n = e.s WHERE m.n = 2",
        &["2.0|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n = e.s AND m.n = 2 AND m.n = 2.0",
        &["2.0|2.0"],
    ),
    // Not the right operand of a TEXT column, BETWEEN, `<>`, a longer IN list, nor an outer join's ON.
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE e.s = m.n AND m.n = 2",
        &["2.0|2.0"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n BETWEEN e.s AND e.s AND m.n = 2",
        &["2.0|2.0"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE NOT (m.n <> e.s) AND m.n = 2",
        &["2.0|2.0"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n IN (e.s, 9) AND m.n = 2",
        &[],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m LEFT JOIN e ON m.n = e.s WHERE m.n = 2",
        &["2.0|2.0"],
    ),
    // A constant with an affinity fixes nothing, nor does a term of a typeless table column.
    (
        "SELECT m.n, e.s FROM (SELECT min(r) n FROM e WHERE s = '2.0') m, e WHERE m.n = e.s AND m.n = CAST(2 AS INT)",
        &["2.0|2.0"],
    ),
    (
        "SELECT a.r, e.s FROM e a, e WHERE a.r = e.s AND a.r = 2",
        &[],
    ),
    // A merged subquery has no column left to fix, in its reader or a query nested there.
    (
        "SELECT m.n, e.s FROM (SELECT r + 0 n FROM e) m, e WHERE m.n = e.s AND m.n = 2.0",
        &["2.0|2.0", "2|2"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT r + 0 n FROM e UNION ALL SELECT r * 1 FROM e) m, e WHERE m.n = e.s AND m.n = 2.0",
        &["2.0|2.0", "2.0|2.0", "2|2", "2|2"],
    ),
    (
        "SELECT m.n, (SELECT group_concat(s) FROM e WHERE m.n = 2.0 AND m.n = s) FROM (SELECT r + 0 n FROM e) m",
        &["2.0|2.0", "2|2"],
    ),
    (
        "SELECT m.n, (SELECT group_concat(s) FROM e WHERE m.n = 2.0 AND m.n = s) FROM (SELECT DISTINCT r + 0 n FROM e) m",
        &["2.0|2.0"],
    ),
    (
        "SELECT m.n, e.s FROM (SELECT r + 0 n FROM e UNION SELECT r * 1 FROM e) m, e WHERE m.n = e.s AND m.n = 2.0",
        &["2.0|2.0"],
    ),
];

/// `(query, the pin's rows, sorted)`.
#[cfg(feature = "planner")]
const PLANNER_CASES: &[(&str, &[&str])] = &[
    // #111: a term of an EXISTS that becomes a join is pushed into each arm of a UNION ALL, compared with that arm's affinity.
    (
        "SELECT s.n, s.m FROM (SELECT DISTINCT 7 n, 7 m FROM t UNION ALL SELECT s, s || '' FROM e UNION ALL SELECT s n, i m FROM e, t WHERE i = 2) s WHERE EXISTS (SELECT 1 FROM w WHERE s.m BETWEEN w.rowid AND 2.0 AND s.m <> s.n)",
        &[],
    ),
    (
        "SELECT s.n, s.m FROM (SELECT i n, i m FROM t WHERE i > 1 UNION SELECT 2 n, '2' m) s WHERE EXISTS (SELECT 1 FROM w WHERE s.m = '2' AND s.n = s.m)",
        &[],
    ),
    (
        "SELECT s.n FROM (SELECT DISTINCT 2 n FROM t UNION ALL SELECT x FROM t) s WHERE EXISTS (SELECT 1 FROM w WHERE n = 2 AND g = 1)",
        &["2"],
    ),
    (
        "SELECT s.n FROM (SELECT DISTINCT 2 n FROM t UNION ALL SELECT f FROM w) s WHERE EXISTS (SELECT 1 FROM w WHERE f = s.n)",
        &["2", "x"],
    ),
    // A constant that is no literal is pushed down too.
    (
        "SELECT s.n FROM (SELECT DISTINCT 2 n FROM t UNION ALL SELECT i FROM t) s, w WHERE s.n <> w.f AND w.f = 1 + 1",
        &["1"],
    ),
    // A BLOB or computed column is fixed only as an operand: not beside a TEXT left one.
    (
        "SELECT s.n, s.m FROM (SELECT DISTINCT r + 0 n, s m FROM e UNION ALL SELECT r, s FROM e) s WHERE s.n = 2 AND s.m >= s.n",
        &["2.0|2.0", "2.0|2.0", "2|2", "2|2"],
    ),
    (
        "SELECT s.n, s.m FROM (SELECT DISTINCT r + 0 n, s m FROM e) s WHERE s.n = 2 AND s.n >= s.m",
        &["2|2"],
    ),
    (
        "SELECT s.n, s.m FROM (SELECT DISTINCT r + 0 n, s m FROM e) s WHERE s.n IN (2) AND s.n IN (s.m)",
        &[],
    ),
    // UNION ALL arms of different collations are merged: the first arm's is every arm's, implicitly.
    (
        "SELECT s.k, d.b FROM (SELECT y k FROM c UNION ALL SELECT x FROM c) s, d WHERE s.k = d.k",
        &["A|A", "A|A"],
    ),
    (
        "SELECT s.k, d.b FROM (SELECT y k FROM c UNION ALL SELECT x FROM c) s, d WHERE d.k = s.k",
        &["A|A", "A|A", "a|A", "a|A"],
    ),
    (
        "SELECT s.k, d.b FROM (SELECT x k FROM c UNION ALL SELECT y FROM c) s, d WHERE s.k = d.b",
        &["A|A", "A|A", "a|A", "a|A"],
    ),
    (
        "SELECT s.k, d.b FROM (SELECT x k FROM c UNION ALL SELECT y || '' FROM c) s, d WHERE d.b = s.k",
        &["A|A", "A|A"],
    ),
    (
        "SELECT s.k FROM (SELECT x k FROM c UNION ALL SELECT y FROM c) s WHERE s.k = 'A'",
        &["A", "A", "a", "a"],
    ),
    (
        "SELECT s.k FROM (SELECT * FROM (SELECT x k FROM c) UNION ALL SELECT y FROM c) s WHERE s.k = 'A'",
        &["A", "A", "a", "a"],
    ),
    (
        "SELECT s.k FROM (SELECT x k FROM c UNION ALL SELECT * FROM (SELECT y FROM c)) s WHERE s.k = 'A'",
        &["A", "A", "a", "a"],
    ),
    // A FULL JOIN the WHERE makes an inner one merges its subquery.
    (
        "SELECT s.m, e.s FROM e FULL JOIN (SELECT r + 0 m FROM e) s ON 1 WHERE s.m = 2.0 AND s.m = e.s",
        &["2.0|2.0", "2|2"],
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
    let mut out = [CASES, COLL_CASES, FIXED_CASES].concat();
    #[cfg(feature = "planner")]
    out.extend_from_slice(PLANNER_CASES);
    #[cfg(feature = "json")]
    out.extend_from_slice(JSON_CASES);
    out
}

/// UPDATE ... FROM fixes a subquery's column too (#112).
#[test]
fn update_from_reads_the_fixed_constant() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in SCHEMA {
            rows(&mut db, s).await;
        }
        rows(
            &mut db,
            "UPDATE e SET r = 'hit' FROM (SELECT min(r) n FROM e WHERE s = '2.0') m \
             WHERE m.n = e.s AND m.n = 2",
        )
        .await;
        assert_eq!(
            rows(&mut db, "SELECT r, s FROM e").await,
            ["2.0|2.0", "hit|2"]
        );
    });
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
                Some(Value::Real(v)) => format!("{v:?}"),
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
