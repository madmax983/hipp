//! Several connections on one database file (`locking`, issue #67,
//! ADR 0012): hipp beside live SQLite 3.54.1 processes and beside
//! other hipp connections. A file lock belongs to one opening of the
//! file, so two connections here exclude each other exactly as two
//! processes do; `processes_*` uses real ones as well.

#![cfg(feature = "locking")]

mod common;

use common::{cli, oracle, temp_db};
use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A live `sqlite3` shell.
struct Pin {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Pin {
    fn open(db: &Path) -> Pin {
        let mut child = Command::new("sh")
            .args(["-c", "exec \"$0\" -batch \"$1\" 2>&1"])
            .arg(oracle())
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("oracle");
        let out = BufReader::new(child.stdout.take().expect("stdout"));
        let mut pin = Pin { child, out };
        // The shell reads the schema as it starts, under a lock that a
        // commit of the test could meet: wait until it is done.
        pin.run("");
        pin
    }

    /// Run `sql`; its rows joined by ` / `, an error as `ERR: message`.
    fn run(&mut self, sql: &str) -> String {
        let w = self.child.stdin.as_mut().expect("stdin");
        writeln!(w, "{sql}\n.print =end=").expect("write");
        w.flush().expect("flush");
        let mut lines = Vec::new();
        loop {
            let mut l = String::new();
            assert_ne!(self.out.read_line(&mut l).expect("read"), 0, "pin exited");
            let l = l.trim_end();
            if l == "=end=" {
                return lines.join(" / ");
            }
            lines.push(match l.split_once(" near line ") {
                Some((_, m)) => {
                    let m = m.split_once(": ").map_or(m, |x| x.1);
                    let m = m
                        .strip_suffix(')')
                        .and_then(|m| m.rsplit_once(" ("))
                        .map_or(m, |x| x.0);
                    format!("ERR: {m}")
                }
                None => l.to_string(),
            });
        }
    }

    fn quit(mut self) {
        drop(self.child.stdin.take());
        self.child.wait().expect("exit");
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A hipp connection with the same interface.
struct Hipp(Connection<FileStorage>);

impl Hipp {
    fn open(db: &Path) -> Hipp {
        Hipp(
            block_on(Connection::open(
                FileStorage::open(db).expect("file"),
                Config::default(),
            ))
            .expect("open"),
        )
    }

    fn run(&mut self, sql: &str) -> String {
        block_on(async {
            let mut lines = Vec::new();
            for s in sql.split_inclusive(';') {
                if s.trim().is_empty() {
                    continue;
                }
                let r = async {
                    let mut st = self.0.prepare(s).await.map_err(|_| ())?;
                    while st.step().await.map_err(|_| ())? == Step::Row {
                        let row: Vec<String> = (0..st.column_count())
                            .map(|i| {
                                let b = st.column_value(i).expect("column");
                                match b {
                                    hipp::Value::Null => String::new(),
                                    hipp::Value::Integer(n) => n.to_string(),
                                    hipp::Value::Real(x) => x.to_string(),
                                    hipp::Value::Text(t) => String::from_utf8_lossy(t).into_owned(),
                                    hipp::Value::Blob(b) => format!("{b:?}"),
                                }
                            })
                            .collect();
                        lines.push(row.join("|"));
                    }
                    Ok::<(), ()>(())
                }
                .await;
                if r.is_err() {
                    lines.push(format!("ERR: {}", self.0.error_message()));
                }
            }
            lines.join(" / ")
        })
    }

    fn close(self) {
        block_on(self.0.close()).expect("close");
    }
}

/// Which engine a side of a script is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Eng {
    Pin,
    Hipp,
}

enum Side {
    Pin(Pin),
    Hipp(Box<Hipp>),
}

impl Side {
    fn open(e: Eng, db: &Path) -> Side {
        match e {
            Eng::Pin => Side::Pin(Pin::open(db)),
            Eng::Hipp => Side::Hipp(Box::new(Hipp::open(db))),
        }
    }
    fn run(&mut self, sql: &str) -> String {
        match self {
            Side::Pin(p) => p.run(sql),
            Side::Hipp(h) => h.run(sql),
        }
    }
    fn close(self) {
        match self {
            Side::Pin(p) => p.quit(),
            Side::Hipp(h) => h.close(),
        }
    }
}

fn exists(db: &Path, suffix: &str) -> bool {
    PathBuf::from(format!("{}{suffix}", db.display())).exists()
}

/// Play `script`, lines of `<side>: <sql>` (sides `a`, `b`, `c`;
/// `<side>: close` ends one, a later line reopens it), with the sides
/// on `engines`, and return the transcript.
fn play(tag: &str, script: &str, engines: [Eng; 3]) -> Vec<String> {
    let db = temp_db(&format!("locking-{tag}-{engines:?}").replace([' ', '[', ']', ','], ""));
    let mut sides: [Option<Side>; 3] = [None, None, None];
    let mut out = Vec::new();
    for line in script.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (who, sql) = line.split_once(": ").expect("side");
        if who == "files" {
            // Which side files are there.
            let f: Vec<&str> = ["-journal", "-wal", "-shm"]
                .into_iter()
                .filter(|s| exists(&db, s))
                .collect();
            let len = std::fs::metadata(&db).map_or(0, |m| m.len());
            out.push(format!("files = {} {}", len > 0, f.join(" ")));
            continue;
        }
        let i = usize::from(who.as_bytes()[0] - b'a');
        if sql == "close" {
            if let Some(s) = sides[i].take() {
                s.close();
            }
            continue;
        }
        let s = sides[i].get_or_insert_with(|| Side::open(engines[i], &db));
        out.push(format!(
            "{line} = {}",
            s.run(
                &sql.replace("$DB", db.to_str().expect("utf-8"))
                    .replace("test.db2", "two.db")
            )
        ));
    }
    for s in sides.into_iter().flatten() {
        s.close();
    }
    assert_eq!(
        cli(&db, "PRAGMA integrity_check"),
        "ok\n",
        "{tag} {engines:?}"
    );
    out.push(format!(
        "after = {} {} {}",
        exists(&db, "-journal"),
        exists(&db, "-wal"),
        exists(&db, "-shm")
    ));
    out
}

/// The script gives the same transcript whichever engine is on each
/// side: all pin (the reference), all hipp, and every mix.
fn same(tag: &str, script: &str) {
    use Eng::{Hipp as H, Pin as P};
    let want = play(tag, script, [P, P, P]);
    for e in [[H, H, H], [H, P, P], [P, H, H], [P, H, P], [H, P, H]] {
        let got = play(tag, script, e);
        for (w, g) in want.iter().zip(&got) {
            assert_eq!(
                g,
                w,
                "{tag} with {e:?}; the whole reference:\n{}",
                want.join("\n")
            );
        }
    }
}

#[test]
fn rollback_mode_readers_and_a_writer() {
    same(
        "rollback",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1);
         b: SELECT * FROM t;
         a: BEGIN; INSERT INTO t VALUES(2);
         b: SELECT * FROM t;
         b: INSERT INTO t VALUES(9);
         c: BEGIN; SELECT count(*) FROM t;
         a: COMMIT;
         a: SELECT count(*) FROM t;
         b: SELECT * FROM t;
         c: COMMIT;
         a: COMMIT;
         b: SELECT * FROM t;
         c: SELECT * FROM t;
         b: UPDATE t SET a = a + 10;
         a: SELECT * FROM t;
         c: SELECT * FROM t;
         files: x",
    );
}

#[test]
fn a_schema_change_elsewhere_is_seen() {
    same(
        "schema",
        "a: CREATE TABLE t(a);
         b: SELECT * FROM t;
         a: ALTER TABLE t ADD COLUMN b DEFAULT 7; INSERT INTO t(a) VALUES(1);
         b: SELECT b, a FROM t;
         b: CREATE INDEX i ON t(b);
         a: INSERT INTO t VALUES(2, 5);
         b: SELECT a FROM t WHERE b = 5;
         a: DROP TABLE t; CREATE TABLE u(x, y); INSERT INTO u VALUES(3, 4);
         b: SELECT * FROM t;
         b: SELECT * FROM u;
         b: CREATE TABLE IF NOT EXISTS u(z);
         a: PRAGMA user_version = 5;
         b: PRAGMA user_version;",
    );
}

#[test]
fn begin_immediate_and_exclusive() {
    same(
        "begin",
        "a: CREATE TABLE t(a);
         b: SELECT count(*) FROM t;
         a: BEGIN IMMEDIATE;
         b: SELECT count(*) FROM t;
         b: BEGIN IMMEDIATE;
         b: BEGIN EXCLUSIVE;
         a: ROLLBACK;
         a: BEGIN EXCLUSIVE;
         b: SELECT count(*) FROM t;
         b: CREATE TABLE IF NOT EXISTS t(a);
         a: COMMIT;
         b: BEGIN; SELECT count(*) FROM t;
         a: BEGIN IMMEDIATE;
         a: INSERT INTO t VALUES(1);
         b: INSERT INTO t VALUES(2);
         a: COMMIT;
         b: COMMIT;
         a: COMMIT;
         b: SELECT * FROM t;",
    );
}

/// A write transaction needs the file to itself at its commit even
/// when it wrote nothing.
#[test]
fn an_empty_write_waits_for_readers() {
    same(
        "emptywrite",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1);
         b: BEGIN; SELECT * FROM t;
         a: BEGIN IMMEDIATE;
         a: COMMIT;
         c: SELECT * FROM t;
         a: ROLLBACK;
         a: UPDATE t SET a = 2 WHERE a = 9;
         a: DELETE FROM t WHERE 0;
         a: DROP TABLE IF EXISTS nope;
         a: CREATE TABLE IF NOT EXISTS t(z);
         c: SELECT * FROM t;
         b: INSERT INTO t VALUES(3); COMMIT;
         a: SELECT * FROM t;",
    );
}

/// Attached files take part each for itself, and a commit of several
/// is all or nothing.
#[test]
fn attached_files() {
    same(
        "attached",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1); ATTACH '$DB2' AS x; CREATE TABLE x.u(b); INSERT INTO u VALUES(10);
         b: ATTACH '$DB2' AS x;
         b: SELECT * FROM t, u;
         a: BEGIN; INSERT INTO u VALUES(11);
         b: INSERT INTO t VALUES(2);
         b: INSERT INTO u VALUES(12);
         b: BEGIN; SELECT count(*) FROM u;
         a: INSERT INTO t VALUES(3);
         a: COMMIT;
         c: SELECT * FROM t;
         b: COMMIT;
         a: COMMIT;
         b: SELECT * FROM t; SELECT * FROM u;
         a: ALTER TABLE u ADD COLUMN c DEFAULT 5;
         b: SELECT b, c FROM u WHERE b > 10;
         b: INSERT INTO t SELECT b FROM u;
         a: SELECT * FROM t;
         a: BEGIN IMMEDIATE;
         b: INSERT INTO u VALUES(1, 2);
         b: BEGIN IMMEDIATE;
         b: SELECT count(*) FROM t;
         a: ROLLBACK;
         b: BEGIN IMMEDIATE; COMMIT;
         a: PRAGMA x.journal_mode = WAL;
         b: SELECT count(*) FROM u;
         b: PRAGMA x.journal_mode;
         a: BEGIN; SELECT count(*) FROM u;
         b: INSERT INTO u VALUES(7, 7);
         a: SELECT count(*) FROM u; COMMIT; SELECT count(*) FROM u;
         b: BEGIN; INSERT INTO u VALUES(8, 8); PRAGMA wal_checkpoint;
         b: ROLLBACK;
         a: BEGIN; SELECT count(*) FROM u;
         b: INSERT INTO u VALUES(9, 9); PRAGMA wal_checkpoint; PRAGMA wal_checkpoint(TRUNCATE);
         a: COMMIT;
         b: PRAGMA wal_checkpoint(TRUNCATE); PRAGMA x.wal_checkpoint;
         a: DETACH x;",
    );
}

/// VACUUM needs the file to itself; the page size it may change is
/// followed.
#[test]
fn vacuum_beside_others() {
    same(
        "vacuum",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1), (2); DELETE FROM t WHERE a = 1;
         b: BEGIN; SELECT * FROM t;
         a: VACUUM;
         b: COMMIT;
         a: PRAGMA page_size = 8192; VACUUM;
         b: SELECT * FROM t; PRAGMA page_size;
         b: INSERT INTO t VALUES(5);
         a: PRAGMA journal_mode = WAL; VACUUM;
         b: SELECT * FROM t;
         b: BEGIN; SELECT count(*) FROM t;
         a: DELETE FROM t; VACUUM;
         b: SELECT * FROM t; COMMIT; SELECT * FROM t;
         c: SELECT count(*) FROM t;",
    );
}

/// The journal modes that keep or lose the journal file.
#[test]
fn journal_modes_beside_others() {
    same(
        "jmodes",
        "a: CREATE TABLE t(a); PRAGMA journal_mode = PERSIST; INSERT INTO t VALUES(1);
         files: x
         b: SELECT * FROM t; INSERT INTO t VALUES(2);
         files: x
         a: INSERT INTO t VALUES(3); SELECT * FROM t;
         b: PRAGMA journal_mode = TRUNCATE; INSERT INTO t VALUES(4);
         a: SELECT * FROM t;
         c: BEGIN IMMEDIATE;
         a: PRAGMA journal_mode = DELETE;
         files: x
         c: COMMIT;
         files: x
         a: PRAGMA journal_mode = MEMORY; INSERT INTO t VALUES(5);
         b: SELECT * FROM t;",
    );
}

#[test]
fn a_new_file_is_empty_until_a_commit() {
    same(
        "new",
        "a: SELECT count(*) FROM sqlite_schema;
         files: x
         b: SELECT count(*) FROM sqlite_schema;
         a: BEGIN; CREATE TABLE t(a);
         files: x
         a: ROLLBACK;
         files: x
         b: CREATE TABLE u(a);
         a: INSERT INTO u VALUES(1);
         b: SELECT * FROM u;",
    );
}

#[test]
fn wal_readers_beside_a_writer() {
    same(
        "wal",
        "a: PRAGMA journal_mode = WAL; CREATE TABLE t(a); INSERT INTO t VALUES(1);
         b: SELECT * FROM t;
         files: x
         c: BEGIN; SELECT count(*) FROM t;
         a: BEGIN; INSERT INTO t VALUES(2);
         b: SELECT count(*) FROM t;
         b: INSERT INTO t VALUES(3);
         a: COMMIT;
         b: SELECT count(*) FROM t;
         c: SELECT count(*) FROM t;
         c: INSERT INTO t VALUES(4);
         c: COMMIT;
         c: INSERT INTO t VALUES(4);
         b: INSERT INTO t VALUES(5);
         a: SELECT * FROM t;
         b: PRAGMA wal_checkpoint;
         a: INSERT INTO t VALUES(6);
         c: SELECT * FROM t;
         b: SELECT * FROM t;
         a: close
         files: x
         b: SELECT count(*) FROM t;
         c: close
         b: close
         files: x
         a: SELECT count(*) FROM t; PRAGMA journal_mode;",
    );
}

#[test]
fn checkpoints_and_their_busy_column() {
    same(
        "ckpt",
        "a: PRAGMA journal_mode = WAL; CREATE TABLE t(a);
         b: INSERT INTO t VALUES(1); BEGIN; SELECT * FROM t;
         a: INSERT INTO t VALUES(2);
         a: PRAGMA wal_checkpoint;
         a: PRAGMA wal_checkpoint(FULL);
         a: PRAGMA wal_checkpoint(RESTART);
         b: SELECT * FROM t; COMMIT;
         a: PRAGMA wal_checkpoint(FULL);
         b: BEGIN; SELECT * FROM t;
         a: PRAGMA wal_checkpoint(TRUNCATE);
         b: COMMIT;
         b: BEGIN IMMEDIATE;
         a: PRAGMA wal_checkpoint(TRUNCATE);
         b: COMMIT;
         a: PRAGMA wal_checkpoint(TRUNCATE);
         b: SELECT * FROM t;
         b: INSERT INTO t VALUES(3);
         a: SELECT * FROM t;
         a: PRAGMA wal_checkpoint(NOOP);
         b: PRAGMA wal_checkpoint;
         b: INSERT INTO t VALUES(4);
         a: SELECT * FROM t; PRAGMA wal_checkpoint(NOOP);",
    );
}

#[test]
fn entering_and_leaving_wal_mode() {
    same(
        "modes",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1);
         b: BEGIN; SELECT * FROM t;
         a: PRAGMA journal_mode = WAL;
         b: COMMIT;
         a: PRAGMA journal_mode = WAL;
         b: SELECT * FROM t; PRAGMA journal_mode;
         a: PRAGMA journal_mode = DELETE;
         b: close
         a: PRAGMA journal_mode = DELETE;
         files: x
         b: INSERT INTO t VALUES(2); PRAGMA journal_mode;
         a: SELECT * FROM t;",
    );
}

#[test]
fn locking_mode_exclusive() {
    same(
        "exclusive",
        "a: CREATE TABLE t(a); PRAGMA locking_mode = EXCLUSIVE; SELECT * FROM t;
         b: SELECT * FROM t;
         b: INSERT INTO t VALUES(1);
         a: INSERT INTO t VALUES(2);
         b: SELECT * FROM t;
         a: PRAGMA locking_mode = NORMAL; SELECT * FROM t;
         b: SELECT * FROM t;
         b: INSERT INTO t VALUES(3);
         a: SELECT * FROM t;",
    );
}

#[test]
fn an_exclusive_wal_has_no_shm() {
    same(
        "exclwal",
        "a: PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL; CREATE TABLE t(a);
         files: x
         b: SELECT * FROM t;
         a: INSERT INTO t VALUES(1); PRAGMA locking_mode = NORMAL; SELECT * FROM t;
         b: SELECT * FROM t;
         a: close
         b: SELECT * FROM t;",
    );
}

#[test]
fn one_file_attached_twice() {
    same(
        "twice",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1); ATTACH '$DB' AS p; ATTACH '$DB' AS q;
         a: SELECT * FROM p.t; SELECT * FROM q.t;
         a: INSERT INTO p.t VALUES(2);
         a: SELECT count(*) FROM q.t; SELECT count(*) FROM main.t;
         a: CREATE TABLE q.u(x); INSERT INTO main.u VALUES(5); SELECT * FROM p.u;
         a: BEGIN; INSERT INTO p.t VALUES(3);
         a: INSERT INTO q.t VALUES(4);
         a: COMMIT;
         a: SELECT count(*) FROM q.t;
         a: INSERT INTO p.t SELECT a FROM q.t;
         a: SELECT count(*) FROM q.t; DETACH p; DETACH q;
         b: SELECT * FROM t;",
    );
}

#[test]
fn data_version_counts_other_commits() {
    let db = temp_db("locking-dv");
    let (mut a, mut b) = (Hipp::open(&db), Pin::open(&db));
    a.run("CREATE TABLE t(a)");
    let v = a.run("PRAGMA data_version");
    a.run("INSERT INTO t VALUES(1)");
    assert_eq!(a.run("PRAGMA data_version"), v, "its own commit");
    b.run("INSERT INTO t VALUES(2);");
    assert_ne!(a.run("PRAGMA data_version"), v, "another's");
}

/// The busy settings: a timeout waits for a writer that finishes in
/// time, a handler decides by itself, neither is asked where waiting
/// could never end.
#[test]
fn busy_timeout_and_handler() {
    use std::cell::Cell;
    use std::rc::Rc;
    let db = temp_db("locking-busy");
    let mut a = Hipp::open(&db);
    a.run("CREATE TABLE t(a)");
    let mut pin = Pin::open(&db);
    pin.run("BEGIN IMMEDIATE; INSERT INTO t VALUES(1);");
    let t0 = std::time::Instant::now();
    a.0.set_busy_timeout(60);
    assert_eq!(a.run("INSERT INTO t VALUES(2)"), "ERR: database is locked");
    let took = t0.elapsed().as_millis();
    assert!((60..2000).contains(&took), "{took} ms");
    assert_eq!(a.run("PRAGMA busy_timeout"), "60");
    // The writer is done after a while.
    a.run("PRAGMA busy_timeout = 10000");
    let later = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        pin.run("COMMIT;");
        pin
    });
    assert_eq!(a.run("INSERT INTO t VALUES(3)"), "");
    let mut pin = later.join().expect("pin");
    assert_eq!(pin.run("SELECT group_concat(a) FROM t;"), "1,3");
    // A handler: three tries, then no more.
    let n = Rc::new(Cell::new(0));
    let seen = Rc::clone(&n);
    a.0.set_busy_handler(move |k| {
        seen.set(k + 1);
        k < 3
    });
    pin.run("BEGIN IMMEDIATE;");
    assert_eq!(a.run("INSERT INTO t VALUES(4)"), "ERR: database is locked");
    assert_eq!(n.get(), 4);
    // Not from inside a read transaction: the writer may be waiting
    // for this very reader.
    n.set(0);
    a.run("BEGIN; SELECT * FROM t");
    assert_eq!(a.run("INSERT INTO t VALUES(4)"), "ERR: database is locked");
    assert_eq!(n.get(), 0);
    pin.run("ROLLBACK;");
    assert_eq!(a.run("INSERT INTO t VALUES(4)"), "");
    assert_eq!(a.run("COMMIT"), "");
}

/// A connection opened while another has the file to itself: what the
/// pin prepares without the schema works, `busy_timeout` first of all.
#[test]
fn a_file_locked_since_the_open() {
    same(
        "unread",
        "a: CREATE TABLE t(a); INSERT INTO t VALUES(1);
         a: BEGIN EXCLUSIVE;
         b: PRAGMA busy_timeout;
         b: PRAGMA busy_timeout = 7;
         b: PRAGMA main.busy_timeout;
         b: PRAGMA foreign_keys = 1;
         b: PRAGMA foreign_keys;
         b: PRAGMA recursive_triggers;
         b: PRAGMA locking_mode;
         b: PRAGMA secure_delete;
         b: PRAGMA mmap_size;
         b: PRAGMA query_only;
         b: PRAGMA temp_store;
         b: PRAGMA wal_autocheckpoint;
         b: PRAGMA journal_size_limit;
         b: PRAGMA cache_size;
         b: PRAGMA encoding;
         b: PRAGMA user_version;
         b: SELECT 1;
         b: SELECT * FROM t;
         b: BEGIN;
         b: SELECT * FROM t;
         b: SAVEPOINT s;
         b: COMMIT;
         b: BEGIN IMMEDIATE;
         a: CREATE TABLE u(b); INSERT INTO u VALUES(2);
         a: COMMIT;
         b: BEGIN;
         b: SELECT * FROM t, u;
         b: INSERT INTO u VALUES(3);
         b: COMMIT;
         b: PRAGMA busy_timeout;
         c: SELECT * FROM u;",
    );
}

/// A write from an outdated WAL snapshot has its own code, and does not
/// wait; beside a writer it is plain busy.
#[test]
fn an_outdated_snapshot_is_told_apart() {
    let db = temp_db("locking-snapshot-code");
    let mut a = Hipp::open(&db);
    a.run("PRAGMA journal_mode = WAL; CREATE TABLE t(a); INSERT INTO t VALUES(1)");
    let mut b = Hipp::open(&db);
    b.0.set_busy_handler(|_| panic!("asked"));
    b.run("BEGIN; SELECT * FROM t");
    a.run("BEGIN IMMEDIATE");
    let insert = |b: &mut Hipp| {
        block_on(async {
            let mut st = b.0.prepare("INSERT INTO t VALUES(3)").await.expect("prep");
            let e = st.step().await.expect_err("busy");
            e.result_code().get()
        })
    };
    assert_eq!(insert(&mut b), 5);
    a.run("INSERT INTO t VALUES(2); COMMIT");
    assert_eq!(insert(&mut b), 517);
    b.run("COMMIT");
    assert_eq!(
        b.run("INSERT INTO t VALUES(3); SELECT count(*) FROM t"),
        "3"
    );
    let st = block_on(b.0.prepare("PRAGMA busy_timeout")).expect("prep");
    assert_eq!(st.column_name(0), Some(&b"timeout"[..]));
}

/// A statement dropped with rows left gives its locks up at once.
#[test]
fn a_dropped_statement_unlocks() {
    for mode in ["DELETE", "WAL"] {
        let db = temp_db(&format!("locking-drop-{mode}"));
        let mut a = Hipp::open(&db);
        a.run(&format!(
            "PRAGMA journal_mode = {mode}; CREATE TABLE t(a); INSERT INTO t VALUES(1), (2)"
        ));
        let mut b = Pin::open(&db);
        block_on(async {
            let mut st = a.0.prepare("SELECT * FROM t").await.expect("prepare");
            assert_eq!(st.step().await.expect("row"), Step::Row);
            let want = if mode == "WAL" {
                ""
            } else {
                "ERR: database is locked"
            };
            assert_eq!(b.run("INSERT INTO t VALUES(3);"), want, "{mode}");
            drop(st);
            assert_eq!(b.run("INSERT INTO t VALUES(4);"), "", "{mode}");
            if mode == "WAL" {
                assert_eq!(b.run("PRAGMA wal_checkpoint(TRUNCATE);"), "0|0|0");
            }
        });
    }
}

/// A prepared statement follows a schema change made between its
/// executions, and one made between `prepare` and the first `step`.
#[test]
fn a_prepared_statement_follows_the_schema() {
    let db = temp_db("locking-reprepare");
    let (mut a, mut b) = (Hipp::open(&db), Pin::open(&db));
    assert_eq!(a.run("CREATE TABLE t(a); INSERT INTO t VALUES(1)"), "");
    block_on(async {
        let mut st = a.0.prepare("SELECT * FROM t").await.expect("prepare");
        b.run("ALTER TABLE t ADD COLUMN b DEFAULT 7;");
        assert_eq!(st.step().await.expect("row"), Step::Row);
        assert_eq!((st.column_count(), st.column_i64(1)), (2, Some(7)));
        assert_eq!(st.column_name(1), Some(&b"b"[..]));
        st.reset();
        b.run("DROP TABLE t; CREATE TABLE x(y); CREATE TABLE t(c, a); INSERT INTO t VALUES(5, 6);");
        assert_eq!(st.step().await.expect("row"), Step::Row);
        assert_eq!((st.column_i64(0), st.column_i64(1)), (Some(5), Some(6)));
        assert_eq!(st.step().await.expect("done"), Step::Done);
        st.reset();
        b.run("DROP TABLE t;");
        assert!(st.step().await.is_err());
    });
}

/// A first transaction larger than the cache spills page 1 into the
/// still empty file, and reads it back from there.
#[test]
fn a_new_file_spills() {
    let mut big = String::from("BEGIN;");
    for i in 0..60 {
        big.push_str(&format!(
            "CREATE TABLE t{i}(a, b); INSERT INTO t{i} VALUES({i}, hex(zeroblob(3000)));"
        ));
    }
    let count = "SELECT count(*) FROM sqlite_schema";
    let db = temp_db("locking-spill");
    let mut a = Hipp::open(&db);
    let mut b = Hipp::open(&db);
    assert_eq!(a.run(&big), "");
    assert_eq!(a.run(&format!("{count}; SELECT a FROM t0")), "60 / 0");
    assert_eq!(a.run("ROLLBACK"), "");
    assert_eq!(std::fs::metadata(&db).expect("file").len(), 0);
    assert_eq!(a.run(count), "0");
    assert_eq!(b.run(count), "0");
    assert_eq!(a.run(&format!("{big} COMMIT")), "");
    assert_eq!(
        b.run(&format!("{count}; PRAGMA integrity_check")),
        "60 / ok"
    );
    assert_eq!(cli(&db, "PRAGMA integrity_check"), "ok\n");
}

/// A read-only connection beside a writer: it reads, its BEGIN
/// IMMEDIATE takes no write lock, its writes are refused, and it leaves
/// a dead writer's journal alone.
#[test]
fn read_only_beside_a_writer() {
    for mode in ["DELETE", "WAL"] {
        let db = temp_db(&format!("locking-ro-{mode}"));
        let mut a = Hipp::open(&db);
        a.run(&format!(
            "PRAGMA journal_mode = {mode}; CREATE TABLE t(a); INSERT INTO t VALUES(1)"
        ));
        let ro = FileStorage::open_read_only(&db).expect("read-only");
        let mut r = Hipp(block_on(Connection::open(ro, Config::default())).expect("open"));
        assert_eq!(r.run("BEGIN IMMEDIATE; SELECT a FROM t"), "1", "{mode}");
        assert_eq!(a.run("BEGIN IMMEDIATE; INSERT INTO t VALUES(2)"), "");
        assert_eq!(r.run("COMMIT"), "", "{mode}");
        assert_eq!(a.run("COMMIT"), "", "{mode}");
        assert_eq!(r.run("SELECT count(*) FROM t"), "2", "{mode}");
        let refused = "ERR: attempt to write a readonly database";
        assert_eq!(r.run("INSERT INTO t VALUES(3)"), refused, "{mode}");
        assert_eq!(r.run("PRAGMA journal_mode"), mode.to_lowercase());
        assert_eq!(a.run("INSERT INTO t VALUES(4)"), "", "{mode}");
        assert_eq!(r.run("SELECT count(*) FROM t"), "3", "{mode}");
        if mode == "DELETE" {
            assert_eq!(r.run("PRAGMA journal_mode = WAL"), refused);
            let mut p = Pin::open(&db);
            p.run("PRAGMA cache_size = 2; BEGIN; INSERT INTO t SELECT hex(zeroblob(2000)) FROM generate_series(1, 200);");
            drop(p);
            assert!(exists(&db, "-journal"), "hot");
            assert_eq!(r.run("SELECT count(*) FROM t"), refused);
            assert!(exists(&db, "-journal"), "left");
            assert_eq!(a.run("SELECT count(*) FROM t"), "3");
            assert_eq!(r.run("SELECT count(*) FROM t"), "3");
        }
        r.close();
        a.close();
    }
}

/// A collation the application defines, beside other connections: the
/// schema they change meanwhile is read with it, under the read lock.
#[test]
fn a_collation_beside_others() {
    for mode in ["DELETE", "WAL"] {
        let db = temp_db(&format!("locking-coll-{mode}"));
        let define = |h: &mut Hipp| {
            h.0.create_collation("backwards", |a, b| b.cmp(a))
                .expect("define");
        };
        let mut a = Hipp::open(&db);
        a.run(&format!("PRAGMA journal_mode = {mode}"));
        let mut b = Hipp::open(&db);
        define(&mut a);
        a.run("CREATE TABLE t(a COLLATE backwards UNIQUE); INSERT INTO t VALUES('x'),('y')");
        // Defined after the file's schema moved, and with it known.
        define(&mut b);
        assert_eq!(b.run("SELECT a FROM t ORDER BY a"), "y / x", "{mode}");
        a.run("DROP TABLE t; CREATE TABLE u(b COLLATE backwards); INSERT INTO u VALUES('p'),('q')");
        define(&mut b);
        assert_eq!(b.run("SELECT b FROM u ORDER BY b"), "q / p", "{mode}");
        // Defined again while another connection has the file to itself.
        if mode == "DELETE" {
            assert_eq!(a.run("BEGIN EXCLUSIVE; INSERT INTO u VALUES('r')"), "");
            define(&mut b);
            assert_eq!(b.run("SELECT b FROM u"), "ERR: database is locked");
            assert_eq!(a.run("COMMIT"), "");
        } else {
            a.run("INSERT INTO u VALUES('r')");
        }
        assert_eq!(b.run("SELECT b FROM u ORDER BY b"), "r / q / p", "{mode}");
        b.close();
        a.close();
    }
}

/// Reading the schema again for a new collation, in a `prepare`, leaves
/// no lock behind.
#[test]
fn a_new_collation_holds_no_lock() {
    let db = temp_db("locking-coll-lock");
    let mut a = Hipp::open(&db);
    a.run("CREATE TABLE t(a)");
    let mut b = Hipp::open(&db);
    assert_eq!(b.run("SELECT * FROM t"), "");
    b.0.create_collation("backwards", |a, b| b.cmp(a))
        .expect("define");
    drop(block_on(b.0.prepare("SELECT * FROM t")).expect("prepare"));
    assert_eq!(a.run("INSERT INTO t VALUES(1)"), "");
    assert_eq!(b.run("SELECT * FROM t"), "1");
    b.close();
    a.close();
}

/// A whole-database copy takes the locks it needs and gives them back,
/// and starts from what another connection committed.
#[test]
fn a_copied_database_holds_no_lock() {
    for mode in ["DELETE", "WAL"] {
        let db = temp_db(&format!("locking-image-{mode}"));
        let mut a = Hipp::open(&db);
        a.run(&format!("PRAGMA journal_mode = {mode}; CREATE TABLE t(a)"));
        let mut b = Hipp::open(&db);
        let old = block_on(b.0.backup_image(b"main")).expect("image");
        assert_eq!(a.run("INSERT INTO t VALUES(1)"), "", "{mode}");
        let new = block_on(b.0.backup_image(b"main")).expect("image");
        assert_ne!(old.as_slice(), new.as_slice(), "{mode}");
        assert_eq!(a.run("BEGIN IMMEDIATE"), "");
        assert!(block_on(b.0.restore_image(b"main", old.as_slice())).is_err());
        assert_eq!(a.run("COMMIT; SELECT a FROM t"), "1", "{mode}");
        block_on(b.0.restore_image(b"main", old.as_slice())).expect("restore");
        assert_eq!(a.run("SELECT a FROM t"), "", "{mode}");
        assert_eq!(a.run("INSERT INTO t VALUES(2)"), "", "{mode}");
        block_on(b.0.restore_image(b"main", new.as_slice())).expect("restore");
        assert_eq!(a.run("SELECT a FROM t"), "1", "{mode}");
        b.close();
        a.close();
    }
}

/// A writer killed in the middle of a commit leaves a hot journal: the
/// next connection, of either engine, rolls it back, and a live
/// writer's journal is left alone.
#[test]
fn hot_journals() {
    let db = temp_db("locking-hot");
    let (mut a, mut b) = (Hipp::open(&db), Pin::open(&db));
    a.run("CREATE TABLE t(a, b); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 500) INSERT INTO t SELECT x, hex(zeroblob(100)) FROM c");
    // A live writer's journal: readers ignore it.
    b.run("BEGIN; UPDATE t SET b = 'x' WHERE a = 1; PRAGMA cache_size = 2;");
    assert!(exists(&db, "-journal"));
    assert_eq!(a.run("SELECT sum(b = 'x') FROM t"), "0");
    // It spills into the file, then dies.
    b.run("UPDATE t SET b = 'y' || b;");
    assert_eq!(
        a.run("SELECT sum(b = 'x') FROM t"),
        "ERR: database is locked"
    );
    drop(b);
    assert!(exists(&db, "-journal"), "hot");
    assert_eq!(
        a.run("SELECT sum(b LIKE 'x%' OR b LIKE 'y%'), count(*) FROM t; PRAGMA integrity_check"),
        "0|500 / ok"
    );
    assert!(!exists(&db, "-journal"), "rolled back");
}

// ----------------------------------------------------------------
// Real processes: this test binary run again as a worker.
// ----------------------------------------------------------------

/// The worker half of `processes_*` (a no-op unless they started it):
/// moves money between the 20 accounts of `acc`, checking in every
/// transaction that the total is what it always is.
#[test]
fn worker() {
    let Ok(db) = std::env::var("HIPP_LOCK_WORKER") else {
        return;
    };
    let id: i64 = std::env::var("HIPP_LOCK_ID")
        .expect("id")
        .parse()
        .expect("id");
    let mut h = Hipp::open(Path::new(&db));
    h.0.set_busy_timeout(60_000);
    let mut x = 12_345 + id * 7919;
    for i in 0..60 {
        x = (x * 1_103_515_245 + 12_345) & 0x7fff_ffff;
        let (a, b) = (x % 20, (x / 20) % 20);
        let r = h.run(&format!(
            "BEGIN IMMEDIATE; UPDATE acc SET n = n - 1 WHERE id = {a}; UPDATE acc SET n = n + 1 WHERE id = {b}; INSERT INTO log VALUES({id}, {i}, '{}'); COMMIT",
            "x".repeat((x % 700) as usize)
        ));
        assert_eq!(r, "", "worker {id} step {i}");
        println!("committed {id} {i}");
        assert_eq!(
            h.run("SELECT sum(n) FROM acc"),
            "2000",
            "worker {id} step {i}"
        );
        if i % 20 == id {
            assert_eq!(
                h.run("PRAGMA integrity_check"),
                "ok",
                "worker {id} step {i}"
            );
        }
        if i % 16 == 3 {
            // Come and go: the last one out checkpoints and cleans up.
            let next = Hipp::open(Path::new(&db));
            std::mem::replace(&mut h, next).close();
            h.0.set_busy_timeout(60_000);
        }
    }
    h.close();
}

fn start_worker(db: &Path, id: i64, out: Stdio) -> Child {
    Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "worker", "--nocapture"])
        .env("HIPP_LOCK_WORKER", db)
        .env("HIPP_LOCK_ID", id.to_string())
        .stdout(out)
        .spawn()
        .expect("worker")
}

/// The accounts and the log the workers write.
fn accounts(db: &Path, mode: &str) {
    cli(
        db,
        &format!(
            "PRAGMA journal_mode = {mode}; CREATE TABLE acc(id INTEGER PRIMARY KEY, n); CREATE TABLE log(w, i, pad); CREATE INDEX li ON log(w, i);
             WITH RECURSIVE c(x) AS (SELECT 0 UNION ALL SELECT x + 1 FROM c WHERE x < 19) INSERT INTO acc SELECT x, 100 FROM c;"
        ),
    );
}

/// Three hipp processes and two of SQLite's write one file at once.
fn processes(mode: &str) {
    let db = temp_db(&format!("locking-procs-{mode}"));
    accounts(&db, mode);
    let mut kids: Vec<Child> = (0..3)
        .map(|id| start_worker(&db, id, Stdio::null()))
        .collect();
    let pins: Vec<_> = (3..5)
        .map(|id: i64| {
            let db = db.clone();
            std::thread::spawn(move || {
                let mut p = Pin::open(&db);
                p.run(".timeout 60000");
                for i in 0..60 {
                    let (a, b) = ((i * 7 + id) % 20, (i * 3) % 20);
                    let r = p.run(&format!(
                        "BEGIN IMMEDIATE; UPDATE acc SET n = n - 1 WHERE id = {a}; UPDATE acc SET n = n + 1 WHERE id = {b}; INSERT INTO log VALUES({id}, {i}, hex(zeroblob({}))); COMMIT;",
                        i * 9
                    ));
                    assert_eq!(r, "", "pin {id} step {i}");
                    assert_eq!(p.run("SELECT sum(n) FROM acc;"), "2000", "pin {id} step {i}");
                    if i % 16 == 5 {
                        std::mem::replace(&mut p, Pin::open(&db)).quit();
                        p.run(".timeout 60000");
                    }
                }
                p.quit();
            })
        })
        .collect();
    for k in &mut kids {
        assert!(k.wait().expect("wait").success());
    }
    for p in pins {
        p.join().expect("pin");
    }
    assert_eq!(
        cli(
            &db,
            "PRAGMA integrity_check; SELECT sum(n) FROM acc; SELECT count(*), count(DISTINCT w * 1000 + i) FROM log;"
        ),
        "ok\n2000\n300|300\n"
    );
    for s in ["-journal", "-wal", "-shm"] {
        assert!(!exists(&db, s), "{s}");
    }
}

#[test]
fn processes_rollback() {
    processes("DELETE");
}

#[test]
fn processes_persist() {
    processes("PERSIST");
}

#[test]
fn processes_wal() {
    processes("WAL");
}

/// Hipp writers killed at any moment, beside a hipp connection and a
/// SQLite one that stay: their locks go with them, whoever comes next
/// (either engine) cleans up, and every commit they reported is there.
fn killed(mode: &str) {
    let db = temp_db(&format!("locking-killed-{mode}"));
    accounts(&db, mode);
    let (mut a, mut b) = (Hipp::open(&db), Pin::open(&db));
    a.0.set_busy_timeout(60_000);
    b.run(".timeout 60000");
    let mut told = 0;
    for round in 0..16_u64 {
        let id = 100 + round as i64;
        let mut kids: Vec<Child> = (0..2)
            .map(|k| start_worker(&db, id * 10 + k, Stdio::piped()))
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(8 + round * 37 % 53));
        let mut said = Vec::new();
        for k in &mut kids {
            // (One may have finished already.)
            let _ = k.kill();
            k.wait().expect("wait");
            for line in BufReader::new(k.stdout.take().expect("stdout")).lines() {
                let line = line.expect("line");
                if let Some(x) = line.split("committed ").nth(1) {
                    let (w, i) = x.split_once(' ').expect("two numbers");
                    said.push(format!("({w},{i})"));
                }
            }
        }
        told += said.len();
        let check = "PRAGMA integrity_check; SELECT sum(n) FROM acc;";
        if round % 2 == 0 {
            assert_eq!(a.run(check), "ok / 2000", "{mode} round {round}");
            assert_eq!(b.run(check), "ok / 2000", "{mode} round {round}");
        } else {
            assert_eq!(b.run(check), "ok / 2000", "{mode} round {round}");
            assert_eq!(a.run(check), "ok / 2000", "{mode} round {round}");
        }
        if !said.is_empty() {
            let q = format!(
                "WITH said(w, i) AS (VALUES {}) SELECT count(*) FROM said WHERE NOT EXISTS (SELECT 1 FROM log WHERE log.w = said.w AND log.i = said.i);",
                said.join(",")
            );
            assert_eq!(b.run(&q), "0", "{mode} round {round}: commits lost");
        }
    }
    assert!(told > 0, "{mode}: no worker got to a commit");
    a.close();
    b.quit();
}

#[test]
fn killed_rollback() {
    killed("DELETE");
}

#[test]
fn killed_truncate() {
    killed("TRUNCATE");
}

#[test]
fn killed_wal() {
    killed("WAL");
}
