//! v0.17 fix (#54, ungated): `CREATE TABLE` refuses a column name used
//! twice, as the pin does (`duplicate column name: a`). hipp stored
//! such a table, whose schema the pin then refuses to load.

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, MemStorage, SchemaKind, Step};

fn create(sql: &str) -> Result<(), Error<hipp::storage::MemError>> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut st = db.prepare(sql).await?;
        while let Step::Row = st.step().await? {}
        Ok(())
    })
}

#[test]
fn a_repeated_column_name_is_refused() {
    for sql in [
        "CREATE TABLE x(a, a)",
        "CREATE TABLE x(a INTEGER, b, A TEXT)",
        "CREATE TABLE x(\"a\", [A])",
    ] {
        assert!(
            matches!(
                create(sql),
                Err(Error::Schema {
                    kind: SchemaKind::DuplicateColumn
                })
            ),
            "{sql}"
        );
    }
    assert!(create("CREATE TABLE x(a, b, c)").is_ok());
}
