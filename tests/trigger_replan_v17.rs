//! A prepared write checks the triggers it may fire once per schema,
//! not before each execution: a schema that another connection, or the
//! statement's own rollback, changed is checked again.
#![cfg(all(feature = "std", feature = "triggers", feature = "params"))]

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Statement, Step, Storage};
#[cfg(feature = "locking")]
use {hipp::FileStorage, std::path::Path};

fn run<S: Storage>(db: &mut Connection<S>, sql: &str) -> Result<Vec<i64>, String> {
    block_on(async {
        let mut st = db.prepare(sql).await.map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        while st.step().await.map_err(|e| e.to_string())? == Step::Row {
            out.push(st.column_i64(0).unwrap_or(-1));
        }
        Ok(out)
    })
}

/// Bind the values, run to the end and reset (which lets go of the file).
fn exec<S: Storage>(st: &mut Statement<'_, S>, vals: &[i64]) -> Result<(), String> {
    for (i, v) in vals.iter().enumerate() {
        st.bind_i64(i + 1, *v).map_err(|e| e.to_string())?;
    }
    let r = match block_on(st.step()) {
        Ok(Step::Done) => Ok(()),
        Ok(Step::Row) => panic!("a row"),
        Err(e) => Err(e.to_string()),
    };
    st.reset();
    r
}

fn mem(sqls: &[&str]) -> Connection<MemStorage> {
    let mut db = block_on(Connection::open(MemStorage::new(), Config::default())).expect("open");
    for s in sqls {
        run(&mut db, s).expect(s);
    }
    db
}

#[test]
fn a_nest_fires_on_every_execution() {
    let mut db = mem(&[
        "CREATE TABLE t(a)",
        "CREATE TABLE u(a, n)",
        "CREATE TABLE v(a)",
        "CREATE TRIGGER t1 AFTER INSERT ON t BEGIN INSERT INTO u VALUES(NEW.a, 0); \
         UPDATE u SET n = n + 1 WHERE a <= NEW.a; END",
        "CREATE TRIGGER u1 AFTER UPDATE ON u WHEN NEW.n > 1 BEGIN INSERT INTO v VALUES(NEW.a); END",
    ]);
    {
        let mut st = block_on(db.prepare("INSERT INTO t VALUES(?1)")).expect("prepare");
        for i in 1..=4 {
            exec(&mut st, &[i]).expect("insert");
        }
    }
    assert_eq!(
        run(&mut db, "SELECT n FROM u ORDER BY a"),
        Ok(vec![4, 3, 2, 1])
    );
    assert_eq!(
        run(&mut db, "SELECT a FROM v ORDER BY rowid"),
        Ok(vec![1, 1, 2, 1, 2, 3])
    );
}

#[test]
fn a_broken_nest_fails_when_prepared() {
    let mut db = mem(&[
        "CREATE TABLE t(a NOT NULL)",
        "CREATE TRIGGER t1 AFTER INSERT ON t WHEN 0 BEGIN INSERT INTO gone VALUES(1); END",
    ]);
    // Also where the unbound values alone would fail the insert.
    for sql in ["INSERT INTO t VALUES(?1)", "INSERT INTO t VALUES(1)"] {
        assert_eq!(run(&mut db, sql), Err("no such table".into()), "{sql}");
    }
}

#[test]
fn a_rolled_back_schema_is_checked_again() {
    let mut db = mem(&[
        "CREATE TABLE t(a UNIQUE)",
        "CREATE TABLE u(a)",
        "INSERT INTO t VALUES(1)",
        "BEGIN",
        "CREATE TRIGGER t1 AFTER INSERT ON t BEGIN INSERT INTO u VALUES(NEW.a); END",
    ]);
    {
        let mut st = block_on(db.prepare("INSERT OR ROLLBACK INTO t VALUES(?1)")).expect("prepare");
        exec(&mut st, &[2]).expect("fires");
        assert_eq!(exec(&mut st, &[1]), Err("UNIQUE constraint failed".into()));
        exec(&mut st, &[3]).expect("no trigger now");
    }
    assert_eq!(run(&mut db, "SELECT a FROM t"), Ok(vec![1, 3]));
    assert_eq!(run(&mut db, "SELECT a FROM u"), Ok(vec![]));
}

#[cfg(feature = "locking")]
fn file(path: &Path) -> Connection<FileStorage> {
    let s = FileStorage::open(path).expect("file");
    block_on(Connection::open(s, Config::default())).expect("open")
}

#[test]
#[cfg(feature = "locking")]
fn a_schema_changed_elsewhere_is_checked_again() {
    let dir = std::env::temp_dir().join(format!("hipp-trigger-replan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("t.db");
    let _ = std::fs::remove_file(&path);
    let mut a = file(&path);
    for s in [
        "CREATE TABLE t(a)",
        "CREATE TABLE u(a)",
        // Its WHEN never holds: only the check can tell that `u` is gone.
        "CREATE TRIGGER t1 AFTER INSERT ON t WHEN NEW.a < 0 BEGIN INSERT INTO u VALUES(1); END",
    ] {
        run(&mut a, s).expect(s);
    }
    let mut b = file(&path);
    let mut st = block_on(a.prepare("INSERT INTO t VALUES(?1)")).expect("prepare");
    exec(&mut st, &[1]).expect("first");
    exec(&mut st, &[2]).expect("second");
    run(&mut b, "DROP TABLE u").expect("drop");
    let gone = Err("no such table".to_string());
    assert_eq!(exec(&mut st, &[3]), gone);
    assert_eq!(exec(&mut st, &[4]), gone);
    run(&mut b, "CREATE TABLE u(a)").expect("create");
    exec(&mut st, &[5]).expect("whole again");
    drop(st);
    assert_eq!(run(&mut b, "SELECT a FROM t"), Ok(vec![1, 2, 5]));
    drop((a, b));
    std::fs::remove_dir_all(&dir).expect("clean up");
}
