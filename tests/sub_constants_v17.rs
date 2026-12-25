//! v0.17 (`planner`): a constant column of a FROM subquery the pin
//! merges, compared with a column of one it keeps. The pin merges first,
//! so the constant goes into each UNION ALL arm with the term and
//! compares with that arm's affinity.
#![cfg(feature = "planner")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

const SCHEMA: &[&str] = &[
    "CREATE TABLE a(x INTEGER, y TEXT)",
    "INSERT INTO a VALUES (0, '0'), (1, '1.0'), (2, 'a')",
    "CREATE TABLE b(z, w REAL)",
    "INSERT INTO b VALUES (1, 2.0)",
    "CREATE TABLE c(x TEXT COLLATE NOCASE, y)",
    "INSERT INTO c VALUES ('0', 1), ('1', '1'), ('A', NULL)",
    "CREATE TABLE d(x BLOB, y NUMERIC)",
    "INSERT INTO d VALUES ('1', 1), (2, '2')",
];

/// `(query, the pin's rows, sorted)`.
const CASES: &[(&str, &[&str])] = &[
    // A merged subquery's constant column is pushed into each arm.
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT 1 x FROM b) s2 ON s2.x <= s1.x",
        &["1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT 1 x FROM b) s2 WHERE s2.x <= s1.x",
        &["1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT 1 x FROM b) s2 JOIN (SELECT x FROM a UNION ALL SELECT x FROM c) s1 ON s2.x <= s1.x",
        &["1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT x FROM (SELECT abs(-1) x FROM b)) s2 ON s2.x <= s1.x",
        &["1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT CAST(1 AS TEXT) x FROM b) s2 ON s2.x <= s1.x",
        &["1", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT 'a' COLLATE NOCASE x FROM b) s2 ON s2.x = s1.x",
        &["A"],
    ),
    (
        "SELECT s2.x, s1.x FROM (SELECT 1 x FROM b) s2 LEFT JOIN (SELECT x FROM a UNION ALL SELECT x FROM c) s1 ON s2.x < s1.x",
        &["1|2", "1|A"],
    ),
    // One that is no constant, or whose subquery keeps its rows apart, is not.
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT z + 0 x FROM b) s2 ON s2.x <= s1.x",
        &["0", "1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 JOIN (SELECT 1 x FROM b LIMIT 1) s2 ON s2.x <= s1.x",
        &["0", "1", "1", "2", "A"],
    ),
    (
        "SELECT s1.x, s2.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 LEFT JOIN (SELECT 1 x FROM b) s2 ON s2.x <= s1.x",
        &["0|", "0|1", "1|1", "1|1", "2|1", "A|1"],
    ),
    // An outer join the WHERE makes inner.
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 LEFT JOIN (SELECT 1 x FROM b) s2 WHERE s1.x > s2.x",
        &["2", "A"],
    ),
    (
        "SELECT s1.x FROM (SELECT x FROM a UNION ALL SELECT x FROM c) s1 RIGHT JOIN (SELECT 1 x FROM b) s2 WHERE s1.x > s2.x",
        &["2", "A"],
    ),
    (
        "SELECT s1.y FROM (SELECT '1' x FROM b) s2 LEFT JOIN a ON 1 FULL JOIN (SELECT x y FROM d UNION SELECT y FROM d) s1 ON s1.y <= s2.x WHERE a.x >= 0",
        &["1", "1", "1", "1", "1", "1", "2", "2", "2"],
    ),
    // The constant takes part in constant propagation.
    (
        "SELECT s1.y FROM (SELECT y FROM d UNION ALL SELECT x FROM c) s1 JOIN (SELECT '1' x, 1 y FROM b) s2 WHERE s2.x = s1.y AND s2.y < s1.y",
        &["1"],
    ),
    (
        "SELECT s1.y FROM (SELECT y FROM d UNION ALL SELECT x FROM c) s1 JOIN (SELECT '1' x, 1 y FROM b) s2 WHERE s2.x = s1.y AND 1 < s1.y",
        &["1"],
    ),
    // A merged expression is no column that a term fixes to a constant.
    (
        "SELECT s1.y FROM (SELECT y FROM a UNION ALL SELECT x FROM d) s1 JOIN (SELECT z + 0 x FROM b) s2 WHERE s2.x = 1 AND s1.y > s2.x",
        &["0", "1", "1.0", "2", "a"],
    ),
    (
        "SELECT s1.y FROM (SELECT y FROM a UNION ALL SELECT x FROM d) s1 JOIN (SELECT z x FROM b) s2 WHERE s2.x = 1 AND s1.y > s2.x",
        &["0", "1", "1.0", "2", "a"],
    ),
    // `x BETWEEN y AND z` rejects a NULL row through both its bounds.
    (
        "SELECT s1.y FROM (SELECT y FROM d UNION ALL SELECT x FROM c) s1 LEFT JOIN (SELECT 1.0 x, '1' y FROM b) s2 ON s2.y <> s1.y WHERE s1.y BETWEEN s2.x AND s2.x",
        &[],
    ),
    (
        "SELECT s1.y FROM (SELECT y FROM d UNION ALL SELECT x FROM c) s1 LEFT JOIN (SELECT 1.0 x, '1' y FROM b) s2 ON s2.y <> s1.y WHERE s1.y BETWEEN s2.x AND 5",
        &["1", "2"],
    ),
];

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

#[test]
fn merged_constants_compare_in_each_arm() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in SCHEMA {
            rows(&mut db, s).await;
        }
        let mut bad = Vec::new();
        for (sql, want) in CASES {
            let got = rows(&mut db, sql).await;
            if got != *want {
                bad.push(format!("{sql}\n  hipp {got:?}\n  pin  {want:?}"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    });
}

#[test]
fn the_pin_agrees() {
    if !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the 3.54.1 pin");
        return;
    }
    let db = common::temp_db("sub_constants");
    common::cli(&db, &format!("{};", SCHEMA.join(";")));
    for (sql, want) in CASES {
        let out = common::cli(&db, sql);
        let mut got: Vec<&str> = out.lines().collect();
        got.sort_unstable();
        assert_eq!(got, *want, "{sql}");
    }
}
