//! What the C interface (`hipp-capi`, ADR 0010) asked of the core, for
//! any Rust caller: read-only files, the connection behind a statement,
//! a settable last rowid, and the columns of a PRAGMA that sets a value.
#![cfg(all(feature = "std", feature = "sql"))]

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, FileStorage, MemStorage, Storage, Value};

struct File(std::path::PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let name = format!("hipp-capi-support-{}-{name}", std::process::id());
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&p);
        Self(p)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run<S: Storage>(db: &mut Connection<S>, sql: &str) -> Result<(), Error<S::Error>> {
    block_on(async {
        let mut s = db.prepare(sql).await?;
        while s.step().await? == hipp::Step::Row {}
        Ok(())
    })
}

#[test]
fn a_read_only_file_refuses_writes_and_nothing_else() {
    let f = File::new("ro.db");
    assert!(FileStorage::open_read_only(&f.0).is_err(), "never created");
    assert!(!f.0.exists());
    let storage = FileStorage::open(&f.0).unwrap();
    assert!(!storage.read_only());
    let mut db = block_on(Connection::open(storage, Config::default())).unwrap();
    run(&mut db, "CREATE TABLE t(a)").unwrap();
    run(&mut db, "INSERT INTO t VALUES(1)").unwrap();
    block_on(db.close()).unwrap();
    let before = std::fs::read(&f.0).unwrap();

    let storage = FileStorage::open_read_only(&f.0).unwrap();
    assert!(storage.read_only());
    let mut db = block_on(Connection::open(storage, Config::default())).unwrap();
    for sql in [
        "INSERT INTO t VALUES(2)",
        "UPDATE t SET a = 3",
        // (No row matches: refused all the same, as SQLite does.)
        "DELETE FROM t WHERE a = 99",
        "CREATE TABLE u(a)",
        "DROP TABLE t",
        "PRAGMA user_version = 5",
        "VACUUM",
    ] {
        let e = run(&mut db, sql).expect_err(sql);
        assert_eq!(e.result_code().get(), 8, "{sql}: {e:?}");
        assert_eq!(e.message(), "attempt to write a readonly database");
    }
    // Reading and TEMP tables work, also after the refusals.
    run(&mut db, "CREATE TEMP TABLE w(a)").unwrap();
    run(&mut db, "INSERT INTO w SELECT a + 1 FROM t").unwrap();
    block_on(async {
        let mut s = db.prepare("SELECT t.a, w.a FROM t, w").await.unwrap();
        s.step().await.unwrap();
        assert_eq!(s.column_value(0), Some(Value::Integer(1)));
        assert_eq!(s.column_value(1), Some(Value::Integer(2)));
    });
    // PRAGMA query_only does not turn it off.
    run(&mut db, "PRAGMA query_only = 0").unwrap();
    assert!(run(&mut db, "INSERT INTO t VALUES(2)").is_err());
    block_on(db.close()).unwrap();
    assert_eq!(std::fs::read(&f.0).unwrap(), before);
}

fn memory() -> Connection<MemStorage> {
    block_on(Connection::open(MemStorage::new(), Config::default())).unwrap()
}

#[test]
fn a_statement_shows_its_connection() {
    let mut db = memory();
    run(&mut db, "CREATE TABLE t(a)").unwrap();
    block_on(async {
        let mut s = db.prepare("INSERT INTO t VALUES(1), (2)").await.unwrap();
        s.step().await.unwrap();
        assert_eq!(s.connection().changes(), 2);
        assert_eq!(s.connection().last_insert_rowid(), 2);
    });
}

#[test]
fn the_last_rowid_can_be_set() {
    let mut db = memory();
    run(&mut db, "CREATE TABLE t(a)").unwrap();
    db.set_last_insert_rowid(77);
    assert_eq!(db.last_insert_rowid(), 77);
    run(&mut db, "INSERT INTO t VALUES(last_insert_rowid())").unwrap();
    assert_eq!(db.last_insert_rowid(), 1);
    block_on(async {
        let mut s = db.prepare("SELECT a FROM t").await.unwrap();
        s.step().await.unwrap();
        assert_eq!(s.column_value(0), Some(Value::Integer(77)));
    });
}

#[test]
fn a_pragma_that_sets_a_value_has_no_columns() {
    let mut db = memory();
    // (Counts from the pin's sqlite3_column_count().)
    for (sql, n) in [
        ("PRAGMA foreign_keys", 1),
        ("PRAGMA foreign_keys = 1", 0),
        ("PRAGMA user_version(3)", 0),
        ("PRAGMA cache_size = 5", 0),
        ("PRAGMA journal_mode = delete", 1),
        ("PRAGMA busy_timeout = 5", 1),
        ("PRAGMA mmap_size = 0", 1),
        ("PRAGMA table_info(t)", 6),
        ("PRAGMA case_sensitive_like", 0),
        ("PRAGMA case_sensitive_like = 1", 0),
    ] {
        block_on(async {
            let s = db.prepare(sql).await.unwrap();
            assert_eq!(s.column_count(), n, "{sql}");
        });
    }
}
