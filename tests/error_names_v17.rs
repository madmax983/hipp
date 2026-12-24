//! v0.17 (#54): the connection keeps its last error's full message,
//! object names included (`Connection::error_message`, the pin's
//! `sqlite3_errmsg()`).
//!
//! Each case's expected text was probed on SQLite 3.53.1 (Python's
//! `sqlite3`), whose messages for these statements match the 3.54.1
//! pin's; the oracle test at the end checks the pin itself where it is
//! available.

#![cfg(all(feature = "sql", feature = "params"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

/// Run `setup`, then `sql`: the connection's message after `sql`
/// fails (or `None` when it succeeds).
fn message(setup: &[&str], sql: &str) -> Option<String> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in setup {
            let mut st = db.prepare(s).await.expect("setup prepares");
            while let Step::Row = st.step().await.expect("setup steps") {}
        }
        let failed = match db.prepare(sql).await {
            Err(_) => true,
            Ok(mut st) => loop {
                match st.step().await {
                    Ok(Step::Row) => {}
                    Ok(_) => break false,
                    Err(_) => break true,
                }
            },
        };
        failed.then(|| db.error_message())
    })
}

/// `(setup, sql, the pin's message)`: hipp's matches.
const CASES: &[(&[&str], &str, &str)] = &[
    (&[], "SELECT * FROM missing", "no such table: missing"),
    (
        &[],
        "SELECT * FROM main.missing",
        "no such table: main.missing",
    ),
    (&[], "SELECT * FROM Missing", "no such table: Missing"),
    (&[], "SELECT * FROM \"Mi ss\"", "no such table: Mi ss"),
    (
        &[],
        "INSERT INTO missing VALUES(1)",
        "no such table: missing",
    ),
    (&[], "UPDATE missing SET a=1", "no such table: missing"),
    (&[], "DELETE FROM missing", "no such table: missing"),
    (&[], "DROP TABLE missing", "no such table: missing"),
    (&[], "DROP INDEX missing", "no such index: missing"),
    (&[], "DROP VIEW missing", "no such view: missing"),
    (&[], "DROP TRIGGER missing", "no such trigger: missing"),
    (
        &[],
        "CREATE INDEX i ON missing(a)",
        "no such table: main.missing",
    ),
    (
        &[],
        "CREATE TRIGGER tr AFTER INSERT ON missing BEGIN SELECT 1; END",
        "no such table: main.missing",
    ),
    (
        &[],
        "ALTER TABLE missing ADD COLUMN b",
        "no such table: missing",
    ),
    (
        &[],
        "ALTER TABLE missing RENAME TO x",
        "no such table: missing",
    ),
    (&[], "ANALYZE missing", "no such table: missing"),
    (
        &["CREATE TABLE t(a)"],
        "SELECT b FROM t",
        "no such column: b",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT t.b FROM t",
        "no such column: t.b",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT x.b FROM t",
        "no such column: x.b",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT B FROM t",
        "no such column: B",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT a FROM t WHERE c=1",
        "no such column: c",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT a FROM t ORDER BY c",
        "no such column: c",
    ),
    (
        &["CREATE TABLE t(a)"],
        "INSERT INTO t(b) VALUES(1)",
        "table t has no column named b",
    ),
    (
        &["CREATE TABLE t(a)"],
        "UPDATE t SET b=1",
        "no such column: b",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE INDEX i ON t(b)",
        "no such column: b",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE TABLE u(a)"],
        "SELECT a FROM t, u",
        "ambiguous column name: a",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT t.a FROM t, t",
        "ambiguous column name: t.a",
    ),
    (&[], "SELECT nosuch(1)", "no such function: nosuch"),
    (&[], "SELECT NoSuch(1)", "no such function: NoSuch"),
    (
        &[],
        "SELECT abs(1,2)",
        "wrong number of arguments to function abs()",
    ),
    (
        &[],
        "SELECT ABS(1,2)",
        "wrong number of arguments to function ABS()",
    ),
    (
        &[],
        "SELECT count(1,2)",
        "wrong number of arguments to function count()",
    ),
    (
        &[],
        "SELECT substr()",
        "wrong number of arguments to function substr()",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE TABLE t(b)",
        "table t already exists",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE TABLE T(b)",
        "table T already exists",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE TABLE \"t\"(b)",
        "table \"t\" already exists",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE TABLE main.t(b)",
        "table t already exists",
    ),
    (
        &["CREATE TABLE t(a)"],
        "CREATE VIEW t AS SELECT 1",
        "table t already exists",
    ),
    (
        &["CREATE VIEW v AS SELECT 1"],
        "CREATE VIEW v AS SELECT 2",
        "view v already exists",
    ),
    (
        &["CREATE VIEW v AS SELECT 1"],
        "CREATE TABLE v(a)",
        "view v already exists",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE INDEX i ON t(a)"],
        "CREATE INDEX i ON t(a)",
        "index i already exists",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE INDEX i ON t(a)"],
        "CREATE TABLE i(a)",
        "there is already an index named i",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE INDEX i ON t(a)"],
        "CREATE INDEX t ON t(a)",
        "there is already a table named t",
    ),
    (
        &[
            "CREATE TABLE t(a)",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        ],
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "trigger tr already exists",
    ),
    (
        &["CREATE TABLE t(a UNIQUE)", "INSERT INTO t VALUES(1)"],
        "INSERT INTO t VALUES(1)",
        "UNIQUE constraint failed: t.a",
    ),
    (
        &[
            "CREATE TABLE t(a,b, UNIQUE(a,b))",
            "INSERT INTO t VALUES(1,2)",
        ],
        "INSERT INTO t VALUES(1,2)",
        "UNIQUE constraint failed: t.a, t.b",
    ),
    (
        &[
            "CREATE TABLE t(a,b)",
            "CREATE UNIQUE INDEX i ON t(a+b)",
            "INSERT INTO t VALUES(1,2)",
        ],
        "INSERT INTO t VALUES(1,2)",
        "UNIQUE constraint failed: index 'i'",
    ),
    (
        &[
            "CREATE TABLE t(a,b)",
            "CREATE UNIQUE INDEX i ON t(a, b+1)",
            "INSERT INTO t VALUES(1,2)",
        ],
        "INSERT INTO t VALUES(1,2)",
        "UNIQUE constraint failed: index 'i'",
    ),
    (
        &[
            "CREATE TABLE t(a INTEGER PRIMARY KEY)",
            "INSERT INTO t VALUES(1)",
        ],
        "INSERT INTO t VALUES(1)",
        "UNIQUE constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a)", "INSERT INTO t(rowid,a) VALUES(1,1)"],
        "INSERT INTO t(rowid,a) VALUES(1,1)",
        "UNIQUE constraint failed: t.rowid",
    ),
    (
        &[
            "CREATE TABLE t(a PRIMARY KEY, b)",
            "INSERT INTO t VALUES(1,1)",
        ],
        "INSERT INTO t VALUES(1,1)",
        "UNIQUE constraint failed: t.a",
    ),
    (
        &[
            "CREATE TABLE t(a, b, PRIMARY KEY(a,b)) WITHOUT ROWID",
            "INSERT INTO t VALUES(1,1)",
        ],
        "INSERT INTO t VALUES(1,1)",
        "UNIQUE constraint failed: t.a, t.b",
    ),
    (
        &[
            "CREATE TABLE t(a UNIQUE)",
            "INSERT INTO t VALUES(1)",
            "INSERT INTO t VALUES(2)",
        ],
        "UPDATE t SET a=1",
        "UNIQUE constraint failed: t.a",
    ),
    (
        &[
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES(1)",
            "INSERT INTO t VALUES(1)",
        ],
        "CREATE UNIQUE INDEX i ON t(a)",
        "UNIQUE constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a NOT NULL)"],
        "INSERT INTO t VALUES(NULL)",
        "NOT NULL constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a NOT NULL)", "INSERT INTO t VALUES(1)"],
        "UPDATE t SET a=NULL",
        "NOT NULL constraint failed: t.a",
    ),
    (
        &["CREATE TABLE t(a CHECK(a>0))"],
        "INSERT INTO t VALUES(0)",
        "CHECK constraint failed: a>0",
    ),
    (
        &["CREATE TABLE t(a CHECK( a > 0 ))"],
        "INSERT INTO t VALUES(0)",
        "CHECK constraint failed: a > 0",
    ),
    (
        &["CREATE TABLE t(a CONSTRAINT pos CHECK(a>0))"],
        "INSERT INTO t VALUES(0)",
        "CHECK constraint failed: pos",
    ),
    (
        &["CREATE TABLE t(a, CHECK(a>0))"],
        "INSERT INTO t VALUES(0)",
        "CHECK constraint failed: a>0",
    ),
    (
        &["CREATE TABLE t(a, CONSTRAINT c1 CHECK(a>0))"],
        "INSERT INTO t VALUES(0)",
        "CHECK constraint failed: c1",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT * FROM t INDEXED BY nosuch",
        "no such index: nosuch",
    ),
    (
        &[],
        "SELECT 1 FROM (SELECT 1) AS x JOIN missing",
        "no such table: missing",
    ),
    (
        &[],
        "WITH c AS (SELECT 1) SELECT * FROM missing",
        "no such table: missing",
    ),
    (
        &["CREATE TABLE t(a)"],
        "ALTER TABLE t ADD COLUMN a",
        "duplicate column name: a",
    ),
    (
        &["CREATE TABLE t(a)"],
        "ALTER TABLE t RENAME COLUMN b TO c",
        "no such column: \"b\"",
    ),
    (
        &["CREATE TABLE t(a)"],
        "ALTER TABLE t DROP COLUMN b",
        "no such column: \"b\"",
    ),
    (
        &["CREATE TABLE t(a)", "CREATE TABLE u(a)"],
        "ALTER TABLE t RENAME TO u",
        "there is already another table or index with this name: u",
    ),
    (
        &["CREATE TABLE t(a,a2)"],
        "CREATE TABLE x(a,a)",
        "duplicate column name: a",
    ),
    (
        &[],
        "SELECT * FROM pragma_nosuch",
        "no such table: pragma_nosuch",
    ),
    (&[], "DETACH nosuch", "no such database: nosuch"),
    (&[], "CREATE TABLE x(a,a)", "duplicate column name: a"),
];

/// `(setup, sql, the pin's message)` where a build without `error_text`
/// does not know the whole name: a schema qualifier the router or
/// parser dropped before the error. Its message is the pin's without
/// that qualifier, or a prefix of it: never another object's name.
const GAPS: &[(&[&str], &str, &str)] = &[
    (
        &[],
        "SELECT * FROM temp.missing",
        "no such table: temp.missing",
    ),
    (
        &[],
        "DROP TABLE main.missing",
        "no such table: main.missing",
    ),
    (
        &["CREATE TABLE t(a)"],
        "SELECT main.t.b FROM t",
        "no such column: main.t.b",
    ),
    (&[], "SELECT * FROM nosuch.t", "no such table: nosuch.t"),
];

#[test]
fn messages_name_the_object() {
    let mut bad = Vec::new();
    for (setup, sql, want) in CASES {
        let got = message(setup, sql);
        if got.as_deref() != Some(*want) {
            bad.push(format!("{sql}\n  want {want:?}\n  got  {got:?}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {}:\n{}",
        bad.len(),
        CASES.len(),
        bad.join("\n")
    );
}

#[test]
fn a_gap_names_less_never_wrongly() {
    for (setup, sql, want) in GAPS {
        let got = message(setup, sql).expect("fails");
        if cfg!(feature = "error_text") {
            assert_eq!(got, *want, "{sql}");
            continue;
        }
        // The pin's message without the name's schema qualifier.
        let (head, name) = want.split_once(": ").expect("names an object");
        let bare = name.split_once('.').map_or(name, |(_, n)| n);
        let unqualified = format!("{head}: {bare}");
        assert!(
            got == unqualified || (want.starts_with(got.as_str()) && got.len() < want.len()),
            "{sql}: {got:?} vs {want:?}"
        );
    }
}

/// Run each statement of `script` in turn on one connection, and
/// after each the connection's message.
fn messages(script: &[&str]) -> Vec<String> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut out = Vec::new();
        for sql in script {
            if let Ok(mut st) = db.prepare(sql).await {
                while let Ok(Step::Row) = st.step().await {}
            }
            out.push(db.error_message());
        }
        out
    })
}

#[test]
fn a_success_clears_the_message() {
    let got = messages(&[
        "CREATE TABLE t(a UNIQUE)",
        "SELECT * FROM missing",
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t VALUES (1)",
        "SELECT 1",
    ]);
    assert_eq!(
        got,
        [
            "not an error",
            "no such table: missing",
            "not an error",
            "UNIQUE constraint failed: t.a",
            "not an error",
        ]
    );
}

#[test]
fn an_unnamed_error_reads_as_its_own_message() {
    // A parse error renders from the statement's text; one hipp
    // raises with no name never borrows another error's.
    let got = messages(&[
        "SELECT * FRM t",
        "CREATE TABLE t(a UNIQUE)",
        // OR IGNORE swallows the conflict it names...
        "INSERT INTO t VALUES (1)",
        "INSERT OR IGNORE INTO t VALUES (1)",
        // ... so a later error of another kind is its own.
        "SELECT abs(-9223372036854775808)",
    ]);
    assert_eq!(
        got,
        [
            "near \"FRM\": syntax error",
            "not an error",
            "not an error",
            "not an error",
            "integer overflow",
        ]
    );
}

#[test]
fn a_statement_reports_its_step_error() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in ["CREATE TABLE t(a NOT NULL)"] {
            let mut st = db.prepare(s).await.expect("prepares");
            while let Step::Row = st.step().await.expect("steps") {}
        }
        let mut st = db
            .prepare("INSERT INTO t VALUES (NULL)")
            .await
            .expect("prepares");
        assert!(st.step().await.is_err());
        assert_eq!(st.error_message(), "NOT NULL constraint failed: t.a");
    });
}

#[test]
fn temp_and_trigger_errors_carry_names() {
    let got = messages(&[
        "CREATE TEMP TABLE x(a UNIQUE)",
        "INSERT INTO x VALUES (1)",
        "INSERT INTO x VALUES (1)",
        "CREATE TABLE t(a)",
        "CREATE TABLE log(b NOT NULL)",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (NULL); END",
        "INSERT INTO t VALUES (1)",
    ]);
    assert_eq!(got[2], "UNIQUE constraint failed: x.a");
    assert_eq!(got[6], "NOT NULL constraint failed: log.b");
}

/// The expected texts are the pin's own: each statement's error, as
/// the oracle shell prints it, holds the message (run against the pin
/// in CI).
#[test]
fn the_oracle_agrees() {
    let pinned = common::oracle_is_pinned();
    let mut bad = Vec::new();
    for (i, (setup, sql, want)) in CASES.iter().chain(GAPS).enumerate() {
        let db = common::temp_db(&format!("error-names-{i}"));
        let mut script = String::new();
        for s in *setup {
            script.push_str(s);
            script.push_str(";\n");
        }
        script.push_str(sql);
        script.push(';');
        let out = std::process::Command::new(common::oracle())
            .arg(&db)
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("oracle runs");
        let err = String::from_utf8_lossy(&out.stderr);
        if !err.contains(want) {
            bad.push(format!("{sql}: {want:?} not in {err:?}"));
        }
    }
    if pinned {
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    } else if !bad.is_empty() {
        eprintln!(
            "pre-pin oracle {}: {} differ\n{}",
            common::oracle_version(),
            bad.len(),
            bad.join("\n")
        );
    }
}

/// `prepare` of `sql` after `CREATE TABLE t(a); CREATE TABLE u(a)`:
/// the connection's message and `error_offset`.
fn offset_of(sql: &str) -> (String, Option<usize>) {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in ["CREATE TABLE t(a)", "CREATE TABLE u(a)"] {
            let mut st = db.prepare(s).await.expect("setup prepares");
            while let Step::Row = st.step().await.expect("setup steps") {}
        }
        assert!(db.prepare(sql).await.is_err(), "{sql} fails to prepare");
        (db.error_message(), db.error_offset())
    })
}

/// `sqlite3_error_offset()` for a name the pin places (its `%#T` and
/// `sqlite3RecordErrorOffsetOfExpr`): the function name, or a column
/// reference's first part. A table name has none; a parse error has
/// its token's. The pin's offsets, as SQLite 3.45 and later report
/// them (the shell's `^--- error here` context lines).
#[test]
fn named_errors_carry_the_pins_offset() {
    for (sql, msg, off) in [
        ("SELECT nosuch(1)", "no such function: nosuch", Some(7)),
        (
            "SELECT abs(1,2)",
            "wrong number of arguments to function abs()",
            Some(7),
        ),
        ("SELECT t.zz FROM t", "no such column: t.zz", Some(7)),
        ("SELECT a FROM t, u", "ambiguous column name: a", Some(7)),
        ("SELECT  b FROM (SELECT 1 a)", "no such column: b", Some(8)),
        ("SELECT a FROM t WHERE zz=1", "no such column: zz", Some(22)),
        (
            "SELECT 1 FROM t ORDER BY qq",
            "no such column: qq",
            Some(25),
        ),
        ("SELECT * FROM nope", "no such table: nope", None),
        (
            "UPDATE t SET a=1 WHERE zz=2",
            "no such column: zz",
            Some(23),
        ),
        ("DELETE FROM t WHERE zz=1", "no such column: zz", Some(20)),
        ("CREATE INDEX i ON t(zz)", "no such column: zz", Some(20)),
        ("UPDATE t SET zz=1", "no such column: zz", None),
        (
            "INSERT INTO t(zz) VALUES(1)",
            "table t has no column named zz",
            None,
        ),
        (
            "SELECT count(*,1) FROM t",
            "near \",\": syntax error",
            Some(14),
        ),
    ] {
        assert_eq!(offset_of(sql), (msg.to_string(), off), "{sql}");
    }
    // A later success, or a step error, carries no offset.
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        assert!(db.prepare("SELECT nosuch(1)").await.is_err());
        assert_eq!(db.error_offset(), Some(7));
        let mut st = db.prepare("SELECT 1").await.expect("prepares");
        while let Step::Row = st.step().await.expect("steps") {}
        drop(st);
        assert_eq!(db.error_offset(), None);
        let mut st = db
            .prepare("CREATE TABLE u(a UNIQUE)")
            .await
            .expect("prepares");
        while let Step::Row = st.step().await.expect("steps") {}
        drop(st);
        for _ in 0..2 {
            let mut st = db
                .prepare("INSERT INTO u VALUES (1)")
                .await
                .expect("prepares");
            while let Ok(Step::Row) = st.step().await {}
        }
        assert_eq!(db.error_message(), "UNIQUE constraint failed: u.a");
        assert_eq!(db.error_offset(), None);
    });
}
