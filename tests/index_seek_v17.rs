//! Index seeks compare the entries they visit in the page image
//! (`btree::LazyPage::search`). Each answer through an index is held
//! against a scan of the same rows (`+k`: no index), for keys that fit
//! the page, keys that spill to overflow pages, and UTF-16 databases,
//! whose records are transcoded before they are compared.
#![cfg(all(feature = "max", feature = "std"))]

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

type Db = Connection<MemStorage>;

fn rows(db: &mut Db, sql: &str) -> Vec<String> {
    block_on(async {
        let mut st = db.prepare(sql).await.expect(sql);
        let mut out = Vec::new();
        while st.step().await.expect(sql) == Step::Row {
            let b = st.column_bytes(0).unwrap_or(&[]);
            out.push(String::from_utf8_lossy(b).into_owned());
        }
        out
    })
}

/// A key as an SQL expression: short ones, NULLs, numbers, and texts
/// of up to 3,000 characters that differ only at their end.
fn key(i: i64) -> String {
    match i % 7 {
        0 => "NULL".into(),
        1 => format!("{}", i * 37 % 101),
        2 => format!("{}.5", i * 37 % 101),
        3 => format!("x'{:04x}'", i * 37 % 65_536),
        4 => format!("'é{}'", i * 37 % 101),
        5 => format!("printf('%.*c%d', {}, 'k', {})", i % 3 * 1_500 + 1, i % 50),
        _ => format!("'Key{}'", i * 37 % 101),
    }
}

fn check(encoding: &str) {
    let mut db = block_on(Connection::open(MemStorage::new(), Config::default())).expect("open");
    let db = &mut db;
    rows(db, &format!("PRAGMA encoding = '{encoding}'"));
    rows(db, "CREATE TABLE t(id INTEGER PRIMARY KEY, k, b)");
    rows(
        db,
        "CREATE TABLE w(k, b, c, PRIMARY KEY(k DESC, b)) WITHOUT ROWID",
    );
    rows(db, "BEGIN");
    for i in 0..210 {
        let k = key(i);
        rows(db, &format!("INSERT INTO t VALUES ({i}, {k}, {})", i % 5));
        if k != "NULL" {
            rows(db, &format!("INSERT INTO w VALUES ({k}, {i}, {})", i % 5));
        }
    }
    rows(db, "COMMIT");
    let mut found = 0;
    for index in [
        "t(k)",
        "t(k DESC, b)",
        "t(k COLLATE NOCASE, b DESC)",
        "w(c, k)",
    ] {
        rows(db, "DROP INDEX IF EXISTS x");
        rows(db, &format!("CREATE INDEX x ON {index}"));
        let coll = if index.contains("NOCASE") {
            " COLLATE NOCASE"
        } else {
            ""
        };
        for i in (1..210).step_by(46) {
            for op in ["=", "<", ">="] {
                // Hits, and a key just past one.
                for k in [key(i), format!("{} || '!'", key(i))] {
                    for (from, extra, by) in [("t", "", "id"), ("w", " AND c = 2", "b")] {
                        let tail = format!("{op} ({k}){coll}{extra} ORDER BY +{by}");
                        let seek =
                            rows(db, &format!("SELECT {by} || '' FROM {from} WHERE k {tail}"));
                        let scan = rows(
                            db,
                            &format!("SELECT {by} || '' FROM {from} WHERE +k {tail}"),
                        );
                        found += seek.len();
                        assert_eq!(seek, scan, "{encoding}, {index}: {from}.k {tail}");
                    }
                }
            }
        }
    }
    assert!(found > 2_000, "only {found} rows");
    assert_eq!(rows(db, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn seeks_agree_with_scans() {
    check("UTF-8");
}

#[test]
fn seeks_agree_with_scans_utf16le() {
    check("UTF-16le");
}

#[test]
fn seeks_agree_with_scans_utf16be() {
    check("UTF-16be");
}
