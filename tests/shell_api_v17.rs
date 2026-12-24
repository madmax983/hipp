//! What the shell needed of the library (#65, v0.17): whole-database
//! images (`Connection::backup_image` / `restore_image`), files opened
//! to read only (`FileStorage::open_read_only`), depth limits changed on
//! an open connection, and parameters in a table-valued function's
//! arguments, which used to stay unbound. The answers are the pin's
//! (SQLite 3.54.1's backup API, `SQLITE_OPEN_READONLY`,
//! `sqlite3_limit`); `hipp-cli/tests/cli_v17_shell_parity.rs` compares
//! them with it through both shells.
#![cfg(all(feature = "std", feature = "max"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, FileStorage, MemStorage, SchemaKind, Step, Storage, Value};

type Db<S> = Connection<S>;

async fn try_rows<S: Storage>(
    db: &mut Db<S>,
    sql: &str,
    params: &[Value<'_>],
) -> Result<Vec<String>, Error<S::Error>> {
    let mut st = db.prepare(sql).await?;
    for (i, p) in params.iter().enumerate() {
        st.bind_value(i + 1, *p)?;
    }
    let mut out = Vec::new();
    while st.step().await? == Step::Row {
        let row: Vec<String> = (0..st.column_count())
            .map(|i| match st.column_value(i).expect("column") {
                Value::Null => "NULL".to_string(),
                Value::Integer(n) => n.to_string(),
                Value::Real(r) => format!("{r:?}"),
                Value::Text(t) => String::from_utf8_lossy(t).into_owned(),
                Value::Blob(b) => format!("{b:02x?}"),
            })
            .collect();
        out.push(row.join("|"));
    }
    Ok(out)
}

fn rows<S: Storage>(db: &mut Db<S>, sql: &str) -> Vec<String>
where
    S::Error: std::fmt::Debug,
{
    block_on(try_rows(db, sql, &[])).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn kind<S: Storage>(db: &mut Db<S>, sql: &str) -> SchemaKind
where
    S::Error: std::fmt::Debug,
{
    match block_on(try_rows(db, sql, &[])) {
        Err(Error::Schema { kind }) => kind,
        other => panic!("{sql}: {other:?}"),
    }
}

fn memory() -> Db<MemStorage> {
    block_on(Connection::open(MemStorage::memory_db(), Config::default())).expect("open")
}

fn file(path: &std::path::Path) -> Db<FileStorage> {
    let fs = FileStorage::open(path).expect("open file");
    block_on(Connection::open(fs, Config::default())).expect("open")
}

fn read_only(path: &std::path::Path) -> Db<FileStorage> {
    let fs = FileStorage::open_read_only(path).expect("open file");
    block_on(Connection::open(fs, Config::default())).expect("open")
}

#[test]
fn an_image_moves_between_storages() {
    let path = common::temp_db("shell-api-image");
    let mut disk = file(&path);
    rows(&mut disk, "CREATE TABLE t(a PRIMARY KEY, b)");
    rows(
        &mut disk,
        "INSERT INTO t SELECT value, hex(zeroblob(200)) FROM generate_series(1, 300)",
    );
    let image = block_on(disk.backup_image(b"MAIN")).expect("backup");
    assert_eq!(image.len() % 4096, 0);

    let mut mem = memory();
    rows(&mut mem, "CREATE TABLE gone(x)");
    block_on(mem.restore_image(b"main", image.as_slice())).expect("restore");
    assert_eq!(
        rows(&mut mem, "SELECT count(*), sum(a) FROM t"),
        ["300|45150"]
    );
    assert_eq!(
        rows(&mut mem, "SELECT name FROM sqlite_schema"),
        ["t", "sqlite_autoindex_t_1"]
    );
    assert_eq!(rows(&mut mem, "PRAGMA integrity_check"), ["ok"]);

    // Back to the file, over a database already there; it reads the same
    // once opened again.
    rows(&mut mem, "DELETE FROM t WHERE a > 10");
    let image = block_on(mem.backup_image(b"main")).expect("backup");
    block_on(disk.restore_image(b"main", image.as_slice())).expect("restore");
    drop(disk);
    let mut disk = file(&path);
    assert_eq!(rows(&mut disk, "SELECT count(*) FROM t"), ["10"]);
    assert_eq!(rows(&mut disk, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn an_empty_image_empties_the_database() {
    let mut db = memory();
    rows(&mut db, "CREATE TABLE t(a)");
    block_on(db.restore_image(b"main", &[])).expect("restore");
    assert!(rows(&mut db, "SELECT name FROM sqlite_schema").is_empty());
    rows(&mut db, "CREATE TABLE t(a, b)");
    assert_eq!(rows(&mut db, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn images_of_attached_and_temporary_databases() {
    let mut db = memory();
    rows(&mut db, "ATTACH ':memory:' AS x");
    rows(&mut db, "CREATE TABLE x.t(a)");
    rows(&mut db, "INSERT INTO x.t VALUES (7)");
    assert!(block_on(db.backup_image(b"temp")).expect("temp").is_empty());
    rows(&mut db, "CREATE TEMP TABLE tt(b)");
    let x = block_on(db.backup_image(b"x")).expect("x");
    let temp = block_on(db.backup_image(b"temp")).expect("temp");

    let mut copy = memory();
    block_on(copy.restore_image(b"main", x.as_slice())).expect("restore");
    assert_eq!(rows(&mut copy, "SELECT a FROM t"), ["7"]);
    block_on(copy.restore_image(b"main", temp.as_slice())).expect("restore");
    assert_eq!(rows(&mut copy, "SELECT name FROM sqlite_schema"), ["tt"]);

    rows(&mut db, "DELETE FROM x.t");
    block_on(db.restore_image(b"X", x.as_slice())).expect("restore");
    assert_eq!(rows(&mut db, "SELECT a FROM x.t"), ["7"]);
}

#[test]
fn images_are_refused_by_name() {
    let mut db = memory();
    rows(&mut db, "CREATE TABLE t(a)");
    for r in [
        block_on(db.backup_image(b"nope")).map(|_| ()),
        block_on(db.restore_image(b"nope", &[])),
    ] {
        assert!(matches!(
            r,
            Err(Error::Schema {
                kind: SchemaKind::UnknownDatabase
            })
        ));
    }
    let image = block_on(db.backup_image(b"main"))
        .expect("backup")
        .as_slice()
        .to_vec();
    rows(&mut db, "BEGIN");
    rows(&mut db, "INSERT INTO t VALUES (1)");
    assert!(matches!(
        block_on(db.backup_image(b"main")),
        Err(Error::OperationInFlight)
    ));
    assert!(matches!(
        block_on(db.restore_image(b"main", image.as_slice())),
        Err(Error::OperationInFlight)
    ));
    rows(&mut db, "COMMIT");
    // What is no database is refused, or read as one that is damaged,
    // but never brings the connection down.
    for n in [1, 20, 99, 100, 511, 512, 4095, 4097, 8000] {
        let _ = block_on(memory().restore_image(b"main", &image[..n.min(image.len())]));
        let _ = block_on(memory().restore_image(b"main", &vec![0xa5; n]));
    }
    assert!(block_on(db.restore_image(b"main", b"not a database")).is_err());
    assert_eq!(rows(&mut db, "SELECT a FROM t"), ["1"]);
}

#[test]
fn a_read_only_file_is_not_written() {
    let path = common::temp_db("shell-api-ro");
    assert!(FileStorage::open_read_only(&path).is_err());
    assert!(!path.exists());
    let mut db = file(&path);
    rows(&mut db, "CREATE TABLE t(a)");
    rows(&mut db, "INSERT INTO t VALUES (1)");
    let image = block_on(db.backup_image(b"main")).expect("backup");
    drop(db);
    let before = std::fs::read(&path).expect("read");

    let mut db = read_only(&path);
    assert_eq!(rows(&mut db, "SELECT a FROM t"), ["1"]);
    for sql in [
        "INSERT INTO t VALUES (2)",
        "DELETE FROM t",
        "CREATE TABLE u(a)",
        "DROP TABLE t",
        "PRAGMA user_version = 5",
        "VACUUM",
    ] {
        assert_eq!(kind(&mut db, sql), SchemaKind::ReadOnlyDatabase, "{sql}");
    }
    assert!(block_on(db.restore_image(b"main", image.as_slice())).is_err());
    // Its temporary tables are its own.
    rows(&mut db, "CREATE TEMP TABLE s AS SELECT a + 1 AS b FROM t");
    assert_eq!(rows(&mut db, "SELECT b FROM s"), ["2"]);
    // A file it attaches is read only too, and is not created.
    let other = path.with_file_name("other.db");
    let attach = format!("ATTACH '{}' AS o", other.display());
    assert_eq!(kind(&mut db, &attach), SchemaKind::CannotOpenDatabase);
    assert_eq!(
        db.error_message(),
        format!("unable to open database: {}", other.display())
    );
    assert!(!other.exists());
    std::fs::copy(&path, &other).expect("copy");
    rows(&mut db, &attach);
    assert_eq!(rows(&mut db, "SELECT a FROM o.t"), ["1"]);
    assert_eq!(
        kind(&mut db, "INSERT INTO o.t VALUES (2)"),
        SchemaKind::ReadOnlyDatabase
    );
    drop(db);
    assert_eq!(std::fs::read(&path).expect("read"), before);
    assert_eq!(std::fs::read(&other).expect("read"), before);
}

#[test]
fn depth_limits_change_on_an_open_connection() {
    let mut db = memory();
    let deep = "SELECT 1+1+1+1+1+1+1";
    assert_eq!(rows(&mut db, deep), ["7"]);
    db.set_depth_limits(Some(5), None, None);
    assert!(block_on(try_rows(&mut db, deep, &[])).is_err());
    assert_eq!(
        db.error_message(),
        "Expression tree is too large (maximum depth 5)"
    );
    db.set_depth_limits(Some(100), None, None);
    assert_eq!(rows(&mut db, deep), ["7"]);
}

/// Regression: a parameter in a table-valued function's arguments was
/// left unbound and read as NULL, a silent wrong answer.
#[test]
fn parameters_bind_in_function_arguments() {
    let mut db = memory();
    rows(&mut db, "CREATE TABLE t(a, b)");
    let one = Value::Integer(1);
    let four = Value::Integer(4);
    for (sql, params, want) in [
        (
            "SELECT value FROM json_each(?1)",
            &[Value::Text(b"[5,6]")][..],
            &["5", "6"][..],
        ),
        (
            "SELECT name FROM pragma_table_info(?1)",
            &[Value::Text(b"t")],
            &["a", "b"],
        ),
        (
            "SELECT value FROM generate_series(?1, ?2)",
            &[one, four],
            &["1", "2", "3", "4"],
        ),
        (
            "SELECT (SELECT sum(value) FROM generate_series(1, ?1))",
            &[four],
            &["10"],
        ),
        (
            "WITH c AS (SELECT value v FROM json_each(?1)) SELECT max(v) FROM c",
            &[Value::Text(b"[5,6]")],
            &["6"],
        ),
    ] {
        let got =
            block_on(try_rows(&mut db, sql, params)).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(got, want, "{sql}");
    }
}
