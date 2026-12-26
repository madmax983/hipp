//! v0.17 (`sql`): `x [NOT] IN (SELECT ...)` over many outer rows, whose
//! hoisted set is sorted once and searched by each row after the first.
//! Every query runs over a table long enough that most rows take the
//! search, and its answers are the pin's.
#![cfg(feature = "sql")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

const SCHEMA: &[&str] = &[
    "CREATE TABLE t(id INTEGER PRIMARY KEY, i INTEGER, s TEXT, n)",
    "INSERT INTO t VALUES (1, 1, '1', 1), (2, 2, 'a', '1'), (3, NULL, NULL, NULL), \
     (4, 9007199254740993, 'A', 1.0), (5, 5, 'a ', x'61'), (6, 0, '', 'a')",
    "CREATE TABLE u(i INTEGER, s TEXT, c TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM, n)",
    "INSERT INTO u VALUES (5, '1', 'A', 'a', 1), (1, 'b', 'B', '', '1'), (1, 'a', 'x', 'q', x'61')",
    "CREATE TABLE e(x)",
    "CREATE TABLE z(x)",
    "INSERT INTO z VALUES (2), (NULL), (1)",
];

/// `(query, the pin's rows)`; NULL prints as an empty string.
const CASES: &[(&str, &[&str])] = &[
    // Each side's affinity converts both.
    (
        "SELECT id, i IN (SELECT i FROM u) FROM t ORDER BY id",
        &["1|1", "2|0", "3|", "4|0", "5|1", "6|0"],
    ),
    (
        "SELECT id, s IN (SELECT n FROM u) FROM t ORDER BY id",
        &["1|1", "2|0", "3|", "4|0", "5|0", "6|0"],
    ),
    (
        "SELECT id, +s IN (SELECT i FROM u) FROM t ORDER BY id",
        &["1|1", "2|0", "3|", "4|0", "5|0", "6|0"],
    ),
    (
        "SELECT id, n IN (SELECT n FROM u) FROM t ORDER BY id",
        &["1|1", "2|1", "3|", "4|1", "5|1", "6|0"],
    ),
    (
        "SELECT id, i IN (SELECT 9007199254740992.0 UNION ALL SELECT 5.0) FROM t ORDER BY id",
        &["1|0", "2|0", "3|", "4|0", "5|1", "6|0"],
    ),
    // The left operand's collation, else the set's.
    (
        "SELECT id FROM t WHERE s IN (SELECT c FROM u) ORDER BY id",
        &["4"],
    ),
    (
        "SELECT id FROM t WHERE s COLLATE NOCASE IN (SELECT c FROM u) ORDER BY id",
        &["2", "4"],
    ),
    (
        "SELECT id FROM t WHERE s || '' IN (SELECT c FROM u) ORDER BY id",
        &["2", "4"],
    ),
    (
        "SELECT id FROM t WHERE s || '' IN (SELECT r FROM u) ORDER BY id",
        &["2", "5", "6"],
    ),
    // A NULL in the set, and an empty set.
    (
        "SELECT id, i NOT IN (SELECT x FROM z) FROM t ORDER BY id",
        &["1|0", "2|0", "3|", "4|", "5|", "6|"],
    ),
    (
        "SELECT id, i IN (SELECT x FROM e), i NOT IN (SELECT x FROM e) FROM t ORDER BY id",
        &["1|0|1", "2|0|1", "3|0|1", "4|0|1", "5|0|1", "6|0|1"],
    ),
    // A row value, and a set that depends on the row, are read through.
    (
        "SELECT id FROM t WHERE (i, s) IN (SELECT i - 4, s FROM u) ORDER BY id",
        &["1"],
    ),
    (
        "SELECT id FROM t WHERE i IN (SELECT u.i - 4 FROM u WHERE u.s = t.s) ORDER BY id",
        &["1"],
    ),
    // A copy of the term for an equal column compares its own way.
    (
        "SELECT id FROM t WHERE i = n AND n IN (SELECT i FROM u) ORDER BY id",
        &["1"],
    ),
    // A write whose set reads the written table keeps the values of
    // before it; RETURNING sees them after it.
    (
        "UPDATE t SET i = 50 WHERE i IN (SELECT i FROM t WHERE id < 3) RETURNING id, 50 IN (SELECT i FROM u)",
        &["1|0", "2|0"],
    ),
    (
        "DELETE FROM t WHERE id NOT IN (SELECT id FROM t WHERE id > 2) RETURNING id",
        &["1", "2"],
    ),
];

async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut st = db.prepare(sql).await.expect(sql);
    let mut out = Vec::new();
    while st.step().await.expect(sql) == Step::Row {
        let row: Vec<String> = (0..st.column_count())
            .map(|i| match st.column_value(i) {
                Some(Value::Integer(v)) => v.to_string(),
                Some(Value::Null) | None => String::new(),
                Some(v) => panic!("{sql}: unexpected {v:?}"),
            })
            .collect();
        out.push(row.join("|"));
    }
    out
}

#[test]
fn members_are_the_pins() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in SCHEMA {
            rows(&mut db, s).await;
        }
        for (sql, want) in CASES {
            assert_eq!(rows(&mut db, sql).await, *want, "{sql}");
        }
    });
}

#[test]
fn the_pin_agrees() {
    if !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the 3.54.1 pin");
        return;
    }
    let db = common::temp_db("in_set");
    common::cli(&db, &format!("{};", SCHEMA.join(";")));
    for (sql, want) in CASES {
        let out = common::cli(&db, sql);
        assert_eq!(out.lines().collect::<Vec<_>>(), *want, "{sql}");
    }
}
