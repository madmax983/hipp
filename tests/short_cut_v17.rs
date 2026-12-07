//! v0.17 (#44): the pin's `whereShortCut` and EXPLAIN QUERY PLAN's
//! COVERING on an expression index.
//!
//! A lone FROM source whose rowid, or every key of a UNIQUE
//! non-partial index, is bound by `=` skips the pin's cost search
//! (`whereShortCut`). That loop is covering only by its columns: the
//! expressions an index holds do not count (`whereIsCoveringIndex` is
//! never asked). So `SELECT id FROM t WHERE lower(a) = 'x'` over a
//! UNIQUE index on `lower(a)` prints `USING INDEX`, while a range,
//! an IN list, `IS`, a join or `INDEXED BY` prints `USING COVERING
//! INDEX` (the cost search's `WHERE_EXPRIDX`). The rowid shortcut
//! comes first: `lower(a) = 'x' AND id = 1` is a rowid lookup.
//!
//! Each plan line below is SQLite 3.54.1's (`where.c` at
//! `version-3.54.1`, checked against 3.53.1's answers). The issue's
//! own query is pinned in every profile with `explain`; the rest need
//! the pin's planner (`planner`, xl), as max plans with its own
//! simpler model. With the pin as `HIPP_ORACLE`, the plans and rows
//! are compared with it too.
#![cfg(feature = "explain")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

const SCHEMA: &[&str] = &[
    "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, active INTEGER)",
    "INSERT INTO users (email, active) VALUES ('Ann@X.io', 1), ('bob@y.io', 0), ('CAT@z.io', 1)",
    "CREATE UNIQUE INDEX users_email_lower ON users(lower(email))",
    "CREATE INDEX users_active ON users(email) WHERE active = 1",
    "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT NOT NULL, c)",
    "CREATE UNIQUE INDEX tu ON t(lower(a))",
    "CREATE INDEX tn ON t(upper(a))",
    "CREATE UNIQUE INDEX tb ON t(b)",
    "CREATE UNIQUE INDEX tc ON t(c, b+1)",
    "CREATE INDEX tm ON t(c, abs(b))",
    "CREATE TABLE p(id INTEGER PRIMARY KEY, a TEXT, k)",
    "CREATE UNIQUE INDEX pu ON p(lower(a)) WHERE k > 0",
    "CREATE UNIQUE INDEX pv ON p(length(a))",
    "CREATE TABLE u(x INT NOT NULL, y INT NOT NULL, z)",
    "CREATE UNIQUE INDEX uxy ON u(x, y+0)",
    "CREATE TABLE w(a UNIQUE, b, c, d)",
    "CREATE UNIQUE INDEX w1 ON w(b)",
    "CREATE UNIQUE INDEX w2 ON w(c)",
    "CREATE UNIQUE INDEX w3 ON w(d)",
    "INSERT INTO t VALUES(1,'X',1,1),(2,'y',2,2)",
    "INSERT INTO p VALUES(1,'X',1),(2,'yy',0)",
    "INSERT INTO u VALUES(1,2,3)",
    "INSERT INTO w VALUES(1,1,1,1)",
];

/// The issue's query: every profile with `explain` agrees with the pin.
const ISSUE: (&str, &str, &str) = (
    "SELECT id FROM users WHERE lower(email) = 'cat@z.io'",
    "QUERY PLAN\n`--SEARCH users USING INDEX users_email_lower (<expr>=?)\n",
    "3\n",
);

/// `(query, the pin's plan, the pin's rows)`, for the pin's planner.
#[cfg(feature = "planner")]
const PLANNER: &[(&str, &str, &str)] = &[
    (
        "SELECT id FROM t WHERE lower(a)='x'",
        "QUERY PLAN\n`--SEARCH t USING INDEX tu (<expr>=?)\n",
        "1\n",
    ),
    // Not UNIQUE: the cost search, and its WHERE_EXPRIDX.
    (
        "SELECT id FROM t WHERE upper(a)='X'",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tn (<expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM t WHERE lower(a)>'a'",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tu (<expr>>?)\n",
        "1\n2\n",
    ),
    // A plain UNIQUE index is covered by its columns.
    (
        "SELECT id FROM t WHERE b=1",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tb (b=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM t WHERE c=1 AND b+1=2",
        "QUERY PLAN\n`--SEARCH t USING INDEX tc (c=? AND <expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM t WHERE c=1 AND abs(b)=1",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tm (c=? AND <expr>=?)\n",
        "1\n",
    ),
    // An IN list is no shortcut.
    (
        "SELECT id FROM t WHERE lower(a) IN ('x','y')",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tu (<expr>=?)\n",
        "1\n2\n",
    ),
    (
        "SELECT lower(a) FROM t WHERE lower(a)='x'",
        "QUERY PLAN\n`--SEARCH t USING INDEX tu (<expr>=?)\n",
        "x\n",
    ),
    (
        "SELECT count(*) FROM t WHERE lower(a)='x'",
        "QUERY PLAN\n`--SEARCH t USING INDEX tu (<expr>=?)\n",
        "1\n",
    ),
    // IS only for an index whose keys are NOT NULL columns.
    (
        "SELECT id FROM t WHERE lower(a) IS 'x'",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tu (<expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM t INDEXED BY tu WHERE lower(a)='x'",
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX tu (<expr>=?)\n",
        "1\n",
    ),
    // Two sources: no shortcut.
    (
        "SELECT t.id FROM t, p WHERE lower(t.a)='x' AND p.id=t.id",
        "QUERY PLAN\n|--SEARCH t USING COVERING INDEX tu (<expr>=?)\n`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)\n",
        "1\n",
    ),
    // A partial index is no shortcut.
    (
        "SELECT id FROM p WHERE lower(a)='x' AND k>0",
        "QUERY PLAN\n`--SEARCH p USING INDEX pu (<expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM p WHERE length(a)=1",
        "QUERY PLAN\n`--SEARCH p USING INDEX pv (<expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT x FROM u WHERE x=1 AND y+0=2",
        "QUERY PLAN\n`--SEARCH u USING INDEX uxy (x=? AND <expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT x FROM u WHERE x=1 AND y+0 IS 2",
        "QUERY PLAN\n`--SEARCH u USING COVERING INDEX uxy (x=? AND <expr>=?)\n",
        "1\n",
    ),
    (
        "SELECT (SELECT id FROM t WHERE lower(a)='x')",
        "QUERY PLAN\n|--SCAN CONSTANT ROW\n`--SCALAR SUBQUERY 1\n   `--SEARCH t USING INDEX tu (<expr>=?)\n",
        "1\n",
    ),
    // The rowid shortcut comes first.
    (
        "SELECT id FROM t WHERE lower(a)='x' AND id=1",
        "QUERY PLAN\n`--SEARCH t USING INTEGER PRIMARY KEY (rowid=?)\n",
        "1\n",
    ),
    (
        "SELECT id FROM t WHERE lower(a)=(SELECT 'x')",
        "QUERY PLAN\n|--SEARCH t USING INDEX tu (<expr>=?)\n`--SCALAR SUBQUERY 1\n   `--SCAN CONSTANT ROW\n",
        "1\n",
    ),
    // The first UNIQUE index in the pin's `pIndex` order.
    (
        "SELECT * FROM w WHERE a=1 AND b=1 AND c=1 AND d=1",
        "QUERY PLAN\n`--SEARCH w USING INDEX w3 (d=?)\n",
        "1|1|1|1\n",
    ),
    (
        "SELECT * FROM w WHERE a=1 AND b=1",
        "QUERY PLAN\n`--SEARCH w USING INDEX w1 (b=?)\n",
        "1|1|1|1\n",
    ),
];

/// One statement's rows in the shell's list rendering (integers and
/// text only here).
async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> String {
    let mut q = db.prepare(sql).await.expect(sql);
    let mut out = String::new();
    while q.step().await.expect(sql) == Step::Row {
        for i in 0..q.column_count() {
            if i > 0 {
                out.push('|');
            }
            match q.column_value(i) {
                Some(Value::Integer(v)) => out.push_str(&v.to_string()),
                Some(Value::Text(b)) => out.push_str(core::str::from_utf8(b).expect("utf8")),
                Some(Value::Null) | None => {}
                Some(v) => panic!("{sql}: unexpected {v:?}"),
            }
        }
        out.push('\n');
    }
    out
}

/// The pin shell's rendering of EXPLAIN QUERY PLAN's rows.
async fn plan(db: &mut Connection<MemStorage>, sql: &str) -> String {
    let mut st = db
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .await
        .expect(sql);
    let mut r: Vec<(i64, i64, String)> = Vec::new();
    while st.step().await.expect(sql) == Step::Row {
        let d = st.column_bytes(3).expect("detail");
        r.push((
            st.column_i64(0).expect("id"),
            st.column_i64(1).expect("parent"),
            String::from_utf8(d.to_vec()).expect("utf8"),
        ));
    }
    fn level(r: &[(i64, i64, String)], parent: i64, prefix: &mut String, out: &mut String) {
        let kids: Vec<&(i64, i64, String)> = r.iter().filter(|x| x.1 == parent).collect();
        for (i, k) in kids.iter().enumerate() {
            let more = i + 1 < kids.len();
            out.push_str(prefix);
            out.push_str(if more { "|--" } else { "`--" });
            out.push_str(&k.2);
            out.push('\n');
            let n = prefix.len();
            prefix.push_str(if more { "|  " } else { "   " });
            level(r, k.0, prefix, out);
            prefix.truncate(n);
        }
    }
    let mut out = String::from("QUERY PLAN\n");
    level(&r, 0, &mut String::new(), &mut out);
    out
}

async fn seeded() -> Connection<MemStorage> {
    let mut db = Connection::open(MemStorage::new(), Config::default())
        .await
        .expect("open");
    for s in SCHEMA {
        let mut st = db.prepare(s).await.expect(s);
        while st.step().await.expect(s) == Step::Row {}
    }
    db
}

fn check(cases: &[(&str, &str, &str)]) {
    block_on(async {
        let mut db = seeded().await;
        let mut bad = Vec::new();
        for (q, want_plan, want_rows) in cases {
            let p = plan(&mut db, q).await;
            let r = rows(&mut db, q).await;
            if p != *want_plan || r != *want_rows {
                bad.push(format!(
                    "{q}\n  want plan {want_plan:?} rows {want_rows:?}\n  got  plan {p:?} rows {r:?}"
                ));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    });
}

#[test]
fn issue_query_prints_using_index() {
    check(&[ISSUE]);
}

#[cfg(feature = "planner")]
#[test]
fn short_cut_plans_match_the_pin() {
    check(PLANNER);
}

/// The same answers from the pin itself, when it is the oracle.
#[cfg(feature = "planner")]
#[test]
fn short_cut_plans_match_the_live_pin() {
    if !common::oracle().exists() || !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the 3.54.1 pin");
        return;
    }
    let path = common::temp_db("v17-shortcut");
    common::cli(&path, &(SCHEMA.join(";\n") + ";"));
    for (q, want_plan, want_rows) in core::iter::once(&ISSUE).chain(PLANNER.iter()) {
        assert_eq!(
            common::cli(&path, &format!("EXPLAIN QUERY PLAN {q};")),
            *want_plan,
            "{q}"
        );
        assert_eq!(common::cli(&path, &format!("{q};")), *want_rows, "{q}");
    }
}
