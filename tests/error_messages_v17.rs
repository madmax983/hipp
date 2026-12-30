//! v0.17: errors carry the pin's result codes and message text
//! (`Error::result_code`, `Error::message` / `Display`,
//! `Error::message_in`).
//!
//! Each case runs on hipp and checks the extended result code and the
//! message against what the pin reports for the same statement. The
//! expected text was probed on SQLite (3.53.1 through Python's
//! `sqlite3`, whose messages and codes for these statements match the
//! 3.54.1 pin's `sqlite3_errmsg()` / `sqlite3_extended_errcode()`).
//! Where the pin's message ends with an object name (`no such table:
//! missing`), hipp's error carries no name and the check is that the
//! pin's message starts with hipp's.

#![cfg(all(feature = "sql", feature = "params"))]

use hipp::storage::MemError;
use hipp::storage::block_on;
use hipp::{Config, Connection, Error, MemStorage, ParseKind, ResultCode, Step};

/// Run `setup` (one statement per item), then `sql`: the error `sql`
/// fails with, at prepare or step.
fn fail(setup: &[&str], sql: &str) -> Error<MemError> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in setup {
            let mut st = db.prepare(s).await.expect("setup prepares");
            while let Step::Row = st.step().await.expect("setup steps") {}
        }
        let mut st = match db.prepare(sql).await {
            Ok(st) => st,
            Err(e) => return e,
        };
        loop {
            match st.step().await {
                Ok(Step::Row) => {}
                Ok(_) => panic!("{sql} succeeded"),
                Err(e) => return e,
            }
        }
    })
}

/// `(setup, sql, extended code, the pin's message)`.
const CASES: &[(&[&str], &str, i32, &str)] = &[
    // v0.17 pragmas (#55).
    (
        &["CREATE TABLE t(a)", "PRAGMA query_only = 1"],
        "INSERT INTO t VALUES (1)",
        8,
        "attempt to write a readonly database",
    ),
    (
        &["CREATE TABLE t(a)", "PRAGMA max_page_count = 2"],
        "INSERT INTO t VALUES (zeroblob(20000))",
        13,
        "database or disk is full",
    ),
    (
        &["CREATE TEMP TABLE x(a)", "BEGIN"],
        "PRAGMA temp_store = 2",
        1,
        "temporary storage cannot be changed from within a transaction",
    ),
    (&[], "SELECT * FROM missing", 1, "no such table: missing"),
    (
        &["CREATE TABLE t(a)"],
        "SELECT b FROM t",
        1,
        "no such column: b",
    ),
    (&[], "SELECT nosuch(1)", 1, "no such function: nosuch"),
    (
        &[],
        "SELECT abs(1,2)",
        1,
        "wrong number of arguments to function abs()",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE TABLE u(a)"],
        "SELECT a FROM t, u",
        1,
        "ambiguous column name: a",
    ),
    (
        &["CREATE TABLE t(a UNIQUE)", "INSERT INTO t VALUES(1)"],
        "INSERT INTO t VALUES(1)",
        2067,
        "UNIQUE constraint failed: t.a",
    ),
    (
        &[
            "CREATE TABLE t(a INTEGER PRIMARY KEY)",
            "INSERT INTO t VALUES(1)",
        ],
        "INSERT INTO t VALUES(1)",
        1555,
        "UNIQUE constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a NOT NULL)"],
        "INSERT INTO t VALUES(NULL)",
        1299,
        "NOT NULL constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a CHECK(a>0))"],
        "INSERT INTO t VALUES(0)",
        275,
        "CHECK constraint failed: a>0",
    ),
    (
        &["CREATE TABLE t(a INTEGER PRIMARY KEY)"],
        "INSERT INTO t VALUES('x')",
        20,
        "datatype mismatch",
    ),
    (
        &[],
        "SELECT abs(-9223372036854775808)",
        1,
        "integer overflow",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT a FROM t HAVING a>1",
        1,
        "HAVING clause on a non-aggregate query",
    ),
    (&[], "SELECT *", 1, "no tables specified"),
    (&[], "SELECT (1,2)", 1, "row value misused"),
    (
        &[],
        "SELECT zeroblob(2000000000)",
        18,
        "string or blob too big",
    ),
    (&[], "SELECT json('{')", 1, "malformed JSON"),
    (
        &[],
        "BEGIN; BEGIN",
        1,
        "cannot start a transaction within a transaction",
    ),
    (&[], "COMMIT", 1, "cannot commit - no transaction is active"),
    (
        &[],
        "ROLLBACK",
        1,
        "cannot rollback - no transaction is active",
    ),
    (&[], "RELEASE nope", 1, "no such savepoint: nope"),
    (&[], "DROP INDEX nope", 1, "no such index: nope"),
    (&[], "DROP VIEW v", 1, "no such view: v"),
    (
        &["CREATE TABLE t(a)"],
        "ALTER TABLE t ADD COLUMN a",
        1,
        "duplicate column name: a",
    ),
    (
        &[],
        "CREATE TABLE sqlite_x(a)",
        1,
        "object name reserved for internal use: sqlite_x",
    ),
    (
        &[],
        "CREATE TABLE t(a COLLATE nope)",
        257,
        "no such collation sequence: nope",
    ),
];

/// Messages whose object name sits mid-text in the pin's: hipp's
/// says the same without it. `(setup, sql, extended code, the pin's
/// message, hipp's)`.
const NAMED_MID: &[(&[&str], &str, i32, &str, &str)] = &[
    (
        &["CREATE TABLE t(a)"],
        "CREATE TABLE t(b)",
        1,
        "table t already exists",
        "table already exists",
    ),
    (
        &["CREATE TABLE t(a)"],
        "INSERT INTO t VALUES(1,2)",
        1,
        "table t has 1 columns but 2 values were supplied",
        "number of values does not match number of columns",
    ),
    (
        &["CREATE VIEW v AS SELECT 1"],
        "DELETE FROM v",
        1,
        "cannot modify v because it is a view",
        "cannot modify a view",
    ),
    (
        &["CREATE TABLE t(a INT) STRICT"],
        "INSERT INTO t VALUES('x')",
        3091,
        "cannot store TEXT value in INT column t.a",
        "cannot store value in column",
    ),
];

#[test]
fn named_mid_messages_drop_the_name() {
    for (setup, sql, code, _pin, hipp) in NAMED_MID {
        let e = fail(setup, sql);
        assert_eq!(e.result_code().get(), *code, "{sql}: code of {e:?}");
        assert_eq!(e.message_in(sql).to_string(), *hipp, "{sql}");
    }
}

#[test]
fn codes_and_messages_match_the_pin() {
    let mut bad = Vec::new();
    for (setup, sql, code, msg) in CASES {
        // (`BEGIN; BEGIN` is two statements: the first is setup.)
        let (setup, sql): (Vec<&str>, &str) = match sql.split_once("; ") {
            Some((a, b)) => (setup.iter().copied().chain([a]).collect(), b),
            None => (setup.to_vec(), sql),
        };
        let e = fail(&setup, sql);
        let got = e.message_in(sql).to_string();
        if e.result_code().get() != *code {
            bad.push(format!(
                "{sql}: code {} ({e:?}), the pin {code}",
                e.result_code().get()
            ));
        }
        if e.result_code().primary().get() != code & 0xff {
            bad.push(format!("{sql}: primary code"));
        }
        if !msg.starts_with(&got) || got.is_empty() {
            bad.push(format!("{sql}: hipp says {got:?} ({e:?}), the pin {msg:?}"));
        }
        assert_eq!(e.to_string(), e.message(), "{sql}: Display");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Parse errors render the pin's whole message from the SQL text.
#[test]
fn parse_errors_match_the_pin_exactly() {
    for (sql, msg) in [
        ("SELEC 1", "near \"SELEC\": syntax error"),
        ("SELECT 1 FROM;", "near \";\": syntax error"),
        ("SELECT (1", "incomplete input"),
        ("SELECT 1 FROM", "incomplete input"),
        ("SELECT 'abc", "unrecognized token: \"'abc\""),
        ("SELECT 1e;", "unrecognized token: \"1e\""),
        ("SELECT x'0';", "unrecognized token: \"x'0'\""),
        (
            "CREATE TABLE t(a AUTOINCREMENT)",
            "near \"AUTOINCREMENT\": syntax error",
        ),
        (
            "SELECT 0x1ffffffffffffffffff",
            "hex literal too big: 0x1ffffffffffffffffff",
        ),
        ("SELECT ?0", "variable number must be between ?1 and ?32766"),
        (
            "SELECT 1 FROM (SELECT 1) NATURAL JOIN (SELECT 1) ON 1",
            "a NATURAL join may not have an ON or USING clause",
        ),
    ] {
        let e = fail(&[], sql);
        assert!(matches!(e, Error::Parse { .. }), "{sql}: {e:?}");
        assert_eq!(e.message_in(sql).to_string(), msg, "{sql}");
        assert_eq!(e.result_code(), ResultCode::ERROR, "{sql}");
    }
}

/// The pin's `sqlite3_error_offset()` for a parse error: the offending
/// token, or none for `incomplete input`.
#[test]
fn parse_error_offsets_match_the_pin() {
    for (sql, off) in [
        ("SELEC 1;", Some(0)),
        ("SELECT 1 FROM;", Some(13)),
        ("SELECT (1", None),
        ("SELECT 'abc", Some(7)),
        ("SELECT 1e;", Some(7)),
    ] {
        let e = fail(&[], sql);
        assert_eq!(e.error_offset(sql), off, "{sql}: {e:?}");
    }
    let e: Error<MemError> = Error::Parse {
        offset: 3.into(),
        kind: ParseKind::UnexpectedToken,
    };
    assert_eq!(e.error_offset("ab"), None);
}
