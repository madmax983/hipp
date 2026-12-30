//! The catalog after a schema change (`schema::extend_catalog`) is the
//! one read afresh from the file, entry for entry.

use super::*;
use crate::storage::{MemStorage, block_on};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

type Conn = Connection<MemStorage>;

fn open() -> Conn {
    block_on(Connection::open(MemStorage::new(), Config::default())).unwrap()
}

fn run(c: &mut Conn, sql: &str) -> Result<Vec<String>, crate::storage::MemError> {
    block_on(async {
        let mut out = Vec::new();
        let mut st = c.prepare(sql).await?;
        while st.step().await? == Step::Row {
            let mut row = Vec::new();
            for i in 0..st.column_count() {
                row.push(match st.column_value(i) {
                    Some(Value::Text(t)) => String::from_utf8_lossy(t).into_owned(),
                    v => format!("{v:?}"),
                });
            }
            out.push(row.join("|"));
        }
        Ok(out)
    })
}

/// Every entry, each handle as the bytes it stands for.
fn dump(c: &Conn) -> String {
    let k = &c.catalog;
    let raw = format!(
        "{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{}",
        k.objects, k.tables, k.vtabs, k.indexes, k.views, k.triggers, k.schema_table, k.cookie
    );
    let mut out = String::new();
    let mut rest = raw.as_str();
    while let Some(at) = rest.find("ABytes {") {
        let (head, tail) = rest.split_at(at);
        let end = tail.find('}').unwrap();
        let mut nums = tail[..end]
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse::<u32>().ok());
        let (pos, len) = (nums.next().unwrap(), nums.next().unwrap());
        let h = crate::arena::ABytes { pos, len };
        out.push_str(head);
        out.push_str(&String::from_utf8_lossy(handle_bytes(&c.catalog_arena, h)));
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Run `sql`; the catalog it leaves is the file's. Whether the catalog
/// held before was added to (its arena was not emptied).
fn step(c: &mut Conn, sql: &str) -> bool {
    let mark = c.catalog_arena.alloc_copy_handle(b"\x01mark\x02").unwrap();
    run(c, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let kept = handle_bytes(&c.catalog_arena, mark) == b"\x01mark\x02";
    let got = dump(c);
    c.catalog = Catalog::empty(0);
    block_on(c.rebuild_catalog()).unwrap();
    assert_eq!(got, dump(c), "after {sql}");
    kept
}

#[test]
fn a_create_adds_to_the_catalog() {
    let mut c = open();
    // (An empty catalog has the schema table's own entry to keep.)
    for sql in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, b TEXT DEFAULT 'x' UNIQUE, c REAL DEFAULT (1+2))",
        "CREATE TABLE w (k TEXT, n INT, u INT UNIQUE, PRIMARY KEY (k, n)) WITHOUT ROWID",
        "CREATE INDEX a_c ON a (c DESC, b COLLATE NOCASE)",
        "CREATE TABLE s (id INTEGER PRIMARY KEY AUTOINCREMENT, v ANY CHECK (v > 0)) STRICT",
        "CREATE INDEX w_n ON w (n)",
        "CREATE TABLE w2 (k PRIMARY KEY, v AS (k || 'z') STORED, u UNIQUE) WITHOUT ROWID",
        "CREATE INDEX a_e ON a (lower(b)) WHERE c > 1",
        "CREATE VIEW v AS SELECT a.*, w.n AS m FROM a JOIN w ON w.u = a.id",
        "CREATE VIEW vv (x, y) AS SELECT id, m FROM v",
        "CREATE TRIGGER t AFTER UPDATE OF b ON a WHEN new.id > 1 BEGIN DELETE FROM w; END",
        "CREATE VIRTUAL TABLE f USING fts5(body)",
        "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1)",
        "CREATE TABLE copy AS SELECT * FROM v",
        "CREATE TRIGGER vt INSTEAD OF INSERT ON v BEGIN SELECT 1; END",
        "CREATE UNIQUE INDEX w_u2 ON w2 (v)",
    ] {
        assert!(step(&mut c, sql), "read again: {sql}");
    }
}

#[test]
fn other_changes_read_the_schema_again() {
    let mut c = open();
    step(&mut c, "CREATE TABLE a (x, y)");
    step(&mut c, "CREATE TABLE b (x UNIQUE, y)");
    step(&mut c, "CREATE INDEX a_x ON a (x)");
    // Its columns are known only once `later` is there.
    step(&mut c, "CREATE VIEW early AS SELECT * FROM later");
    assert!(!step(&mut c, "CREATE TABLE later (p, q)"));
    assert_eq!(
        run(&mut c, "SELECT count(*) FROM early").unwrap(),
        ["Some(Integer(0))"]
    );
    for sql in [
        "ALTER TABLE a ADD COLUMN z DEFAULT 5",
        "ALTER TABLE b RENAME COLUMN y TO yy",
        "DROP INDEX a_x",
        "DROP TABLE a",
        "VACUUM",
    ] {
        assert!(!step(&mut c, sql), "kept: {sql}");
    }
    assert!(step(&mut c, "CREATE TABLE a (other)"));
    assert_eq!(
        run(&mut c, "SELECT name FROM pragma_table_info('a')").unwrap(),
        ["other"]
    );
}

#[test]
fn a_rolled_back_create_is_forgotten() {
    let mut c = open();
    step(&mut c, "CREATE TABLE a (x)");
    step(&mut c, "BEGIN");
    step(&mut c, "CREATE TABLE b (x)");
    step(&mut c, "SAVEPOINT s");
    step(&mut c, "CREATE TABLE c (old)");
    step(&mut c, "CREATE INDEX a_x ON a (x)");
    step(&mut c, "ROLLBACK TO s");
    assert!(run(&mut c, "SELECT * FROM c").is_err());
    step(&mut c, "CREATE TABLE c (new)");
    assert_eq!(run(&mut c, "SELECT new FROM c").unwrap().len(), 0);
    step(&mut c, "ROLLBACK");
    assert!(run(&mut c, "SELECT * FROM b").is_err());
    step(&mut c, "CREATE TABLE b (again)");
    assert_eq!(run(&mut c, "SELECT again FROM b").unwrap().len(), 0);
}

/// A DEFAULT is folded when the schema is read, with the functions
/// there are then; the entries follow a change of them, and of the
/// collations.
#[test]
fn functions_and_collations_made_later_count() {
    let mut c = open();
    step(&mut c, "CREATE TABLE a (x, y DEFAULT (abs(-3)))");
    c.create_scalar_function("abs", 1, crate::FunctionFlags::DETERMINISTIC, |_| Ok(7i64))
        .unwrap();
    assert!(!step(&mut c, "CREATE TABLE b (x)"));
    assert!(step(&mut c, "CREATE TABLE c (x)"));
    c.create_collation("rev", |a, b| b.cmp(a)).unwrap();
    step(&mut c, "CREATE TABLE d (x COLLATE rev)");
    c.create_collation("rev", |a, b| a.cmp(b)).unwrap();
    step(&mut c, "CREATE INDEX d_x ON d (x)");
}
