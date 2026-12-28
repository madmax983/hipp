//! Foreign-key child rows found through an index (`foreign_keys`): with
//! any index on the child key, or none, the same writes succeed, fail and
//! act alike. The tables hold the values and column types for which an
//! index in another order would miss rows.
#![cfg(feature = "foreign_keys")]

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

/// Each statement's rows, or `error`.
async fn run(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(mut st) = db.prepare(sql).await else {
        return vec!["error".into()];
    };
    loop {
        match st.step().await {
            Ok(Step::Row) => out.push(
                st.column_bytes(0)
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default(),
            ),
            Ok(Step::Done) => return out,
            Err(_) => {
                out.push("error".into());
                return out;
            }
        }
    }
}

fn answers(index: &str, stmts: &[String]) -> Vec<Vec<String>> {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut out = Vec::new();
        for (i, s) in stmts.iter().enumerate() {
            let r = run(&mut db, s).await;
            // The tables come first, then the index.
            if i == 1 && !index.is_empty() {
                assert!(run(&mut db, index).await.is_empty(), "{index}");
            }
            out.push(r);
        }
        assert_eq!(run(&mut db, "PRAGMA integrity_check").await, ["ok"]);
        out
    })
}

const DUMP: &str = "SELECT group_concat(quote(a) || quote(b) || quote(y), ' ') \
     FROM (SELECT * FROM c ORDER BY y)";

/// Deletes and updates of every parent row give the same results under
/// each index as without one; returns those without one.
fn same_under(parent: &str, child: &str, action: &str, indexes: &[&str]) -> Vec<Vec<String>> {
    let mut stmts = vec![
        format!("CREATE TABLE p({parent})"),
        format!("CREATE TABLE c({child} {action})"),
    ];
    let vals = [
        "1", "'1'", "2.0", "'2.0'", "2.5", "'a'", "'A'", "'a '", "x'61'", "NULL",
    ];
    stmts.push("BEGIN".into());
    for (i, v) in vals.iter().enumerate() {
        stmts.push(format!("INSERT OR IGNORE INTO p VALUES({v}, {})", i % 3));
        for (j, w) in ["0", "1", "2", "NULL"].iter().enumerate() {
            stmts.push(format!("INSERT INTO c VALUES({v}, {w}, {})", i * 4 + j));
        }
    }
    stmts.push("COMMIT".into());
    stmts.push("PRAGMA foreign_keys = ON".into());
    for v in vals {
        for sql in [
            format!("UPDATE p SET a = 7 WHERE a = {v}"),
            format!("DELETE FROM p WHERE a = {v}"),
            "DELETE FROM p WHERE a = 7".into(),
        ] {
            stmts.push(sql);
            stmts.push(DUMP.into());
        }
    }
    let want = answers("", &stmts);
    for ix in indexes {
        let got = answers(ix, &stmts);
        for (k, s) in stmts.iter().enumerate() {
            assert_eq!(got[k], want[k], "{parent} / {child} {action} / {ix}: {s}");
        }
    }
    want
}

const ACTIONS: [&str; 4] = [
    "",
    "ON DELETE CASCADE ON UPDATE CASCADE",
    "ON DELETE SET NULL ON UPDATE SET NULL",
    "ON DELETE RESTRICT ON UPDATE RESTRICT",
];

#[test]
fn one_column_keys_of_every_type_and_collation() {
    let check = |p: &str| {
        for c in ["INT", "REAL", "TEXT", "TEXT COLLATE NOCASE", "BLOB"] {
            for act in ACTIONS {
                same_under(
                    &format!("a {p} PRIMARY KEY, b"),
                    &format!("a {c}, b, y, FOREIGN KEY(a) REFERENCES p(a)"),
                    act,
                    &[
                        "CREATE INDEX i ON c(a)",
                        "CREATE INDEX i ON c(a DESC, b)",
                        "CREATE INDEX i ON c(a COLLATE BINARY)",
                        "CREATE INDEX i ON c(a COLLATE NOCASE)",
                        "CREATE INDEX i ON c(b, a)",
                        "CREATE INDEX i ON c(a) WHERE b = 1",
                        "CREATE INDEX i ON c(lower(a))",
                    ],
                );
            }
        }
    };
    std::thread::scope(|s| {
        for p in [
            "INTEGER",
            "INT",
            "REAL",
            "TEXT",
            "TEXT COLLATE NOCASE",
            "BLOB",
        ] {
            s.spawn(move || check(p));
        }
    });
}

#[test]
fn composite_keys_in_any_index_order() {
    for act in ACTIONS {
        for p in ["INT", "TEXT"] {
            same_under(
                &format!("a {p}, b INT, PRIMARY KEY(a, b)"),
                &format!("a {p}, b INT, y, FOREIGN KEY(a, b) REFERENCES p(a, b)"),
                act,
                &[
                    "CREATE INDEX i ON c(a, b)",
                    "CREATE INDEX i ON c(b, a DESC)",
                    "CREATE INDEX i ON c(b, a, y)",
                    "CREATE INDEX i ON c(a)",
                    "CREATE INDEX i ON c(a, y, b)",
                ],
            );
        }
    }
}

/// The child key is the child's rowid, and a tree in one table.
#[test]
fn rowid_keys_and_trees() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut all = Vec::new();
        for sql in [
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE p(id INTEGER PRIMARY KEY, k REAL UNIQUE)",
            "CREATE TABLE d(id INTEGER PRIMARY KEY REFERENCES p(id) ON DELETE CASCADE)",
            "CREATE TABLE e(id INTEGER PRIMARY KEY REFERENCES p(k))",
            "INSERT INTO p VALUES (1, 10), (2, 20), (3, 2.5)",
            "INSERT INTO d VALUES (1), (2)",
            "INSERT INTO e VALUES (20)",
            "DELETE FROM p WHERE id = 1",
            "DELETE FROM p WHERE id = 2",
            "DELETE FROM p WHERE id = 3",
            "SELECT quote(group_concat(id)) FROM d",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, up INT REFERENCES t ON DELETE CASCADE)",
            "CREATE INDEX t_up ON t(up)",
            "INSERT INTO t VALUES (1, 1), (2, 1), (3, 2), (4, NULL), (5, 4)",
            "UPDATE t SET id = 9 WHERE id = 4",
            "DELETE FROM t WHERE id = 1",
            "SELECT quote(group_concat(id)) FROM t",
            "PRAGMA integrity_check",
        ] {
            all.extend(run(&mut db, sql).await);
        }
        assert_eq!(all, ["error", "'2'", "error", "'4,5'", "ok"]);
    });
}
