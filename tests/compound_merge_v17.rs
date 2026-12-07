//! v0.17 (#58): the pin's compound merge, pulled lazily.
//!
//! Under an ORDER BY, or an operator other than UNION ALL, the pin
//! codes a compound as a merge of co-routines (`multiSelectByMerge`)
//! and stops at the LIMIT, so a row the merge never pulls is never
//! computed: `SELECT b, X FROM t UNION SELECT 9, 9 ORDER BY 1 LIMIT 1`
//! over an index on `b` answers although `X` fails on a later row. A
//! failing pull ends the statement after the rows before it. A chain
//! of more than three cores joined by one UNION / UNION ALL is split in
//! the middle (`SQLITE_BalancedMerge`), which EXPLAIN QUERY PLAN shows.
//!
//! The expected answers are the pin's: the merge semantics read from
//! select.c at `version-3.54.1`, the rows checked against Python's
//! sqlite3 3.53.1 and, step by step (rows before an error), libsqlite3
//! 3.45.1. With the pin as `HIPP_ORACLE` they are compared with it too.
#![cfg(feature = "sql")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

const SCHEMA: &[&str] = &[
    "CREATE TABLE t(a, b)",
    "CREATE INDEX tb ON t(b)",
    "INSERT INTO t VALUES(1,1),(2,2),(3,3),(4,4)",
];

/// Fails for `b = 3` only (`abs` of the smallest integer).
const X: &str = "abs(-9223372036854775805 - b)";

/// A statement's rows in list rendering, then `ERR` if a step failed.
async fn run(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut st = match db.prepare(sql).await {
        Ok(s) => s,
        Err(_) => return vec!["ERR".into()],
    };
    loop {
        match st.step().await {
            Ok(Step::Row) => {
                let mut r = String::new();
                for i in 0..st.column_count() {
                    if i > 0 {
                        r.push('|');
                    }
                    match st.column_value(i) {
                        Some(Value::Integer(v)) => r.push_str(&v.to_string()),
                        Some(Value::Text(b)) => r.push_str(core::str::from_utf8(b).expect("utf8")),
                        Some(Value::Null) | None => {}
                        Some(v) => r.push_str(&format!("{v:?}")),
                    }
                }
                out.push(r);
            }
            Ok(_) => break,
            Err(_) => {
                out.push("ERR".into());
                break;
            }
        }
    }
    out
}

async fn seeded() -> Connection<MemStorage> {
    // The frozen `vm` (ADR 0005 / 0007) keeps its eager compounds, so
    // these cases run on the executor, which carries the merge.
    #[cfg(feature = "vm")]
    let cfg = Config::default().vm_off(true);
    #[cfg(not(feature = "vm"))]
    let cfg = Config::default();
    let mut db = Connection::open(MemStorage::new(), cfg)
        .await
        .expect("open");
    for s in SCHEMA {
        let mut st = db.prepare(s).await.expect(s);
        while st.step().await.expect(s) == Step::Row {}
    }
    db
}

fn check(cases: &[(String, &[&str])]) {
    block_on(async {
        let mut db = seeded().await;
        let mut bad = Vec::new();
        for (q, want) in cases {
            let got = run(&mut db, q).await;
            if got != *want {
                bad.push(format!("{q}\n  want {want:?}\n  got  {got:?}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    });
}

/// The merge stops where the pin's does (the cores' order comes from
/// the index on `b`: `expr_index`'s merge-key planning).
#[cfg(feature = "expr_index")]
fn lazy_cases() -> Vec<(String, &'static [&'static str])> {
    const R1: &str = "1|9223372036854775806";
    vec![
        // The issue's shape: UNION, LIMIT 1 (the sides get LIMIT 1,
        // `unionWithLimitOne`).
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 LIMIT 1"),
            &[R1],
        ),
        (
            format!("SELECT b, {X} FROM t UNION ALL SELECT 9,9 ORDER BY 1 LIMIT 1"),
            &[R1],
        ),
        (
            format!("SELECT 0,0 UNION SELECT b, {X} FROM t ORDER BY 1 LIMIT 2"),
            &["0|0", R1],
        ),
        (
            format!("SELECT b, {X} FROM t EXCEPT SELECT 9,9 ORDER BY 1 LIMIT 1"),
            &[R1],
        ),
        // INTERSECT stops at B's end without reading A further.
        (
            format!(
                "SELECT b, {X} FROM t INTERSECT SELECT 1,-9223372036854775806 ORDER BY 1 LIMIT 1"
            ),
            &[],
        ),
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 UNION SELECT 8,8 ORDER BY 1 LIMIT 1"),
            &[R1],
        ),
        // No ORDER BY: the invented `ORDER BY 1` merge.
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 EXCEPT SELECT 8,8 LIMIT 1"),
            &[R1],
        ),
        // Rows before the failing pull, then the error: the second
        // row's block needs the row of b = 3.
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 LIMIT 2"),
            &[R1, "ERR"],
        ),
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 LIMIT 3"),
            &[R1, "ERR"],
        ),
        // Where the pin's merge reaches the row, it fails too.
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 DESC LIMIT 1"),
            &["ERR"],
        ),
        (
            format!("SELECT b FROM t UNION SELECT {X} FROM t ORDER BY 1 LIMIT 1"),
            &["ERR"],
        ),
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 LIMIT 1 OFFSET 1"),
            &["ERR"],
        ),
        // A COLLATE in the ORDER BY: the pin sorts the whole compound
        // as a subquery (`convertCompoundSelectToSubquery`).
        (
            format!("SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1 COLLATE BINARY LIMIT 1"),
            &["ERR"],
        ),
        // Subqueries: a scalar one, and a FROM subquery bounded by its
        // reader's LIMIT.
        (
            format!(
                "SELECT (SELECT y FROM (SELECT b, {X} y FROM t UNION SELECT 9,9 ORDER BY 1 LIMIT 1))"
            ),
            &["9223372036854775806"],
        ),
        (
            format!("SELECT * FROM (SELECT b, {X} FROM t UNION SELECT 9,9 ORDER BY 1) LIMIT 1"),
            &[R1],
        ),
    ]
}

#[cfg(feature = "expr_index")]
#[test]
fn merge_stops_where_the_pin_does() {
    check(&lazy_cases());
}

/// Answers that do not depend on laziness, in every `sql` profile.
#[test]
fn merge_answers() {
    check(&[
        ("SELECT b FROM t UNION SELECT 2 EXCEPT SELECT 4 ORDER BY 1 DESC LIMIT 2".into(), &["3", "2"]),
        ("SELECT 5 UNION SELECT 3 UNION SELECT 1 UNION SELECT 4 UNION SELECT 3 ORDER BY 1 LIMIT 3".into(), &["1", "3", "4"]),
        ("SELECT b FROM t INTERSECT SELECT 3 UNION ALL SELECT 1 ORDER BY 1 LIMIT 5".into(), &["1", "3"]),
        ("SELECT b FROM t UNION ALL SELECT b FROM t ORDER BY 1 LIMIT 3 OFFSET 2".into(), &["2", "2", "3"]),
    ]);
}

/// `SQLITE_BalancedMerge` in EXPLAIN QUERY PLAN.
#[cfg(feature = "explain")]
#[test]
fn balanced_merge_plans() {
    let q = "EXPLAIN QUERY PLAN SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 UNION SELECT 5 ORDER BY 1";
    let want = [
        "MERGE (UNION)",
        "LEFT",
        "MERGE (UNION)",
        "LEFT",
        "SCAN CONSTANT ROW",
        "RIGHT",
        "SCAN CONSTANT ROW",
        "RIGHT",
        "MERGE (UNION)",
        "LEFT",
        "MERGE (UNION)",
        "LEFT",
        "SCAN CONSTANT ROW",
        "RIGHT",
        "SCAN CONSTANT ROW",
        "RIGHT",
        "SCAN CONSTANT ROW",
    ];
    block_on(async {
        let mut db = seeded().await;
        let mut st = db.prepare(q).await.expect("prepare");
        let mut got = Vec::new();
        while st.step().await.expect("step") == Step::Row {
            got.push(
                String::from_utf8(st.column_bytes(3).expect("detail").to_vec()).expect("utf8"),
            );
        }
        assert_eq!(got, want);
    });
}

/// The same answers from the pin itself, when it is the oracle.
#[cfg(feature = "expr_index")]
#[test]
fn merge_matches_the_live_pin() {
    if !common::oracle().exists() || !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the 3.54.1 pin");
        return;
    }
    let path = common::temp_db("v17-merge");
    common::cli(&path, &(SCHEMA.join(";\n") + ";"));
    for (q, want) in lazy_cases() {
        let out = std::process::Command::new(common::oracle())
            .arg(&path)
            .arg(&q)
            .output()
            .expect("oracle runs");
        let mut got: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        if !out.stderr.is_empty() {
            got.push("ERR".into());
        }
        assert_eq!(got, want, "{q}");
    }
}
