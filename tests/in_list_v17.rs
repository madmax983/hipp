//! `x [NOT] IN (list)` over many rows (v0.17). After its first few rows a
//! statement searches a sorted copy of a list of literals; those rows
//! compare item by item. So each row's answer in a query over the
//! whole table must be the answer of a query over that row alone.
#![cfg(feature = "full")]

use hipp::record::Value;
use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

type Db = Connection<MemStorage>;

fn open() -> Db {
    block_on(Connection::open(MemStorage::new(), Config::default())).expect("open")
}

/// Every row's integers and texts ("-" for NULL).
fn rows(db: &mut Db, sql: &str) -> Vec<Vec<String>> {
    block_on(async {
        let mut st = db
            .prepare(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let mut out = Vec::new();
        while st.step().await.unwrap_or_else(|e| panic!("{sql}: {e:?}")) == Step::Row {
            let row = (0..st.column_count()).map(|i| match st.column_value(i) {
                Some(Value::Integer(v)) => v.to_string(),
                Some(Value::Text(t)) => String::from_utf8_lossy(t).into_owned(),
                _ => "-".into(),
            });
            out.push(row.collect());
        }
        out
    })
}

const VALUES: [&str; 22] = [
    "NULL",
    "0",
    "1",
    "-1",
    "2",
    "1.0",
    "1.5",
    "-1.5",
    "9007199254740993",
    "9007199254740992.0",
    "9223372036854775807",
    "1e300",
    "''",
    "'1'",
    "'1.0'",
    "' 1'",
    "'a'",
    "'A'",
    "'a  '",
    "'b'",
    "x'61'",
    "x'31'",
];

const LISTS: [&str; 9] = [
    "1, 2",
    "2, 1, 1, -1, 2",
    "'b', 'A', 'a', '1'",
    "'a', x'61', 1.5, NULL, '1.0'",
    "NULL, NULL",
    "9007199254740992, 9007199254740993.0, 1e300",
    "'1', 2, x'31', -1.5, '', 'a '",
    "9223372036854775807, -1, '1.5', 0",
    // Computed on every row.
    "id - 1, 1, 'a'",
];

const LEFT: [&str; 10] = [
    "i",
    "r",
    "t",
    "n",
    "nc",
    "rt",
    "+i",
    "t COLLATE NOCASE",
    "CAST(t AS INTEGER)",
    "id",
];

fn fixture() -> Db {
    let mut db = open();
    rows(
        &mut db,
        "CREATE TABLE v (id INTEGER PRIMARY KEY, i INTEGER, r REAL, t TEXT, n, \
         nc TEXT COLLATE NOCASE, rt TEXT COLLATE RTRIM)",
    );
    for (k, v) in VALUES.iter().enumerate() {
        rows(
            &mut db,
            &format!("INSERT INTO v VALUES ({k}, {v}, {v}, {v}, {v}, {v}, {v})"),
        );
    }
    db
}

#[test]
fn many_rows_answer_as_one_row_does() {
    let mut db = fixture();
    for left in LEFT {
        for list in LISTS {
            for not in ["", "NOT "] {
                let test = format!("{left} {not}IN ({list})");
                let all = rows(&mut db, &format!("SELECT id, {test} FROM v ORDER BY id"));
                assert_eq!(all.len(), VALUES.len());
                let mut kept = Vec::new();
                for (k, row) in all.iter().enumerate() {
                    let one = rows(&mut db, &format!("SELECT id, {test} FROM v WHERE id = {k}"));
                    assert_eq!(
                        one,
                        std::slice::from_ref(row),
                        "{test}, value {}",
                        VALUES[k]
                    );
                    if row[1] == "1" {
                        kept.push(vec![row[0].clone()]);
                    }
                }
                let found = rows(
                    &mut db,
                    &format!("SELECT id FROM v WHERE {test} ORDER BY id"),
                );
                assert_eq!(found, kept, "WHERE {test}");
            }
        }
    }
}

/// Answers of SQLite itself.
#[test]
fn known_answers() {
    let mut db = fixture();
    let mut ids = |test: &str| -> Vec<String> {
        rows(
            &mut db,
            &format!("SELECT id FROM v WHERE {test} ORDER BY id"),
        )
        .into_iter()
        .flatten()
        .collect()
    };
    assert_eq!(ids("i IN ('1', 2)"), ["2", "4", "5", "13", "14", "15"]);
    assert_eq!(ids("n IN ('1', 2)"), ["4", "13"]);
    assert_eq!(ids("nc IN ('A', 'B')"), ["16", "17", "19"]);
    assert_eq!(ids("rt IN ('a', 'x')"), ["16", "18"]);
    assert_eq!(ids("t NOT IN ('a', NULL)"), [""; 0]);
    assert_eq!(ids("n IN (9007199254740993, 5)"), ["8"]);
}

/// A new set of bound values is a new list.
#[cfg(feature = "params")]
#[test]
fn rebinding_changes_the_list() {
    let mut db = fixture();
    block_on(async {
        let mut st = db
            .prepare("SELECT count(*) FROM v WHERE n IN (?1, ?2) OR id IN (?1, ?3)")
            .await
            .expect("prepare");
        for (a, b, c, want) in [
            (1, 2, 3, 5),
            (-1, 0, 21, 3),
            (100, 101, 102, 0),
            (1, 2, 3, 5),
        ] {
            st.bind_i64(1, a).expect("bind");
            st.bind_i64(2, b).expect("bind");
            st.bind_i64(3, c).expect("bind");
            assert_eq!(st.step().await.expect("step"), Step::Row);
            assert_eq!(st.column_i64(0), Some(want), "{a}, {b}, {c}");
            st.reset();
        }
    });
}

/// Writes test the same lists.
#[test]
fn writes_and_grouped_rows() {
    let mut db = open();
    rows(
        &mut db,
        "CREATE TABLE w (id INTEGER PRIMARY KEY, g INT, t TEXT)",
    );
    for k in 0..60 {
        rows(
            &mut db,
            &format!("INSERT INTO w VALUES ({k}, {}, 'k{}')", k % 7, k % 11),
        );
    }
    rows(
        &mut db,
        "UPDATE w SET t = 'hit' WHERE t IN ('k9', 'k1', 'k5')",
    );
    rows(&mut db, "DELETE FROM w WHERE t NOT IN ('hit', 'k2', 'k0')");
    let n = rows(
        &mut db,
        "SELECT t, count(*), sum(g IN (6, 1, 3)) FROM w GROUP BY t HAVING t IN ('k2', 'hit') ORDER BY t",
    );
    assert_eq!(n, [["hit", "16", "7"], ["k2", "6", "3"]]);
}
