//! Access paths read a row at a time (`session::xindex::Walk`),
//! against the pinned oracle (SQLite 3.54.1): the first loop of a
//! SELECT walks its index or rowid range as the rows are asked for,
//! forwards or backwards, so a LIMIT, a met ORDER BY or a min() /
//! max() ends the walk early.
//!
//! - Every combination of a range, its ends' operators, a direction and
//!   the place of the NULLs, over ascending and descending indexes of
//!   several levels, a WITHOUT ROWID table and rowid ranges, with and
//!   without a LIMIT.
//! - The pages read: a query for a few rows reads a few pages, however
//!   large the table.

#![cfg(all(feature = "planner", feature = "std", feature = "without_rowid"))]

mod common;
#[allow(dead_code)]
#[path = "common/pair.rs"]
mod pair;

use std::cell::Cell;
use std::rc::Rc;

use hipp::storage::{Sidecar, block_on};
use hipp::{Config, Connection, FileStorage, Step, Storage};

/// Small pages, so the trees have interior pages of several levels;
/// repeated keys, NULLs and mixed types.
fn fixture(rows: i64, tail: &str) -> Vec<String> {
    let mut s = vec!["PRAGMA page_size = 512".to_string()];
    s.push(format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g, k, s TEXT COLLATE NOCASE){tail}"
    ));
    s.push("CREATE INDEX t_k ON t(k)".into());
    s.push("CREATE INDEX t_gk ON t(g, k DESC)".into());
    s.push("CREATE INDEX t_s ON t(s DESC)".into());
    s.push("BEGIN".into());
    for i in 1..=rows {
        let k = match i % 11 {
            0 => "NULL".to_string(),
            1 => format!("'t{}'", i % 7),
            2 => format!("{}.5", i * 37 % 200),
            _ => (i * 37 % 200).to_string(),
        };
        let pad = "x".repeat(usize::try_from(i % 5 * 9).expect("small"));
        let s_ = if i % 2 == 0 { "ab" } else { "AB" };
        s.push(format!(
            "INSERT INTO t VALUES({}, {}, {k}, '{s_}{}{pad}')",
            i * 3 - 50,
            i % 6,
            i % 40
        ));
    }
    // Holes: whole pages of rows gone.
    s.push(format!(
        "DELETE FROM t WHERE id BETWEEN {} AND {}",
        rows,
        rows + rows / 4
    ));
    s.push("COMMIT".into());
    s
}

fn queries() -> Vec<String> {
    let mut q = Vec::new();
    for limit in ["", " LIMIT 1", " LIMIT 7 OFFSET 3"] {
        for dir in ["", " DESC"] {
            for lo in ["", ">", ">="] {
                for hi in ["", "<", "<="] {
                    let range = |c: &str, a: &str, b: &str| {
                        let mut w = String::from("1");
                        if !lo.is_empty() {
                            w.push_str(&format!(" AND {c} {lo} {a}"));
                        }
                        if !hi.is_empty() {
                            w.push_str(&format!(" AND {c} {hi} {b}"));
                        }
                        w
                    };
                    q.push(format!(
                        "SELECT * FROM t WHERE {} ORDER BY id{dir}{limit}",
                        range("id", "40", "700")
                    ));
                    q.push(format!(
                        "SELECT id, k FROM t WHERE {} ORDER BY k{dir}, id{dir}{limit}",
                        range("k", "37", "148")
                    ));
                    q.push(format!(
                        "SELECT s, id FROM t WHERE {} ORDER BY s{dir}, id{limit}",
                        range("s", "'aB12'", "'Ab30x'")
                    ));
                    for g in ["g = 3", "g IN (4, 1, 9)"] {
                        q.push(format!(
                            "SELECT g, k, id FROM t WHERE {g} AND {} ORDER BY g, k{dir}, id{limit}",
                            range("k", "37", "148")
                        ));
                    }
                }
            }
            for nulls in ["FIRST", "LAST"] {
                q.push(format!(
                    "SELECT k, id FROM t ORDER BY k{dir} NULLS {nulls}, id{limit}"
                ));
                q.push(format!(
                    "SELECT k, id FROM t WHERE g = 2 ORDER BY k{dir} NULLS {nulls}, id{limit}"
                ));
                q.push(format!(
                    "SELECT k FROM t ORDER BY k{dir} NULLS {nulls}{limit}"
                ));
            }
        }
    }
    for f in ["min", "max"] {
        for c in ["id", "k", "s", "g"] {
            for w in [
                "1",
                "g = 5",
                "k IS NULL",
                "k > 100",
                "k < 100",
                "id < 0",
                "id > 1000000",
                "id % 7 = 3",
                "g = 77",
            ] {
                q.push(format!("SELECT {f}({c}) FROM t WHERE {w}"));
                q.push(format!("SELECT 1, (SELECT {f}({c}) FROM t WHERE {w})"));
            }
        }
    }
    q
}

#[test]
fn walks_answer_as_sqlite() {
    for (tag, rows, tail) in [
        ("rowid", 900, ""),
        ("clustered", 300, " WITHOUT ROWID"),
        ("empty", 0, ""),
    ] {
        let mut s = fixture(rows, tail);
        s.extend(queries());
        pair::same(&format!("walk-{tag}"), &s);
    }
}

/// A file whose reads are counted.
struct Counted {
    fs: FileStorage,
    reads: Rc<Cell<usize>>,
}

impl Storage for Counted {
    type Error = <FileStorage as Storage>::Error;
    type Sidecar = <FileStorage as Storage>::Sidecar;

    async fn len(&self) -> Result<u64, Self::Error> {
        self.fs.len().await
    }
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.reads.set(self.reads.get() + 1);
        self.fs.read_at(offset, buf).await
    }
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), Self::Error> {
        self.fs.write_at(offset, buf).await
    }
    async fn set_len(&mut self, len: u64) -> Result<(), Self::Error> {
        self.fs.set_len(len).await
    }
    async fn sync(&mut self) -> Result<(), Self::Error> {
        self.fs.sync().await
    }
    async fn sidecar(&mut self, kind: Sidecar) -> Result<Self::Sidecar, Self::Error> {
        self.fs.sidecar(kind).await
    }
}

#[test]
fn a_few_rows_read_a_few_pages() {
    let path = common::temp_db("walk-pages");
    for a in pair::hipp_run(&path, &fixture(3000, "")) {
        assert_eq!(a.1, None);
    }
    let pages = std::fs::metadata(&path).expect("file").len() / 512;
    assert!(pages > 500, "{pages}");
    for sql in [
        "SELECT max(id) FROM t",
        "SELECT min(id) FROM t",
        "SELECT max(k) FROM t",
        "SELECT min(k) FROM t",
        "SELECT (SELECT max(id) FROM t)",
        "SELECT * FROM t ORDER BY id DESC LIMIT 5",
        "SELECT * FROM t WHERE id > 1000 ORDER BY id LIMIT 5",
        "SELECT * FROM t WHERE k < 100 ORDER BY k DESC LIMIT 5",
        "SELECT * FROM t WHERE k > 100 ORDER BY k LIMIT 5",
        "SELECT k FROM t WHERE g = 3 ORDER BY k LIMIT 5",
        "SELECT k FROM t ORDER BY k DESC NULLS FIRST LIMIT 5",
    ] {
        let reads = Rc::new(Cell::new(0));
        let n = block_on(async {
            let fs = FileStorage::open(&path).expect("fs open");
            let st = Counted {
                fs,
                reads: Rc::clone(&reads),
            };
            #[cfg(feature = "vm")]
            let cfg = Config::default().vm_off(true);
            #[cfg(not(feature = "vm"))]
            let cfg = Config::default();
            let mut db = Connection::open(st, cfg).await.expect("open");
            let mut q = db.prepare(sql).await.expect("prepare");
            let mut n = 0;
            while q.step().await.expect("step") == Step::Row {
                n += 1;
            }
            n
        });
        assert!(n > 0, "{sql}");
        assert!(reads.get() < 40, "{sql}: {} reads", reads.get());
    }
}
