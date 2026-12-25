//! v0.17 (rest of #54, `error_text`): hipp's messages and error offsets
//! are SQLite's, statement by statement.
//!
//! `tests/fixtures/error_text_v17.tsv` holds statements SQLite 3.54.1
//! refuses with its `sqlite3_errmsg()` and `sqlite3_error_offset()`,
//! taken from its amalgamation; the last test checks the texts against
//! the pin's shell where it is available.

#![cfg(all(feature = "xl", feature = "std"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, MemStorage, SchemaKind, Step};

const FIXTURE: &str = include_str!("fixtures/error_text_v17.tsv");

struct Case {
    stmts: Vec<&'static str>,
    offset: Option<usize>,
    message: &'static str,
}

fn cases() -> Vec<Case> {
    FIXTURE
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let mut f = l.splitn(3, '\t');
            let stmts = f.next().expect("statements").split(" ;; ").collect();
            let offset = f.next().expect("offset").parse().ok();
            Case {
                stmts,
                offset,
                message: f.next().expect("message"),
            }
        })
        .collect()
}

/// Run `sql` to its end.
async fn run(db: &mut Connection<MemStorage>, sql: &str) -> Result<(), Error<()>> {
    let mut st = db
        .prepare(sql)
        .await
        .map_err(|e| e.map_storage(|_| Error::Unsupported))?;
    while let Step::Row = st
        .step()
        .await
        .map_err(|e| e.map_storage(|_| Error::Unsupported))?
    {}
    Ok(())
}

fn open() -> Connection<MemStorage> {
    block_on(Connection::open(MemStorage::new(), Config::default())).expect("open")
}

/// The first statement of `stmts` that fails, with the connection's
/// message and offset.
fn failure(stmts: &[&str]) -> Option<(usize, String, Option<usize>)> {
    let mut db = open();
    for (i, s) in stmts.iter().enumerate() {
        if block_on(run(&mut db, s)).is_err() {
            return Some((i, db.error_message(), db.error_offset()));
        }
    }
    None
}

#[test]
fn messages_and_offsets_are_sqlites() {
    let cases = cases();
    assert!(cases.len() > 600, "{} cases", cases.len());
    let mut bad = Vec::new();
    for c in &cases {
        let want = Some((c.stmts.len() - 1, c.message.to_string(), c.offset));
        let got = failure(&c.stmts);
        if got != want {
            bad.push(format!("{:?}\n  want {want:?}\n  got  {got:?}", c.stmts));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        cases.len(),
        bad.join("\n")
    );
}

/// The shell's stderr holds each message (checked against the pin in
/// CI; an older SQLite only prints what differs).
#[test]
fn the_pin_says_the_same() {
    let mut bad = Vec::new();
    for c in cases() {
        let out = std::process::Command::new(common::oracle())
            .arg(":memory:")
            .args(&c.stmts)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("oracle runs");
        let err = String::from_utf8_lossy(&out.stderr);
        if !err.contains(c.message) {
            bad.push(format!("{:?}: {:?} not in {err:?}", c.stmts, c.message));
        }
    }
    if common::oracle_is_pinned() {
        assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    } else if !bad.is_empty() {
        eprintln!(
            "pre-pin oracle {}: {} differ",
            common::oracle_version(),
            bad.len()
        );
    }
}

/// A named message never outlives its error, nor speaks for another.
#[test]
fn a_note_belongs_to_its_error() {
    let mut db = open();
    for (sql, message) in [
        ("CREATE TABLE t(a UNIQUE)", "not an error"),
        (
            "SELECT (1,2) IN (3)",
            "IN(...) element has 1 term - expected 2",
        ),
        ("SELECT (1,2)", "row value misused"),
        ("CREATE TABLE u(a) FOO", "unknown table option: FOO"),
        ("CREATE TABLE u(a", "incomplete input"),
        ("INSERT INTO t VALUES(1)", "not an error"),
        ("INSERT INTO t VALUES(1)", "UNIQUE constraint failed: t.a"),
        ("SELECT json_set('{}','x',1)", "bad JSON path: 'x'"),
        ("SELECT 1", "not an error"),
    ] {
        let _ = block_on(run(&mut db, sql));
        assert_eq!(db.error_message(), message, "{sql}");
    }
}

/// An error in a statement routed to another database is placed in the
/// text the caller gave, not the one that database ran.
#[test]
fn a_routed_statement_keeps_its_offsets() {
    let mut db = open();
    for s in [
        "CREATE TEMP TABLE w(a)",
        "ATTACH ':memory:' AS x",
        "CREATE TABLE x.t(a)",
    ] {
        block_on(run(&mut db, s)).expect(s);
    }
    for sql in [
        "SELECT zz FROM x.t",
        "SELECT * FROM x.t WHERE zz=1",
        "DELETE FROM x.t WHERE zz=1",
        "SELECT * FROM temp.w WHERE zz=1",
        "CREATE INDEX x.i ON t(zz)",
        "SELECT a FROM x.t WHERE t.\"zz\"=1",
    ] {
        assert!(block_on(run(&mut db, sql)).is_err(), "{sql}");
        let at = sql.find("t.\"zz").or_else(|| sql.find("zz"));
        assert_eq!(db.error_offset(), at, "{sql}: {}", db.error_message());
    }
}

/// An unknown `"zz"` is a string (SQLite's default, `SQLITE_DQS=3`)
/// but where only a column can be.
#[test]
fn an_unknown_quoted_name_is_an_error_where_a_column_must_be() {
    for (sql, message, at) in [
        ("UPDATE t SET \"zz\"=1", "no such column: zz", None),
        ("SELECT t.\"zz\" FROM t", "no such column: t.zz", Some(7)),
        (
            "INSERT INTO t VALUES(1) ON CONFLICT(\"zz\") DO NOTHING",
            "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
            None,
        ),
        (
            "CREATE TABLE u(a, UNIQUE(\"zz\"))",
            "expressions prohibited in PRIMARY KEY and UNIQUE constraints",
            None,
        ),
    ] {
        assert_eq!(
            failure(&["CREATE TABLE t(a UNIQUE)", sql]),
            Some((1, message.to_string(), at)),
            "{sql}"
        );
    }
}

/// A trigger ON a table of no database was stored (v0.17 fix).
#[test]
fn a_trigger_on_an_unknown_database_is_refused() {
    let mut db = open();
    block_on(run(&mut db, "CREATE TABLE t(a)")).expect("table");
    let e = block_on(run(
        &mut db,
        "CREATE TRIGGER tr AFTER INSERT ON nosuch.t BEGIN SELECT 1; END",
    ));
    assert!(
        matches!(
            e,
            Err(Error::Schema {
                kind: SchemaKind::CrossDatabaseReference
            })
        ),
        "{e:?}"
    );
    block_on(run(&mut db, "DROP TRIGGER tr")).expect_err("not stored");
}
