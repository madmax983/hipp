//! hipp-cli v0.17 differentials for an indexed column compared with a
//! scalar subquery: the affinity the comparison gives the index probe,
//! and the target loop of an UPDATE or DELETE. Each script runs over
//! stdin on hipp and on the pinned oracle in twin directories; the
//! output of every statement must be the same (a marker row before each
//! tells them apart), and so must which fail.

use std::path::{Path, PathBuf};
use std::process::Command;

fn hipp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hipp"))
}

fn oracle() -> PathBuf {
    if let Ok(p) = std::env::var("HIPP_ORACLE") {
        return PathBuf::from(p);
    }
    let pinned = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hipp-design/oracle/sqlite3");
    if pinned.exists() {
        return pinned;
    }
    PathBuf::from("/usr/bin/sqlite3")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17sub-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::canonicalize(&dir).expect("canonical dir")
}

fn run_stdin(bin: &Path, dir: &Path, input: &str) -> String {
    use std::io::Write;
    let mut child = Command::new(bin)
        .arg("main.db")
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("cli spawns");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("cli finishes");
    String::from_utf8_lossy(&out.stdout).replace(dir.to_string_lossy().as_ref(), "{d}")
}

fn integrity_ok(dir: &Path) {
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.extension().is_some_and(|x| x == "db") {
            let out = Command::new(oracle())
                .arg(&p)
                .arg("PRAGMA integrity_check;")
                .output()
                .expect("oracle");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "ok\n",
                "{}",
                p.display()
            );
        }
    }
}

/// Every line of `script` after a marker row: its output on hipp and on
/// the pin.
fn same(tag: &str, script: &[&str]) {
    let mut input = String::new();
    let mut stmts = Vec::new();
    for l in script.iter().flat_map(|s| s.lines()).map(str::trim) {
        if l.is_empty() {
            continue;
        }
        input.push_str(&format!(
            "SELECT '#~{}';\n{l}\nSELECT changes();\n",
            stmts.len()
        ));
        stmts.push(l);
    }
    let (h, o) = (temp_dir(&format!("{tag}-h")), temp_dir(&format!("{tag}-o")));
    let hipp = run_stdin(&hipp_bin(), &h, &input);
    let pin = run_stdin(&oracle(), &o, &input);
    let (mut a, mut b) = (hipp.split("#~"), pin.split("#~"));
    let mut bad = String::new();
    loop {
        match (a.next(), b.next()) {
            (None, None) => break,
            (x, y) if x == y => {}
            (x, y) => bad.push_str(&format!("hipp {x:?}\npin  {y:?}\n")),
        }
    }
    assert!(
        bad.is_empty(),
        "{tag}: statements differ:\n{bad}\n{stmts:#?}"
    );
    integrity_ok(&h);
}

/// Keys and subquery columns of every affinity, each key indexed.
const SETUP: &str = r#"
CREATE TABLE t(id INTEGER PRIMARY KEY, a, i INT, x TEXT, n TEXT COLLATE NOCASE);
INSERT INTO t(a,i,x,n) VALUES(1,1,1,1),('2',2,'2','2'),(2,2,2,2),('a','a','a','A'),(3,3,3,'a'),(NULL,NULL,NULL,NULL),(2.5,2.5,2.5,2.5),('3','3','3','3');
CREATE INDEX ta ON t(a); CREATE INDEX ti ON t(i); CREATE INDEX tx ON t(x); CREATE INDEX tn ON t(n);
CREATE TABLE m(k INTEGER PRIMARY KEY, v, i INT, x TEXT);
INSERT INTO m VALUES(1,2,2,2),(2,'2','2','2'),(3,'a','a','a'),(4,NULL,NULL,NULL),(5,2.5,2.5,2.5);
"#;

/// `key op (SELECT column)`: the subquery's column has its affinity in
/// the comparison, so an index on the key is probed with (or refused
/// for) the right value. hipp took the subquery as having none, and
/// `a = (SELECT i FROM m ...)` lost rows once `a` had an index.
#[test]
fn subquery_affinity_picks_the_index_probe() {
    let mut s = String::new();
    for key in ["a", "i", "x", "n", "id"] {
        for sub in ["v", "i", "x", "+i", "k", "CAST(v AS TEXT)"] {
            for k in 1..=5 {
                for op in ["=", ">", "IS"] {
                    s.push_str(&format!(
                        "SELECT id FROM t WHERE {key} {op} (SELECT {sub} FROM m WHERE k={k}) ORDER BY id;\n"
                    ));
                }
            }
            s.push_str(&format!(
                "EXPLAIN QUERY PLAN SELECT * FROM t WHERE {key} = (SELECT {sub} FROM m WHERE k=1);\n\
                 EXPLAIN QUERY PLAN DELETE FROM t WHERE {key} = (SELECT {sub} FROM m WHERE k=1);\n"
            ));
        }
    }
    same("aff", &[SETUP, &s]);
}

/// An UPDATE's or DELETE's WHERE compares an indexed column with an
/// uncorrelated subquery: the target is sought by the index, the
/// subquery read once before the first write. A correlated one scans.
#[test]
fn writes_seek_their_target_by_a_subquery() {
    same(
        "write",
        &[
            SETUP,
            r#"
CREATE TABLE log(id); CREATE TRIGGER tg AFTER DELETE ON t BEGIN INSERT INTO log VALUES(old.id); INSERT INTO m(v) VALUES(old.i + 100); END;
EXPLAIN QUERY PLAN DELETE FROM t WHERE i = (SELECT max(i) FROM m WHERE k < 3);
EXPLAIN QUERY PLAN DELETE FROM t WHERE i > (SELECT min(k) FROM m);
EXPLAIN QUERY PLAN DELETE FROM t WHERE id = (SELECT max(k) FROM m);
EXPLAIN QUERY PLAN DELETE FROM t WHERE id = (SELECT m.k FROM m WHERE m.k = t.i);
EXPLAIN QUERY PLAN UPDATE t SET a = 9 WHERE x = (SELECT x FROM m WHERE k = 1) AND i = 2;
EXPLAIN QUERY PLAN UPDATE t SET i = i + 1 WHERE i = (SELECT max(i) - 1 FROM t WHERE i < 4);
EXPLAIN QUERY PLAN UPDATE t SET a = (SELECT count(*) FROM m) WHERE i = (SELECT 2) RETURNING id;
EXPLAIN QUERY PLAN DELETE FROM t WHERE i = (SELECT 1) OR x = (SELECT 'a');
UPDATE t SET i = i + 1 WHERE i = (SELECT max(i) - 1 FROM t WHERE i < 4);
SELECT id, i FROM t;
UPDATE t SET a = (SELECT count(*) FROM m) WHERE x = (SELECT x FROM m WHERE k = 1) RETURNING id, a;
UPDATE t SET a = 7 WHERE id = (SELECT m.k FROM m WHERE m.k = t.i);
SELECT id, a FROM t;
DELETE FROM t WHERE i > (SELECT max(k) - 3 FROM m) AND i < 50;
SELECT * FROM log; SELECT * FROM m; SELECT id FROM t;
DELETE FROM t WHERE x = (SELECT 'a') OR i = (SELECT 1);
SELECT * FROM log; SELECT id FROM t;
DELETE FROM t WHERE i = (SELECT abs(-9223372036854775808));
UPDATE t SET a = 1 WHERE i = (SELECT v FROM m WHERE k = 99);
SELECT * FROM t;
ATTACH 'aux.db' AS aux; CREATE TABLE aux.u(p, q INT); CREATE INDEX aux.uq ON u(q); INSERT INTO aux.u VALUES('x',1),('y',2),('z',3);
UPDATE aux.u SET p = 'w' WHERE q = (SELECT max(q) FROM aux.u);
DELETE FROM aux.u WHERE q = (SELECT min(k) FROM m);
SELECT * FROM aux.u;
"#,
        ],
    );
}

/// `changes()` after EXPLAIN QUERY PLAN of a write is 0 (`same` reads
/// it after every statement), wherever the write is routed; after that
/// of a query or DDL it is the last write's.
#[test]
fn changes_after_explain() {
    let mut s =
        String::from("ATTACH ':memory:' AS aux; CREATE TABLE aux.u(a); CREATE TEMP TABLE tt(a);\n");
    for q in [
        "SELECT * FROM t",
        "DELETE FROM t",
        "INSERT INTO m(v) VALUES(5)",
        "UPDATE t SET a = 1 RETURNING a",
        "CREATE TABLE q AS SELECT * FROM t",
        "WITH q AS (SELECT 1) DELETE FROM t WHERE a IN q",
        "DELETE FROM tt",
        "INSERT INTO tt SELECT a FROM t",
        "DELETE FROM u",
        "UPDATE aux.u SET a = (SELECT max(k) FROM m)",
        "SELECT * FROM u",
    ] {
        s.push_str(&format!(
            "INSERT INTO m(v) VALUES(1),(2);\nEXPLAIN QUERY PLAN {q};\nSELECT total_changes();\n"
        ));
    }
    same("changes", &[SETUP, &s]);
}

/// A DELETE with no WHERE clears the table whole and has no plan,
/// unless a trigger, RETURNING or a foreign key needs its rows.
#[test]
fn delete_of_every_row_has_no_loop() {
    same(
        "clear",
        &[
            SETUP,
            r"
CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;
CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(r REFERENCES p);
EXPLAIN QUERY PLAN DELETE FROM t;
EXPLAIN QUERY PLAN DELETE FROM t INDEXED BY ti;
EXPLAIN QUERY PLAN DELETE FROM t WHERE 1;
EXPLAIN QUERY PLAN DELETE FROM t RETURNING id;
EXPLAIN QUERY PLAN DELETE FROM w;
EXPLAIN QUERY PLAN DELETE FROM p;
PRAGMA foreign_keys = ON;
EXPLAIN QUERY PLAN DELETE FROM p;
EXPLAIN QUERY PLAN DELETE FROM c;
CREATE TRIGGER tg AFTER DELETE ON t BEGIN SELECT 1; END;
EXPLAIN QUERY PLAN DELETE FROM t;
CREATE TEMP TRIGGER ttg AFTER DELETE ON w BEGIN SELECT 1; END;
EXPLAIN QUERY PLAN DELETE FROM w;
",
        ],
    );
}
