//! v0.17 (issue #55): the settings pragmas (`pragma_settings`) and the
//! `pragma_*` table functions (`pragma_tables`) through the library
//! API. Their answers are compared with the pin in
//! `hipp-cli/tests/cli_v17_pragma_rest.rs`; here is what the shell
//! cannot show: the library's defaults, the row a counted write
//! returns, and a table function's nested PRAGMA inside a transaction,
//! a write and a trigger.

#![cfg(all(feature = "pragma_settings", feature = "pragma_tables"))]

use hipp::error::SchemaKind;
use hipp::storage::block_on;
use hipp::{Config, Connection, Error, MemStorage, Step, Value};

type Db = Connection<MemStorage>;

async fn open() -> Db {
    Connection::open(MemStorage::memory_db(), Config::default())
        .await
        .expect("open")
}

/// Every row of `sql`, columns joined with `|`.
async fn rows(db: &mut Db, sql: &str) -> Result<Vec<String>, SchemaKind> {
    let kind = |e| match e {
        Error::Schema { kind } => kind,
        e => panic!("{sql}: {e:?}"),
    };
    let mut q = db.prepare(sql).await.map_err(kind)?;
    let mut out = Vec::new();
    while q.step().await.map_err(kind)? == Step::Row {
        let mut l = Vec::new();
        for i in 0..q.column_count() {
            l.push(match q.column_value(i) {
                Some(Value::Integer(v)) => v.to_string(),
                Some(Value::Text(t)) => String::from_utf8_lossy(t).to_string(),
                v => format!("{v:?}"),
            });
        }
        out.push(l.join("|"));
    }
    Ok(out)
}

async fn all(db: &mut Db, script: &[&str]) {
    for s in script {
        rows(db, s).await.unwrap_or_else(|k| panic!("{s}: {k:?}"));
    }
}

#[test]
fn the_library_trusts_its_schema_until_told_not_to() {
    block_on(async {
        let mut db = open().await;
        all(
            &mut db,
            &[
                "CREATE TABLE t(a, b)",
                "CREATE VIEW v AS SELECT name FROM pragma_table_info('t')",
                "CREATE VIEW m AS SELECT median(a) FROM t",
                "CREATE VIEW s AS SELECT count(*) FROM dbstat",
                "CREATE TEMP VIEW w AS SELECT name FROM pragma_table_info('t')",
            ],
        )
        .await;
        assert_eq!(rows(&mut db, "PRAGMA trusted_schema").await.unwrap(), ["1"]);
        assert_eq!(rows(&mut db, "SELECT * FROM v").await.unwrap(), ["a", "b"]);
        // `dbstat` is refused in the schema whatever the setting.
        assert_eq!(
            rows(&mut db, "SELECT * FROM s").await,
            Err(SchemaKind::UnsafeVirtualTable)
        );
        db.set_trusted_schema(false);
        assert_eq!(rows(&mut db, "PRAGMA trusted_schema").await.unwrap(), ["0"]);
        assert_eq!(
            rows(&mut db, "SELECT * FROM v").await,
            Err(SchemaKind::UnsafeVirtualTable)
        );
        assert!(
            db.error_message()
                .starts_with("unsafe use of virtual table \"pragma_table_info\"")
        );
        assert_eq!(
            rows(&mut db, "SELECT * FROM m").await,
            Err(SchemaKind::UnsafeFunction)
        );
        // The connection's own statements and TEMP objects are not the
        // schema's.
        assert_eq!(rows(&mut db, "SELECT * FROM w").await.unwrap(), ["a", "b"]);
        assert_eq!(
            rows(&mut db, "SELECT count(*)>0 FROM dbstat")
                .await
                .unwrap(),
            ["1"]
        );
        db.set_trusted_schema(true);
        assert_eq!(rows(&mut db, "SELECT * FROM v").await.unwrap(), ["a", "b"]);
    });
}

#[test]
fn a_counted_write_returns_one_row_and_resets() {
    block_on(async {
        let mut db = open().await;
        all(&mut db, &["CREATE TABLE t(a)", "PRAGMA count_changes=1"]).await;
        let mut q = db.prepare("INSERT INTO t VALUES(1),(2)").await.unwrap();
        assert_eq!(q.column_count(), 1);
        assert_eq!(q.step().await.unwrap(), Step::Row);
        assert_eq!(q.column_value(0), Some(Value::Integer(2)));
        assert_eq!(q.step().await.unwrap(), Step::Done);
        drop(q);
        assert_eq!(rows(&mut db, "DELETE FROM t").await.unwrap(), ["2"]);
        // Off again: no row.
        all(&mut db, &["PRAGMA count_changes=0"]).await;
        assert!(
            rows(&mut db, "INSERT INTO t VALUES(1)")
                .await
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn a_nested_pragma_leaves_the_transaction_and_the_write_alone() {
    block_on(async {
        let mut db = open().await;
        all(
            &mut db,
            &[
                "CREATE TABLE t(a, b)",
                "CREATE TABLE log(x)",
                "CREATE TRIGGER tr AFTER INSERT ON t BEGIN
                   INSERT INTO log SELECT name || new.a FROM pragma_table_info('t');
                 END",
                "BEGIN",
                "INSERT INTO t VALUES(1, 2)",
                "SAVEPOINT s",
                "INSERT INTO log SELECT p.name FROM sqlite_master m
                   JOIN pragma_table_info(m.name) p WHERE m.type = 'table'",
            ],
        )
        .await;
        assert_eq!(
            rows(&mut db, "SELECT x FROM log ORDER BY rowid")
                .await
                .unwrap(),
            ["a1", "b1", "a", "b", "x"]
        );
        all(&mut db, &["ROLLBACK TO s"]).await;
        assert_eq!(
            rows(&mut db, "SELECT count(*) FROM log").await.unwrap(),
            ["2"]
        );
        all(&mut db, &["ROLLBACK"]).await;
        assert_eq!(
            rows(&mut db, "SELECT count(*) FROM log").await.unwrap(),
            ["0"]
        );
        assert_eq!(
            rows(&mut db, "PRAGMA integrity_check").await.unwrap(),
            ["ok"]
        );
    });
}

#[test]
fn settings_are_per_connection() {
    block_on(async {
        let (mut a, mut b) = (open().await, open().await);
        all(
            &mut a,
            &[
                "PRAGMA reverse_unordered_selects=1",
                "PRAGMA automatic_index=0",
            ],
        )
        .await;
        for (p, x, y) in [
            ("reverse_unordered_selects", "1", "0"),
            ("automatic_index", "0", "1"),
        ] {
            let q = format!("PRAGMA {p}");
            assert_eq!(rows(&mut a, &q).await.unwrap(), [x]);
            assert_eq!(rows(&mut b, &q).await.unwrap(), [y]);
        }
    });
}
