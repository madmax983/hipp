//! hipp-cli v0.17 (leaf `planner`): index choices of single tables and
//! WITHOUT ROWID tables, byte-for-byte the pin's stdout.
//!
//! - A WITHOUT ROWID table's secondary index is searched on the PRIMARY
//!   KEY columns it ends with, not only on its own.
//! - `a = 1 AND b = a` searches an index on b (constant propagation and
//!   `WO_EQUIV` for a lone table; the latter in UPDATE and DELETE too).
//! - A DISTINCT that cannot find duplicates costs nothing
//!   (`isDistinctRedundant`), and a UNIQUE key under IS is one row.
//! - Indexes are considered in the pin's list order, REPLACE ones last.
//!
//! Plans come from EXPLAIN QUERY PLAN; the rows are in the pin's order.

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

fn temp_db(tag: &str) -> PathBuf {
    let dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17pg-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("test.db")
}

/// A script on stdin: stdout and stderr.
fn run_stdin(bin: &Path, db: &Path, input: &str) -> (String, String) {
    use std::io::Write;
    let mut child = Command::new(bin)
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("cli spawns");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("cli finishes");
    (
        String::from_utf8(out.stdout).expect("utf8 stdout"),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// `setup` then `script`, each engine on its own fresh file: stdout
/// identical and nothing on stderr.
fn same(tag: &str, setup: &str, script: &str) {
    let h = temp_db(&format!("{tag}-h"));
    let o = temp_db(&format!("{tag}-o"));
    let input = format!("{setup}\n{script}");
    let (a, ae) = run_stdin(&oracle(), &o, &input);
    let (b, be) = run_stdin(&hipp_bin(), &h, &input);
    assert_eq!(b, a, "script:\n{input}");
    assert!(ae.is_empty(), "pin stderr {ae}: {input}");
    assert!(be.is_empty(), "hipp stderr {be}: {input}");
}

/// Each query's plan, then its rows.
fn both(queries: &[&str]) -> String {
    let mut out = String::new();
    for q in queries {
        out.push_str(&format!("EXPLAIN QUERY PLAN {q};\n{q};\n"));
    }
    out
}

const WR: &str = "
CREATE TABLE w(a INTEGER, b INTEGER, c, d TEXT, e, PRIMARY KEY(c, a)) WITHOUT ROWID;
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<60)
  INSERT INTO w SELECT i%7, i%5, i/3, 'd'||(i%4), i%3 FROM n;
";

#[test]
fn a_without_rowid_index_is_searched_on_its_primary_key_columns() {
    let queries = [
        "SELECT * FROM w WHERE b=3 AND c=4",
        "SELECT * FROM w WHERE b=3 AND c=4 AND a=0",
        "SELECT * FROM w WHERE b=3 AND c>4 AND c<12",
        "SELECT * FROM w WHERE b=3 AND c=4 AND a>1",
        "SELECT * FROM w WHERE b=3 AND c BETWEEN 2 AND 9 ORDER BY c DESC",
        "SELECT * FROM w WHERE b=3 AND c IN (1,4,7,11)",
        "SELECT * FROM w WHERE b IN (1,3) AND c IN (1,4) AND a>0",
        "SELECT * FROM w WHERE b=3 ORDER BY c, a",
        "SELECT * FROM w WHERE b=3 ORDER BY c DESC, a DESC",
        "SELECT * FROM w WHERE b=3 AND c=NULL",
        "SELECT * FROM w WHERE b IS NULL AND c>1",
        "SELECT count(*), min(c) FROM w WHERE b=2 AND c>5",
        "SELECT x.b, w.e FROM w AS x JOIN w ON w.b=x.b AND w.c=x.c WHERE x.a=2",
    ];
    for (tag, index) in [
        ("plain", "CREATE INDEX wb ON w(b);"),
        ("desc", "CREATE INDEX wb ON w(b DESC);"),
        ("two", "CREATE INDEX wb ON w(b, d COLLATE NOCASE);"),
        ("key", "CREATE INDEX wb ON w(b, a);"),
        ("partial", "CREATE INDEX wb ON w(b) WHERE b=3;"),
        ("expr", "CREATE INDEX wb ON w(b, e+1);"),
    ] {
        for key in ["PRIMARY KEY(c, a)", "PRIMARY KEY(c DESC, a)"] {
            let desc = if key.contains("DESC") { "-d" } else { "" };
            let setup = format!("{}{index}", WR.replace("PRIMARY KEY(c, a)", key));
            same(&format!("sfx-{tag}{desc}"), &setup, &both(&queries));
        }
    }
}

#[test]
fn a_primary_key_column_keeps_its_own_collation_in_the_index() {
    let setup = "
CREATE TABLE w(k TEXT COLLATE NOCASE, b, v, PRIMARY KEY(k)) WITHOUT ROWID;
CREATE INDEX wb ON w(b);
INSERT INTO w VALUES('Ab',1,1),('b',1,2),('C',1,3),('aC',2,4),('D',2,5);
CREATE TABLE u(k TEXT, b, v, PRIMARY KEY(k COLLATE NOCASE)) WITHOUT ROWID;
CREATE UNIQUE INDEX ub ON u(b, v);
INSERT INTO u SELECT * FROM w;";
    let queries = [
        "SELECT * FROM w WHERE b=1 AND k='AB'",
        "SELECT * FROM w WHERE b=1 AND k>'B'",
        "SELECT * FROM w WHERE b=1 AND k='AB' COLLATE BINARY",
        "SELECT * FROM w WHERE b=1 ORDER BY k",
        "SELECT * FROM w WHERE b=1 ORDER BY k COLLATE BINARY",
        "SELECT * FROM u WHERE b=1 AND v=1 AND k='AB'",
        "SELECT * FROM u WHERE b=1 AND v=1 AND k='AB' COLLATE NOCASE",
        "SELECT * FROM u WHERE b=1 AND v=1 ORDER BY k COLLATE NOCASE",
    ];
    same("coll", setup, &both(&queries));
}

#[test]
fn writes_through_the_primary_key_columns_change_the_pins_rows() {
    let setup = format!("{WR}CREATE INDEX wb ON w(b);");
    let mut script = String::new();
    for q in [
        "UPDATE w SET e=99 WHERE b=3 AND c>4",
        "UPDATE w SET b=b+1 WHERE b=3 AND c>2",
        "UPDATE w SET c=c+100 WHERE b=4 AND c<9",
        "DELETE FROM w WHERE b=4 AND c>104",
        "DELETE FROM w WHERE b=1 AND c=2",
    ] {
        script.push_str(&format!(
            "EXPLAIN QUERY PLAN {q};\n{q};\nSELECT changes();\nSELECT * FROM w;\n"
        ));
    }
    script.push_str("PRAGMA integrity_check;\n");
    same("write", &setup, &script);
}

/// COVERING on UPDATE and DELETE: an index that holds every column, or a
/// one-row lookup that needs no other.
#[test]
fn a_write_names_a_covering_index_where_the_pin_does() {
    for (tag, more) in [("part", ""), ("whole", ", e")] {
        let setup = format!("{WR}CREATE INDEX w0 ON w(d DESC, b DESC{more});");
        let mut script = String::new();
        for w in ["b=3", "d='d3'", "d='d3' AND b=1", "d='d3' AND a=1"] {
            for s in ["e=1", "b=b+1", "a=a+1", "d='d1'"] {
                script.push_str(&format!(
                    "EXPLAIN QUERY PLAN UPDATE w INDEXED BY w0 SET {s} WHERE {w};\n"
                ));
            }
            script.push_str(&format!(
                "EXPLAIN QUERY PLAN DELETE FROM w INDEXED BY w0 WHERE {w};\n"
            ));
        }
        same(&format!("cover-{tag}"), &setup, &script);
    }
}

#[test]
fn a_lone_table_uses_its_equal_columns() {
    let setup = "
CREATE TABLE t(a INTEGER, b INTEGER, c, d TEXT);
CREATE INDEX tb ON t(b);
CREATE TABLE w(a INTEGER, b INTEGER, c, PRIMARY KEY(c, a)) WITHOUT ROWID;
CREATE INDEX wb ON w(b);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<40)
  INSERT INTO t SELECT i%4, i%6, i%3, i%5 FROM n;
INSERT INTO w SELECT a, b, rowid FROM t;";
    let reads = [
        "SELECT * FROM t WHERE a=1 AND b=a",
        "SELECT * FROM t WHERE a=b AND a=1",
        "SELECT * FROM t WHERE a=b AND a>2",
        "SELECT * FROM t WHERE a=1 AND b>a",
        "SELECT * FROM t WHERE a=1 AND a=2 AND b=a",
        "SELECT * FROM t WHERE a=1 AND a=1 AND b=a",
        "SELECT * FROM t WHERE a=1 AND b=b",
        "SELECT * FROM t WHERE c=1 AND b=c",
        "SELECT * FROM t WHERE c=1 AND b=c AND a IN (SELECT b FROM w)",
        "SELECT * FROM t WHERE d=1 AND b=d",
        "SELECT * FROM t WHERE b=1 AND b IN (SELECT a FROM w) ORDER BY a",
        "SELECT * FROM w WHERE a=1 AND b=a",
        "SELECT count(*) FROM w WHERE a=b AND a=1",
    ];
    let mut script = both(&reads);
    for q in [
        "UPDATE t SET c=9 WHERE a=1 AND b=a",
        "UPDATE t SET c=8 WHERE a=1 AND b>a",
        "DELETE FROM t WHERE a=b AND a=1",
        "DELETE FROM w WHERE a=1 AND b=a",
    ] {
        script.push_str(&format!(
            "EXPLAIN QUERY PLAN {q};\n{q};\nSELECT changes();\n"
        ));
    }
    script.push_str("SELECT * FROM t;\nSELECT * FROM w;\n");
    same("equal", setup, &script);
}

#[test]
fn a_redundant_distinct_and_one_row_lookups() {
    let setup = "
CREATE TABLE w(a INTEGER, b INTEGER, c, d TEXT, PRIMARY KEY(a, c)) WITHOUT ROWID;
CREATE TABLE r(a INTEGER NOT NULL, b INTEGER, c NOT NULL, d TEXT, UNIQUE(a, c));
CREATE TABLE o(i INTEGER PRIMARY KEY, j);
CREATE TABLE n(c UNIQUE NOT NULL, d);
CREATE TABLE m(c UNIQUE, d);
INSERT INTO w VALUES(1,2,1,'x'),(1,3,2,'y'),(2,1,1,'z'),(3,2,2,'x');
INSERT INTO r SELECT * FROM w;
INSERT INTO o VALUES(1,2),(2,1),(3,2);
INSERT INTO n VALUES(1,'a'),(2,'b'),(3,'c');
INSERT INTO m VALUES(1,'a'),(NULL,'b'),(NULL,'c');";
    same(
        "distinct",
        setup,
        &both(&[
            "SELECT DISTINCT * FROM w ORDER BY d",
            "SELECT DISTINCT * FROM r ORDER BY d",
            "SELECT DISTINCT a, c FROM w ORDER BY c",
            "SELECT DISTINCT a FROM r WHERE c=1 ORDER BY a DESC",
            "SELECT DISTINCT b, d FROM w WHERE a=1 AND c=2",
            "SELECT DISTINCT b, d FROM w WHERE a=1 AND c>0",
            "SELECT DISTINCT * FROM w JOIN o ON i=w.b",
            "SELECT DISTINCT o.i, x.a, x.c FROM o JOIN w AS x ON x.a=o.j",
            "SELECT DISTINCT b FROM w WHERE a IN (1,2) AND c IN (1,2)",
            "SELECT * FROM n WHERE c IS 2 ORDER BY d",
            "SELECT * FROM m WHERE c IS NULL ORDER BY d DESC",
            "SELECT * FROM w WHERE a IS 1 AND c IS 1 ORDER BY d",
        ]),
    );
}

/// `pTab->pIndex` holds the ON CONFLICT REPLACE indexes last.
#[test]
fn replace_indexes_come_last() {
    let setup = "
CREATE TABLE t(a UNIQUE ON CONFLICT REPLACE, b UNIQUE, c UNIQUE ON CONFLICT REPLACE, d);
CREATE INDEX td ON t(d);
CREATE TABLE w(a, b UNIQUE ON CONFLICT REPLACE, c UNIQUE, PRIMARY KEY(a) ON CONFLICT REPLACE) WITHOUT ROWID;
INSERT INTO t VALUES(1,1,1,1),(2,2,2,2);
INSERT INTO w VALUES(1,1,1),(2,2,2);";
    let script = format!(
        "PRAGMA index_list(t);\nPRAGMA index_list(w);\n{}",
        both(&[
            "SELECT * FROM t WHERE a=1 AND b=1 AND c=1 AND d=1",
            "SELECT * FROM t WHERE a>1 AND b>1 AND c>1",
            "SELECT count(*) FROM t",
            "SELECT count(*) FROM w",
            "SELECT * FROM w WHERE b=1 AND c=1",
        ])
    );
    same("replace", setup, &script);
}

/// A WHERE term is tested after the last RIGHT JOIN's loop.
#[test]
fn a_where_subquery_beside_a_right_join_follows_its_loop() {
    same(
        "right",
        "
CREATE TABLE t(a, b, c); CREATE TABLE u(a, b);
INSERT INTO t VALUES(1,1,1),(2,2,2),(3,1,NULL); INSERT INTO u VALUES(1,1),(3,2),(4,1);",
        &both(&[
            "SELECT * FROM t RIGHT JOIN u ON u.a=t.a WHERE coalesce(t.b,1) IN (SELECT b FROM u)",
            "SELECT * FROM t RIGHT JOIN u ON u.a=t.a AND u.b=1 WHERE t.b IS NOT (SELECT max(b) FROM u)",
        ]),
    );
}
