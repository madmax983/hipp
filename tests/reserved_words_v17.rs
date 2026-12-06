//! v0.17 (#71): a reserved keyword is never a name.
//!
//! The pin's grammar lets only its fallback keywords (`ABORT`, `KEY`,
//! `REPLACE`, ...), the join keywords and `INDEXED` stand for an
//! identifier. Any other keyword (`FROM`, `WHERE`, `SELECT`, ...) where a
//! column, table, CTE or qualifier name goes is a syntax error at that
//! word. hipp used to take it as a name and fail later with `no such
//! column` (or read a column that has that name). Quoting still makes
//! any word a name.
//!
//! The expected messages were probed on SQLite 3.53.1 (Python's
//! `sqlite3`); `the_oracle_refuses_the_same_statements` re-checks them on
//! the oracle CI runs (the 3.54.1 pin).

#![cfg(all(feature = "sql", feature = "params"))]

mod common;

use hipp::storage::MemError;
use hipp::storage::block_on;
use hipp::{Config, Connection, Error, MemStorage, Step};

const SETUP: &[&str] = &[
    "CREATE TABLE t(id, name, \"from\", \"left\", \"indexed\")",
    "INSERT INTO t VALUES (1, 'a', 2, 3, 4)",
];

/// Run the setup, then `sql`: its rows (as integers), or the error it
/// fails with.
fn run(sql: &str) -> Result<Vec<Vec<Option<i64>>>, Error<MemError>> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in SETUP {
            let mut st = db.prepare(s).await.expect("setup prepares");
            while let Step::Row = st.step().await.expect("setup steps") {}
        }
        let mut st = db.prepare(sql).await?;
        let mut rows = Vec::new();
        while let Step::Row = st.step().await? {
            rows.push((0..st.column_count()).map(|i| st.column_i64(i)).collect());
        }
        Ok(rows)
    })
}

/// `(sql, the pin's message)`: statements the pin refuses at a keyword.
const REFUSED: &[(&str, &str)] = &[
    ("SELECT FROM t", "near \"FROM\": syntax error"),
    ("SELECT name, FROM t", "near \"FROM\": syntax error"),
    ("SELECT 1 WHERE WHERE", "near \"WHERE\": syntax error"),
    (
        "SELECT 1 FROM t WHERE ORDER",
        "near \"ORDER\": syntax error",
    ),
    (
        "SELECT id FROM t ORDER BY from",
        "near \"from\": syntax error",
    ),
    (
        "SELECT id FROM t GROUP BY where",
        "near \"where\": syntax error",
    ),
    (
        "SELECT * FROM t WHERE id = all",
        "near \"all\": syntax error",
    ),
    ("SELECT select(1)", "near \"select\": syntax error"),
    ("SELECT t.from FROM t", "near \"from\": syntax error"),
    ("SELECT main.t.from FROM t", "near \"from\": syntax error"),
    ("SELECT from.id FROM t", "near \"from\": syntax error"),
    ("SELECT from.* FROM t", "near \"from\": syntax error"),
    ("SELECT id from FROM t", "near \"FROM\": syntax error"),
    (
        "INSERT INTO t(from) VALUES (1)",
        "near \"from\": syntax error",
    ),
    ("UPDATE t SET from = 1", "near \"from\": syntax error"),
    (
        "UPDATE t SET (from, id) = (1, 2)",
        "near \"from\": syntax error",
    ),
    (
        "SELECT * FROM t JOIN t AS u USING (from)",
        "near \"from\": syntax error",
    ),
    (
        "WITH from AS (SELECT 1) SELECT * FROM from",
        "near \"from\": syntax error",
    ),
    (
        "WITH c(from) AS (SELECT 1) SELECT * FROM c",
        "near \"from\": syntax error",
    ),
    ("SELECT * FROM from", "near \"from\": syntax error"),
    ("DELETE FROM from", "near \"from\": syntax error"),
    ("CREATE TABLE from(x)", "near \"from\": syntax error"),
    ("DROP TABLE from", "near \"from\": syntax error"),
    // CAST and RAISE start their own forms: bare, they fail at the
    // token after them.
    (
        "SELECT cast FROM (SELECT 1 cast)",
        "near \"FROM\": syntax error",
    ),
    (
        "SELECT cast + 1 FROM (SELECT 1 cast)",
        "near \"+\": syntax error",
    ),
    ("SELECT raise", "incomplete input"),
];

#[test]
fn reserved_words_are_refused_as_names() {
    let mut bad = Vec::new();
    for (sql, msg) in REFUSED {
        match run(sql) {
            Ok(rows) => bad.push(format!("{sql}: answered {rows:?}, the pin: {msg}")),
            Err(e) => {
                let got = e.message_in(sql).to_string();
                if !matches!(e, Error::Parse { .. }) || got != *msg {
                    bad.push(format!("{sql}: {got:?} ({e:?}), the pin: {msg}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Quoted words, fallback keywords, join keywords and INDEXED stay
/// names, as on the pin.
#[test]
fn non_reserved_and_quoted_words_stay_names() {
    let i = Some;
    for (sql, want) in [
        ("SELECT left FROM t", vec![i(3)]),
        ("SELECT indexed FROM t", vec![i(4)]),
        ("SELECT t.left, t.indexed FROM t", vec![i(3), i(4)]),
        (
            "SELECT \"from\", t.\"from\", [from], `from` FROM t",
            vec![i(2), i(2), i(2), i(2)],
        ),
        ("SELECT t.'from' FROM t", vec![i(2)]),
        (
            "SELECT abort, key, replace FROM (SELECT 1 abort, 2 key, 3 replace)",
            vec![i(1), i(2), i(3)],
        ),
        ("SELECT x.cast FROM (SELECT 1 cast) x", vec![i(1)]),
        ("SELECT left.id FROM t AS left", vec![i(1)]),
        ("SELECT \"from\".id FROM t AS \"from\"", vec![i(1)]),
        ("SELECT NULL IS NULL, TRUE, FALSE", vec![i(1), i(1), i(0)]),
    ] {
        let rows = run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(rows, vec![want], "{sql}");
    }
}

/// The oracle refuses every statement in `REFUSED` with the same
/// message (the CLI prints it after `in prepare, `).
#[test]
fn the_oracle_refuses_the_same_statements() {
    let db = common::temp_db("reserved_words_v17");
    common::cli(&db, &SETUP.join(";"));
    let mut bad = Vec::new();
    for (sql, msg) in REFUSED {
        let out = std::process::Command::new(common::oracle())
            .arg(&db)
            .arg(sql)
            .output()
            .expect("oracle runs");
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success() || !err.contains(msg) {
            bad.push(format!("{sql}: oracle says {err:?}, want {msg:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
