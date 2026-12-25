//! v0.17 differentials: `INSERT INTO d SELECT * FROM s` between
//! databases, against the pinned oracle (SQLite 3.54.1, live).
//!
//! The pin copies such a table whole (its `xferOptimization`): the rows
//! keep their rowids, the indexes come out packed, and foreign keys that
//! only name `d` are not looked at. That holds when `d` and `s` are in
//! different databases too. hipp gave the rows new rowids there, a silent
//! wrong answer for anything that reads the rowid.
//!
//! Each script runs on twin directories. The answers must agree, and with
//! `attach_index` every database file must agree byte for byte (without it
//! an attached table's rows are handed over as rows, so its indexes are
//! not packed).

#![cfg(all(feature = "attach", feature = "triggers", feature = "foreign_keys"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

fn dir(tag: &str) -> PathBuf {
    let p = common::temp_db(&format!("v17wc-{tag}"));
    p.parent().expect("dir").to_path_buf()
}

/// Every row the script returns; a statement that fails returns none.
fn hipp_rows(dir: &Path, stmts: &[String]) -> Vec<String> {
    let mut out = vec![];
    block_on(async {
        let fs = FileStorage::open(dir.join("m.db")).expect("fs");
        let mut db = Connection::open(fs, Config::default().cache_pages(2000))
            .await
            .expect("open");
        for s in stmts {
            let Ok(mut q) = db.prepare(s).await else {
                continue;
            };
            while let Ok(Step::Row) = q.step().await {
                let cols: Vec<String> = (0..q.column_count())
                    .map(|i| match q.column_value(i) {
                        None | Some(Value::Null) => String::new(),
                        Some(Value::Integer(v)) => v.to_string(),
                        Some(Value::Real(v)) => format!("{v:?}"),
                        Some(Value::Text(b) | Value::Blob(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                    })
                    .collect();
                out.push(cols.join("|"));
            }
        }
        db.close().await.expect("close");
    });
    out
}

fn pin_rows(dir: &Path, stmts: &[String]) -> Vec<String> {
    let mut child = std::process::Command::new(common::oracle())
        .arg(dir.join("m.db"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("oracle runs");
    // One statement per line, so an error skips only its own.
    let script = stmts.join(";\n") + ";\n";
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(script.as_bytes()).expect("write");
    drop(stdin);
    let out = child.wait_with_output().expect("oracle finishes");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(str::to_string).collect()
}

/// Run `script` (one statement per line, `{d}` its directory) on both.
/// Returns hipp's rows.
fn same(tag: &str, script: &str) -> Vec<String> {
    let run = |who: &str, f: fn(&Path, &[String]) -> Vec<String>| {
        let d = dir(&format!("{tag}-{who}"));
        let at = d.to_string_lossy().into_owned();
        let stmts: Vec<String> = script
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| l.replace("{d}", &at))
            .collect();
        (f(&d, &stmts), d)
    };
    let (pin, pd) = run("pin", pin_rows);
    let (hipp, hd) = run("hipp", hipp_rows);
    assert_eq!(hipp, pin, "{tag}: rows (hipp, pin)");
    assert!(!hipp.is_empty(), "{tag}: the script reads nothing back");
    if cfg!(feature = "attach_index") {
        for f in ["m.db", "a.db", "b.db"] {
            let (h, p) = (
                std::fs::read(hd.join(f)).ok(),
                std::fs::read(pd.join(f)).ok(),
            );
            assert!(h == p, "{tag}: {f} differs from the pin's");
        }
    }
    hipp
}

const ROWS: &str = "VALUES (1,1),(2,2),(3,3),(4,4)";

/// Copy `from` to `to` (each `schema.table`) with rowid 1 and 3 missing.
fn gaps(tag: &str, from: &str, to: &str) {
    let got = same(
        tag,
        &format!(
            "ATTACH '{{d}}/a.db' AS x
             ATTACH '{{d}}/b.db' AS y
             CREATE TABLE {from}(a, b UNIQUE)
             CREATE TABLE {to}(a, b UNIQUE)
             INSERT INTO {from} {ROWS}
             DELETE FROM {from} WHERE a IN (1, 3)
             INSERT INTO {to} SELECT * FROM {from}
             SELECT changes(), last_insert_rowid(), total_changes()
             SELECT rowid, * FROM {to}
             INSERT INTO {to} SELECT a+9, b+9 FROM {from}
             SELECT rowid, * FROM {to}"
        ),
    );
    assert_eq!(got.get(1..3), Some(&["2|2|2".into(), "4|4|4".into()][..]));
}

#[test]
fn rowids_survive_between_every_pair_of_databases() {
    let all = ["main", "x", "y", "temp"];
    for from in all {
        for to in all {
            gaps(
                &format!("{from}-{to}"),
                &format!("{from}.s"),
                &format!("{to}.d"),
            );
            if from != to {
                // The same name on both sides.
                gaps(
                    &format!("{from}-{to}-t"),
                    &format!("{from}.t"),
                    &format!("{to}.t"),
                );
            }
        }
    }
}

/// Tables of many pages, their rowids and keys out of order.
#[test]
fn large_tables_are_copied_page_for_page() {
    let many = "WITH n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)";
    for (tag, from, to) in [
        ("out", "main", "x"),
        ("in", "x", "main"),
        ("across", "x", "y"),
        ("fromtemp", "temp", "main"),
    ] {
        same(
            &format!("big-{tag}"),
            &format!(
                "ATTACH '{{d}}/a.db' AS x
                 ATTACH '{{d}}/b.db' AS y
                 CREATE TABLE {from}.s(a, b UNIQUE)
                 CREATE TABLE {to}.d(a, b UNIQUE)
                 INSERT INTO {from}.s {many} SELECT i, 'v'||(i*7919%4001) FROM n
                 INSERT INTO {to}.d SELECT * FROM {from}.s WHERE a%5>0
                 DELETE FROM {to}.d
                 INSERT INTO {to}.d SELECT * FROM {from}.s
                 SELECT count(*), sum(rowid) FROM {to}.d
                 CREATE TABLE {from}.ws(a, b, c UNIQUE, PRIMARY KEY(b, a)) WITHOUT ROWID
                 CREATE TABLE {to}.wd(a, b, c UNIQUE, PRIMARY KEY(b, a)) WITHOUT ROWID
                 INSERT INTO {from}.ws {many} SELECT i*7919%3001, i%9, 'c'||i FROM n
                 INSERT INTO {to}.wd SELECT * FROM {from}.ws
                 SELECT count(*), sum(a), changes() FROM {to}.wd
                 PRAGMA integrity_check"
            ),
        );
    }
}

/// What makes the pin insert row by row instead, across databases too.
#[test]
fn copies_that_go_row_by_row() {
    let base = |more: &str| {
        format!(
            "ATTACH '{{d}}/a.db' AS x
             CREATE TABLE s(a, b UNIQUE)
             CREATE TABLE x.d(a, b UNIQUE)
             CREATE TEMP TABLE e(a, b UNIQUE)
             INSERT INTO s {ROWS}
             DELETE FROM s WHERE a IN (1, 3)
             {more}
             SELECT rowid, * FROM x.d
             SELECT rowid, * FROM e"
        )
    };
    let copy = "INSERT INTO x.d SELECT * FROM s
                INSERT INTO e SELECT * FROM s";
    let ends = |tag: &str, more: &str, want: [&str; 4]| {
        let got = same(tag, &base(more));
        let tail = got.len().saturating_sub(4);
        assert_eq!(got.get(tail..), Some(&want.map(String::from)[..]), "{tag}");
    };
    let kept = ["2|2|2", "4|4|4", "2|2|2", "4|4|4"];
    let new = ["1|2|2", "2|4|4", "1|2|2", "2|4|4"];
    ends("plain", copy, kept);
    ends(
        "with",
        "WITH q AS (SELECT 1) INSERT INTO x.d SELECT * FROM s
         WITH q AS (SELECT 1) INSERT INTO e SELECT * FROM s",
        new,
    );
    ends(
        "where",
        "INSERT INTO x.d SELECT * FROM s WHERE 1
         INSERT INTO e SELECT * FROM s WHERE 1",
        new,
    );
    // Triggers count only when the INSERT fires them.
    let on = |event: &str| {
        format!(
            "CREATE TRIGGER x.g AFTER {event} ON d BEGIN SELECT 1; END
             CREATE TEMP TRIGGER h AFTER {event} ON e BEGIN SELECT 1; END
             {copy}"
        )
    };
    ends("fires", &on("INSERT"), new);
    ends("silent", &on("UPDATE"), kept);
    #[cfg(feature = "pragma_settings")]
    ends("counted", &format!("PRAGMA count_changes=1\n{copy}"), new);
}

/// A table with no index gets new rowids. One with an INTEGER PRIMARY KEY
/// is copied whole while it has rows too, a conflict being an error.
#[test]
fn copies_into_tables_without_an_index() {
    same(
        "twice",
        &format!(
            "ATTACH '{{d}}/a.db' AS x
             CREATE TABLE s(a, b)
             CREATE TABLE x.d(a, b)
             INSERT INTO s {ROWS}
             DELETE FROM s WHERE a IN (1, 3)
             INSERT INTO x.d SELECT * FROM s
             INSERT INTO x.d SELECT * FROM s
             SELECT rowid, * FROM x.d
             CREATE TABLE k(a INTEGER PRIMARY KEY, b)
             CREATE TABLE x.k(a INTEGER PRIMARY KEY, b)
             INSERT INTO k {ROWS}
             INSERT INTO x.k VALUES (3, 'mine')
             INSERT INTO x.k SELECT * FROM main.k
             SELECT * FROM x.k
             BEGIN
             INSERT INTO x.k SELECT * FROM main.k WHERE a=1
             ROLLBACK
             INSERT OR REPLACE INTO x.k SELECT * FROM main.k AS z
             SELECT * FROM x.k"
        ),
    );
}

/// A foreign key that names the table does not stop a whole copy, and a
/// whole copy does not look at it: not at one that can't be used (when the
/// target need not be empty), nor to settle a deferred one. The table's own
/// keys do stop it.
#[test]
fn foreign_keys_and_whole_copies() {
    // The target, and the database it is in.
    for at in ["main", "x", "temp"] {
        let run = |tag: &str, d: &str, child: &str, copy: &str| {
            same(
                &format!("fk-{tag}-{at}"),
                &format!(
                    "ATTACH '{{d}}/a.db' AS x
                     PRAGMA foreign_keys=1
                     CREATE TABLE s(a, b UNIQUE)
                     INSERT INTO s {ROWS}
                     DELETE FROM s WHERE a IN (1, 3)
                     CREATE TABLE {at}.p(x PRIMARY KEY)
                     INSERT INTO {at}.p VALUES (2)
                     CREATE TABLE {at}.d({d})
                     CREATE TABLE {at}.c({child})
                     {copy}
                     SELECT 'rows'
                     SELECT rowid, * FROM {at}.d
                     INSERT INTO {at}.d VALUES (70, 70)
                     SELECT count(*) FROM {at}.d"
                ),
            )
        };
        let copy = format!("INSERT INTO {at}.d SELECT * FROM main.s");
        let kept = ["rows", "2|2|2", "4|4|4"].map(String::from);
        let got = run("parent", "a, b UNIQUE", "z REFERENCES d(b)", &copy);
        assert_eq!(got.get(..3), Some(&kept[..]));
        // `d(a)` has no unique index, so any other INSERT ... SELECT is an
        // error (a lone VALUES row is not).
        let got = run("unusable", "a, b", "z REFERENCES d(a)", &copy);
        assert_eq!(
            got.get(..3),
            Some(&["rows", "1|2|2", "2|4|4"].map(String::from)[..])
        );
        assert_eq!(got.last().map(String::as_str), Some("3"));
        // So is this one, prepared for a target that may turn out not to
        // be empty.
        let got = run("empty", "a, b UNIQUE", "z REFERENCES d(a)", &copy);
        assert_eq!(got.last().map(String::as_str), Some("1"));
        run(
            "deferred",
            "a, b UNIQUE",
            "z REFERENCES d(b) DEFERRABLE INITIALLY DEFERRED",
            &format!(
                "BEGIN
                 INSERT INTO {at}.c VALUES (2)
                 {copy}
                 COMMIT
                 ROLLBACK"
            ),
        );
        run(
            "rowid-key",
            "a INTEGER PRIMARY KEY, b",
            "z REFERENCES d DEFERRABLE INITIALLY DEFERRED",
            &format!(
                "CREATE TABLE k(a INTEGER PRIMARY KEY, b)
                 INSERT INTO k {ROWS}
                 BEGIN
                 INSERT INTO {at}.c VALUES (2)
                 INSERT INTO {at}.d SELECT * FROM k
                 COMMIT
                 ROLLBACK"
            ),
        );
        run("own", "a REFERENCES p, b UNIQUE", "z", &copy);
        run("missing", "a REFERENCES nope, b UNIQUE", "z", &copy);
        run(
            "off",
            "a REFERENCES p, b UNIQUE",
            "z",
            &format!("PRAGMA foreign_keys=0\n{copy}\nPRAGMA foreign_keys=1"),
        );
    }
}
