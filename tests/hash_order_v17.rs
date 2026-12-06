//! v0.17 (#66): file bytes and schema walk order as the pin's.
//!
//! - A fresh file's first commit writes change counter 1 (bytes 24-27
//!   and 92-95), as the pin's: hipp's new page 1 used to start at 1, so
//!   every later commit was one ahead.
//! - `ANALYZE` (its `sqlite_stat1` rows) and `PRAGMA table_list` walk
//!   the schema in the order of the pin's schema hash table (hash.c),
//!   which hipp replays; it used to take newest first, which is that
//!   walk only while the table has no buckets (up to four objects).
//!
//! Each check runs the same statements on hipp (a file) and on the
//! oracle, and compares.

#![cfg(all(feature = "sql", feature = "std"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step, Value};

/// Run `stmts` on a hipp file at `path`, one statement at a time; the
/// rows of the last one in the CLI's list rendering (integers, text and
/// NULL).
fn hipp_run(path: &std::path::Path, stmts: &[String]) -> Vec<String> {
    block_on(async {
        let mut db = Connection::open(FileStorage::open(path).expect("fs open"), Config::default())
            .await
            .expect("open");
        let mut rows = Vec::new();
        for s in stmts {
            rows.clear();
            let mut q = db.prepare(s).await.unwrap_or_else(|e| panic!("{s}: {e:?}"));
            while q.step().await.unwrap_or_else(|e| panic!("{s}: {e:?}")) == Step::Row {
                let cols: Vec<String> = (0..q.column_count())
                    .map(|i| match q.column_value(i) {
                        Some(Value::Integer(v)) => v.to_string(),
                        Some(Value::Text(b)) => String::from_utf8_lossy(b).into_owned(),
                        _ => String::new(),
                    })
                    .collect();
                rows.push(cols.join("|"));
            }
        }
        rows
    })
}

/// The oracle's output for `sql` against `path` (list mode).
fn oracle_run(path: &std::path::Path, sql: &str) -> Vec<String> {
    common::cli(path, sql).lines().map(str::to_string).collect()
}

/// A schema of `n` tables (each with an index and two rows) and every
/// seventh object a view, under names of varied lengths and case.
fn schema(n: usize) -> Vec<String> {
    let letters = ["", "A", "bq", "Xyz_", "zz9", "Qr", "mNoP", "t"];
    let mut out = Vec::new();
    for i in 0..n {
        let name = format!("T{i}{}", letters[(i * 5 + 3) % letters.len()]);
        if i % 7 == 3 {
            out.push(format!("CREATE VIEW {name} AS SELECT {i}"));
        } else {
            out.push(format!("CREATE TABLE {name}(x)"));
            out.push(format!("CREATE INDEX {name}_i ON {name}(x)"));
            out.push(format!("INSERT INTO {name} VALUES ({i}), (2)"));
        }
    }
    out
}

#[test]
fn a_fresh_files_change_counter_is_the_pins() {
    let stmts: Vec<String> = ["CREATE TABLE t(a)", "INSERT INTO t VALUES (1)"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let h = common::temp_db("v17-hash-counter-h");
    let o = common::temp_db("v17-hash-counter-o");
    hipp_run(&h, &stmts);
    for s in &stmts {
        common::cli(&o, s);
    }
    let (hb, ob) = (
        std::fs::read(&h).expect("hipp file"),
        std::fs::read(&o).expect("oracle file"),
    );
    assert_eq!(hb[24..28], [0, 0, 0, 2], "two commits: counter 2");
    assert_eq!(hb[24..28], ob[24..28], "change counter");
    assert_eq!(hb[92..96], ob[92..96], "version-valid-for");
    if common::oracle_is_pinned() {
        assert_eq!(hb, ob, "the whole file");
    }
}

#[test]
fn analyze_and_table_list_walk_the_pins_hash_table() {
    // 4 objects: no buckets yet; 12: 15 buckets; 40 and 150: past the
    // 64-bucket cap.
    for n in [4, 12, 40, 150] {
        let mut stmts = schema(n);
        stmts.push("ANALYZE".to_string());
        let h = common::temp_db(&format!("v17-hash-{n}-h"));
        let o = common::temp_db(&format!("v17-hash-{n}-o"));
        hipp_run(&h, &stmts);
        common::cli(&o, &(stmts.join(";\n") + ";"));
        for q in [
            "SELECT rowid, tbl, idx FROM sqlite_stat1",
            "SELECT name, type FROM pragma_table_list WHERE schema = 'main'",
        ] {
            let got = hipp_run(&h, &[q.to_string()]);
            let want = oracle_run(&o, &format!("{q};"));
            assert_eq!(got, want, "{n} objects: {q}");
        }
    }
}

#[test]
fn a_reopened_file_walks_the_same_order() {
    let h = common::temp_db("v17-hash-reopen-h");
    let mut stmts = schema(30);
    hipp_run(&h, &stmts);
    // A second connection loads the schema from the file, as the pin's
    // does: the same walk.
    stmts.clear();
    stmts.push("ANALYZE".to_string());
    hipp_run(&h, &stmts);
    let got = hipp_run(
        &h,
        &["SELECT tbl FROM sqlite_stat1 ORDER BY rowid".to_string()],
    );
    let want = oracle_run(&h, "SELECT tbl FROM sqlite_stat1 ORDER BY rowid;");
    assert_eq!(got, want);
    let o = common::temp_db("v17-hash-reopen-o");
    common::cli(&o, &(schema(30).join(";\n") + ";"));
    common::cli(&o, "ANALYZE;");
    assert_eq!(
        want,
        oracle_run(&o, "SELECT tbl FROM sqlite_stat1 ORDER BY rowid;")
    );
}
