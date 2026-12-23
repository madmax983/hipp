//! v0.17 index access when a write of an attached or TEMP table reads
//! other databases (leaf `attach_index`, issue #99), differentially vs
//! the pinned oracle (SQLite 3.54.1, live).
//!
//! Such a statement runs on the database it writes; the tables it reads
//! elsewhere used to be read whole before it ran, so a correlated
//! lookup scanned them once per row, EXPLAIN QUERY PLAN showed `SCAN m`,
//! and an unordered `INSERT ... SELECT` gave its rows other rowids than
//! the pin where the pin walks an index. Now each such database is lent
//! to it (`session::far`), planned with its own indexes and statistics
//! and read a page at a time through its own pager.
//!
//! Also here: EXPLAIN QUERY PLAN of a TEMP `INSERT ... SELECT` / `CREATE
//! TABLE ... AS SELECT` (it printed nothing), and parameters in the
//! former (refused before).

#![cfg(all(feature = "attach_index", feature = "planner"))]

mod common;

use hipp::storage::{AttachTarget, MemError, MemSidecar, Sidecar, Storage, block_on};
use hipp::{Config, Connection, FileStorage, MemStorage, Step};
use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, Instant};

fn fresh_dir(tag: &str) -> PathBuf {
    let p = common::temp_db(&format!("v17aix-{tag}"));
    p.parent().expect("dir").to_path_buf()
}

fn value<S: Storage>(q: &hipp::Statement<'_, S>, i: usize, line: &mut String) {
    match q.column_value(i) {
        Some(hipp::Value::Null) | None => {}
        Some(hipp::Value::Integer(v)) => line.push_str(&v.to_string()),
        Some(hipp::Value::Real(f)) => {
            let mut t = hipp::arena::AVec::new();
            hipp::record::render_real(if f == 0.0 { 0.0 } else { f }, &mut t);
            line.push_str(&String::from_utf8_lossy(t.as_slice()));
        }
        Some(hipp::Value::Text(b)) | Some(hipp::Value::Blob(b)) => {
            line.push_str(&String::from_utf8_lossy(b));
        }
    }
}

/// The pin shell's tree of EXPLAIN QUERY PLAN rows (id, parent,
/// detail).
fn tree(rows: &[(i64, i64, String)], out: &mut Vec<String>) {
    fn level(rows: &[(i64, i64, String)], parent: i64, prefix: &mut String, out: &mut Vec<String>) {
        let kids: Vec<&(i64, i64, String)> = rows.iter().filter(|r| r.1 == parent).collect();
        for (i, r) in kids.iter().enumerate() {
            let more = i + 1 < kids.len();
            out.push(format!(
                "{prefix}{}{}",
                if more { "|--" } else { "`--" },
                r.2
            ));
            let n = prefix.len();
            prefix.push_str(if more { "|  " } else { "   " });
            level(rows, r.0, prefix, out);
            prefix.truncate(n);
        }
    }
    if !rows.is_empty() {
        out.push("QUERY PLAN".to_string());
        level(rows, 0, &mut String::new(), out);
    }
}

/// One statement's answer: its output lines, then `!` when it failed.
type Block = Vec<String>;

async fn run_on(db: &mut Connection<FileStorage>, stmts: &[String]) -> Vec<Block> {
    let mut out = Vec::new();
    for sql in stmts.iter() {
        let mut b = Vec::new();
        let eqp = sql.starts_with("EXPLAIN QUERY PLAN");
        let mut plan = Vec::new();
        match db.prepare(sql).await {
            Err(_) => b.push("!".to_string()),
            Ok(mut q) => loop {
                match q.step().await {
                    Ok(Step::Row) if eqp => {
                        let id = q.column_i64(0).unwrap_or(0);
                        let parent = q.column_i64(1).unwrap_or(0);
                        let d =
                            String::from_utf8_lossy(q.column_bytes(3).unwrap_or(b"")).to_string();
                        plan.push((id, parent, d));
                    }
                    Ok(Step::Row) => {
                        let mut l = String::new();
                        for i in 0..q.column_count() {
                            if i > 0 {
                                l.push('|');
                            }
                            value(&q, i, &mut l);
                        }
                        b.push(l);
                    }
                    Ok(Step::Done) => break,
                    Err(_) => {
                        b.push("!".to_string());
                        break;
                    }
                }
            },
        }
        if eqp {
            let failed = b.last().is_some_and(|l| l == "!");
            b.clear();
            tree(&plan, &mut b);
            if failed {
                b.push("!".to_string());
            }
        }
        out.push(b);
    }
    out
}

fn hipp_run(dir: &Path, stmts: &[String]) -> Vec<Block> {
    block_on(async {
        let fs = FileStorage::open(dir.join("main.db")).expect("fs open");
        let mut db = Connection::open(fs, Config::default()).await.expect("open");
        let r = run_on(&mut db, stmts).await;
        db.close().await.expect("close");
        r
    })
}

/// The pin's shell over stdin, one statement per line, each after a
/// marker row: per statement, its output lines and whether it failed.
fn oracle_run(dir: &Path, stmts: &[String]) -> Vec<Block> {
    use std::io::Write;
    let mut child = std::process::Command::new(common::oracle())
        .arg(dir.join("main.db"))
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("oracle runs");
    let mut input = String::new();
    for (i, s) in stmts.iter().enumerate() {
        assert!(!s.contains('\n'), "one statement per line: {s}");
        input.push_str(&format!("SELECT '#~{i}';\n{s};\n"));
    }
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write");
    let out = child.wait_with_output().expect("oracle finishes");
    let mut blocks: Vec<Block> = vec![Vec::new(); stmts.len()];
    let mut cur: Option<usize> = None;
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(n) = l.strip_prefix("#~").and_then(|n| n.parse::<usize>().ok()) {
            cur = Some(n);
            continue;
        }
        if let Some(b) = cur.and_then(|c| blocks.get_mut(c)) {
            b.push(l.to_string());
        }
    }
    for l in String::from_utf8_lossy(&out.stderr).lines() {
        if let Some(i) = l.find(" near line ") {
            let n: String = l[i + 11..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            // Statement k (0-based) is input line 2k + 2.
            if let Some(b) = n
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(2))
                .and_then(|n| blocks.get_mut(n / 2))
                && b.last().is_none_or(|l| l != "!")
            {
                b.push("!".to_string());
            }
        }
    }
    blocks
}

fn answers(tag: &str, stmts: &[String]) -> (Vec<Block>, Vec<Block>) {
    let h = fresh_dir(&format!("{tag}-h"));
    let o = fresh_dir(&format!("{tag}-o"));
    let stmts: Vec<String> = stmts
        .iter()
        .map(|s| s.replace("{d}", &h.to_string_lossy()))
        .collect();
    let hb = hipp_run(&h, &stmts);
    let stmts: Vec<String> = stmts
        .iter()
        .map(|s| s.replace(&*h.to_string_lossy(), &o.to_string_lossy()))
        .collect();
    let ob = oracle_run(&o, &stmts);
    (hb, ob)
}

/// Run `stmts` on twin directories: every statement's answer agrees.
fn same(tag: &str, stmts: &[String]) {
    let (hb, ob) = answers(tag, stmts);
    let mut bad = String::new();
    for (i, (h, o)) in hb.iter().zip(ob.iter()).enumerate() {
        if h != o {
            let sql = stmts.get(i).map_or("", |s| s.as_str());
            bad.push_str(&format!("{}: {sql}\n  hipp {h:?}\n  pin  {o:?}\n", i + 1));
        }
    }
    assert!(bad.is_empty(), "{tag}: statements differ:\n{bad}");
}

fn lines(script: &str) -> Vec<String> {
    script
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .map(|l| l.trim_end_matches(';').to_string())
        .collect()
}

/// Each query twice: its plan, then its rows.
fn with_plans(setup: &str, queries: &str) -> Vec<String> {
    let mut s = lines(setup);
    for q in lines(queries) {
        s.push(format!("EXPLAIN QUERY PLAN {q}"));
        s.push(q);
    }
    s
}
#[test]
fn oracle_is_the_pin() {
    assert!(
        common::oracle_is_pinned(),
        "oracle is {}, not the 3.54.1 pin",
        common::oracle_version()
    );
}

const SETUP: &str = "
ATTACH '{d}/a.db' AS aux;
ATTACH ':memory:' AS mem;
CREATE TABLE m(id INTEGER PRIMARY KEY, a TEXT, b INT, c, g AS (b * 2));
CREATE INDEX mb ON m(b);
CREATE INDEX mab ON m(a COLLATE NOCASE, b);
CREATE INDEX mp ON m(c) WHERE c > 3;
CREATE INDEX mx ON m(b + c);
CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID;
CREATE INDEX wv ON w(v);
CREATE TABLE aux.t(x INTEGER PRIMARY KEY, y, z);
CREATE INDEX aux.ty ON t(y);
CREATE TABLE mem.o(x INTEGER PRIMARY KEY, y, z);
CREATE INDEX mem.oy ON o(y);
CREATE TEMP TABLE tt(x INTEGER PRIMARY KEY, y, z);
INSERT INTO m(id, a, b, c) VALUES (1, 'a', 9, 1), (2, 'B', 7, 2), (3, 'c', 5, 5), (4, NULL, 3, 6), (5, 'A', 7, 7), (6, 'b', NULL, 8), (7, 'd', 1, 'x');
INSERT INTO w VALUES (3, 'three'), (1, 'one'), (2, 'two'), (5, 'five');
INSERT INTO aux.t VALUES (1, 7, 'a'), (2, 9, 'b'), (3, NULL, 'c'), (5, 1, 'A'), (9, 3, 'q');
INSERT INTO mem.o VALUES (1, 1, 'a'), (2, 2, 'b'), (7, 7, 'c');
INSERT INTO tt VALUES (1, 7, 'a'), (2, 9, 'b'), (3, NULL, 'c'), (5, 1, 'A');
ALTER TABLE m ADD COLUMN e DEFAULT 'ee';
";

/// `{T}`: the table written, `{t}` its bare name; `{S}` another
/// database's table with columns x, y, z.
const WRITES: &str = "
INSERT INTO {T}(y) SELECT b FROM m
INSERT INTO {T}(y, z) SELECT id, e FROM m WHERE b = 7
INSERT INTO {T}(y, z) SELECT a, g FROM m WHERE a = 'b' COLLATE NOCASE
INSERT INTO {T}(y) SELECT c FROM m WHERE c > 3
INSERT INTO {T}(y) SELECT id FROM m WHERE b + c = 14
INSERT INTO {T}(y) SELECT id FROM m WHERE b = 9 OR id = 2
INSERT INTO {T}(y) SELECT max(b) FROM m
INSERT INTO {T}(y, z) SELECT b, count(*) FROM m GROUP BY b
INSERT INTO {T}(y) SELECT v FROM w
INSERT INTO {T}(y) SELECT v FROM w WHERE k > 1
INSERT INTO {T}(y, z) SELECT m.b, s.z FROM m JOIN {S} AS s ON s.x = m.id
INSERT INTO {T}(y, z) SELECT m.b, s.z FROM m LEFT JOIN {S} AS s ON s.y = m.b RETURNING x, y, z
INSERT INTO {T}(x, y) SELECT id, b FROM m WHERE true ON CONFLICT(x) DO UPDATE SET z = (SELECT a FROM m WHERE m.id = excluded.x)
INSERT INTO {T}(y) SELECT name FROM main.sqlite_schema
INSERT INTO {T}(y) WITH q AS (SELECT * FROM m WHERE b > 3) SELECT a FROM q
INSERT INTO {T}(y) SELECT b FROM m INDEXED BY mb WHERE b > 1
INSERT INTO {T}(y) SELECT b FROM m NOT INDEXED WHERE b > 1
INSERT INTO {T}(y) SELECT b FROM m INDEXED BY nosuch
INSERT INTO {T}(y) VALUES ((SELECT a FROM m WHERE id = 3))
UPDATE {T} SET z = (SELECT a FROM m WHERE m.id = {t}.x)
UPDATE {T} SET z = (SELECT a FROM m WHERE m.b = {t}.y) WHERE x > 1 RETURNING x, z
UPDATE {T} SET z = (SELECT v FROM w WHERE w.k = {t}.x)
UPDATE {T} SET z = (SELECT s.z FROM {S} AS s WHERE s.y = {t}.y)
UPDATE {T} SET z = m.a FROM m WHERE m.id = {t}.x
UPDATE {T} SET z = m.a FROM m WHERE m.b = {t}.x
UPDATE {T} SET z = m.a || s.z FROM main.m, {S} AS s WHERE m.b = {t}.y AND s.x = m.id
UPDATE {T} SET y = main.m.c FROM m WHERE main.m.id = {t}.x
DELETE FROM {T} WHERE x IN (SELECT b FROM m)
DELETE FROM {T} WHERE y IN (SELECT b FROM m WHERE id > 2)
DELETE FROM {T} WHERE EXISTS (SELECT 1 FROM m WHERE m.id = {t}.x AND m.b > 5)
DELETE FROM {T} WHERE NOT EXISTS (SELECT 1 FROM m WHERE m.b = {t}.y) RETURNING x
DELETE FROM {T} WHERE +y = (SELECT max(b) FROM m)
";

/// Every write of `WRITES` on each target: its plan, its rows, and the
/// table it leaves (rowids included).
fn writes() -> Vec<String> {
    let mut v = Vec::new();
    for (target, bare, other) in [
        ("aux.t", "t", "mem.o"),
        ("t", "t", "tt"),
        ("mem.o", "o", "aux.t"),
        ("temp.tt", "tt", "aux.t"),
        ("tt", "tt", "mem.o"),
    ] {
        for q in lines(WRITES) {
            let q = q
                .replace("{T}", target)
                .replace("{t}", bare)
                .replace("{S}", other);
            v.push("SAVEPOINT s".to_string());
            v.push(format!("EXPLAIN QUERY PLAN {q}"));
            v.push(q);
            v.push(format!("SELECT rowid, * FROM {target}"));
            v.push("ROLLBACK TO s".to_string());
            v.push("RELEASE s".to_string());
        }
    }
    v
}

#[test]
fn writes_seek_into_other_databases() {
    let mut s = lines(SETUP);
    s.extend(writes());
    same("writes", &s);
}

/// The same with a WAL main database, UTF-16 text and another page size,
/// and inside a transaction that has already changed main: the pages
/// lent are the open transaction's.
#[test]
fn wal_utf16_and_uncommitted_pages() {
    let mut s = lines(
        "
PRAGMA page_size = 1024;
PRAGMA encoding = 'UTF-16le';
PRAGMA journal_mode = wal;
",
    );
    s.extend(lines(SETUP));
    s.extend(lines(
        "
BEGIN;
UPDATE m SET b = b + 1, a = a || a WHERE id < 5;
WITH RECURSIVE k(i) AS (SELECT 100 UNION ALL SELECT i + 1 FROM k WHERE i < 400) INSERT INTO m(id, a, b) SELECT i, 'long text ' || i, i FROM k;
CREATE INDEX mc2 ON m(c, a);
",
    ));
    s.extend(writes());
    s.extend(lines(
        "
ROLLBACK;
UPDATE aux.t SET z = (SELECT a FROM m WHERE m.b = t.y);
SELECT * FROM aux.t;
DETACH aux;
",
    ));
    same("wal", &s);
}

/// FROM subqueries, views and CTEs over another database's tables are
/// flattened into their reader, as main's own are: in the routed writes
/// and in main's queries.
#[test]
fn subqueries_and_views_flatten_across_databases() {
    let mut s = lines(SETUP);
    s.extend(lines(
        "
CREATE VIEW mv AS SELECT id, a, b FROM m WHERE b > 3;
CREATE VIEW aux.av AS SELECT x, y FROM t WHERE y > 3;
CREATE TEMP VIEW tv AS SELECT m.id, m.a, t.y FROM m, aux.t WHERE m.b = t.y;
CREATE INDEX temp.tty ON tt(y);
",
    ));
    for q in lines(
        "
INSERT INTO mem.o(y) SELECT a FROM mv WHERE id = 3
INSERT INTO mem.o(y) SELECT a FROM mv
INSERT INTO aux.t(y) SELECT a FROM (SELECT * FROM m WHERE b > 3) WHERE id < 6
INSERT INTO aux.t(y, z) SELECT s.a, o.z FROM (SELECT * FROM m WHERE b > 3) AS s JOIN mem.o ON o.x = s.id
INSERT INTO tt(y) WITH q(i, j) AS (SELECT b, a FROM m) SELECT j FROM q WHERE i = 7
INSERT INTO tt(y) SELECT a FROM (SELECT count(*) AS a FROM m GROUP BY b)
INSERT INTO mem.o(y) SELECT s.y FROM m LEFT JOIN (SELECT * FROM aux.t) AS s ON s.x = m.id
SELECT * FROM (SELECT * FROM aux.t WHERE y > 3), m WHERE id = x
SELECT * FROM (SELECT t.y, m.a FROM aux.t, m WHERE t.y = m.b)
SELECT * FROM (SELECT * FROM tt WHERE y > 3)
SELECT * FROM (SELECT * FROM temp.tt WHERE y > 3), m WHERE b = y
SELECT m.id, s.z FROM m LEFT JOIN (SELECT * FROM aux.t) AS s ON s.x = m.id
SELECT * FROM av
SELECT * FROM tv
SELECT * FROM tv WHERE id > 1
WITH q AS (SELECT * FROM aux.t) SELECT z FROM q WHERE y = 9
",
    ) {
        s.push("SAVEPOINT s".to_string());
        s.push(format!("EXPLAIN QUERY PLAN {q}"));
        s.push(q);
        for t in ["aux.t", "mem.o", "tt"] {
            s.push(format!("SELECT rowid, * FROM {t}"));
        }
        s.push("ROLLBACK TO s".to_string());
        s.push("RELEASE s".to_string());
    }
    same("flat", &s);
}

/// UPDATE ... FROM a subquery, view or CTE is flattened as a SELECT's
/// is, in one database or across several: the plan, and which source
/// row wins when several match.
#[test]
fn update_from_flattens() {
    let mut s = lines(SETUP);
    s.extend(lines(
        "
CREATE TABLE n(id INTEGER PRIMARY KEY, a TEXT, b INT);
INSERT INTO n VALUES (1, '7', 5), (2, 'b', 2), (3, '9', 7), (4, '5', 1);
CREATE INDEX na ON n(a DESC);
CREATE TABLE own(x INTEGER PRIMARY KEY, y, z);
INSERT INTO own SELECT * FROM aux.t;
CREATE VIEW mv AS SELECT id, a, b, c FROM m WHERE b > 2;
CREATE VIEW mj AS SELECT m.id AS id, n.a AS a, n.b AS b, m.c AS c FROM m JOIN n ON n.a = m.b;
",
    ));
    for (t, bare) in [("own", "own"), ("aux.t", "t"), ("temp.tt", "tt")] {
        for q in lines(
            "
UPDATE {T} SET z = mv.a FROM mv WHERE mv.b = {t}.y
UPDATE {T} SET z = mv.id FROM mv WHERE mv.a > 'A'
UPDATE {T} SET z = mv.b FROM mv WHERE mv.id < {t}.x
UPDATE {T} SET z = mj.b FROM mj WHERE mj.id BETWEEN 2 AND 6
UPDATE {T} SET z = mj.c FROM mj WHERE mj.a = {t}.y RETURNING x, z
UPDATE {T} SET z = s.b FROM (SELECT * FROM m WHERE c > 1) AS s WHERE s.id >= 4
UPDATE {T} SET z = s.b FROM (SELECT * FROM m WHERE c > 1) AS s, n WHERE n.b = s.b
UPDATE {T} SET z = s.b FROM n LEFT JOIN (SELECT * FROM m WHERE b > 5) AS s ON s.b = n.b
UPDATE {T} SET z = s.k FROM (SELECT max(id) AS k, b FROM m GROUP BY b) AS s WHERE s.b = {t}.y
WITH q AS (SELECT id, b FROM m WHERE b > 2) UPDATE {T} SET z = q.id FROM q WHERE q.b = {t}.y
",
        ) {
            let q = q.replace("{T}", t).replace("{t}", bare);
            s.push("SAVEPOINT s".to_string());
            s.push(format!("EXPLAIN QUERY PLAN {q}"));
            s.push(q);
            s.push(format!("SELECT * FROM {t}"));
            s.push("ROLLBACK TO s".to_string());
            s.push("RELEASE s".to_string());
        }
    }
    same("update-from", &s);
}

/// The lent statistics are main's own: ANALYZE changes the plans.
#[test]
fn plans_follow_statistics_and_schema() {
    let q = lines(
        "
EXPLAIN QUERY PLAN INSERT INTO aux.t(y) SELECT r.p FROM r, s WHERE r.q = s.q;
INSERT INTO aux.t(y) SELECT r.p FROM r, s WHERE r.q = s.q;
SELECT * FROM aux.t;
DELETE FROM aux.t;
",
    );
    let mut s = lines(
        "
ATTACH '{d}/a.db' AS aux;
CREATE TABLE aux.t(x INTEGER PRIMARY KEY, y);
CREATE TABLE r(p, q);
CREATE TABLE s(p, q);
WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < 300) INSERT INTO r SELECT i, i % 7 FROM k;
INSERT INTO s VALUES (1, 1), (2, 3);
CREATE INDEX rq ON r(q);
CREATE INDEX sq ON s(q);
",
    );
    for step in ["SELECT 1", "ANALYZE", "DROP INDEX rq", "DROP TABLE s"] {
        s.push(step.to_string());
        s.extend(q.clone());
    }
    same("stats", &s);
}

/// EXPLAIN QUERY PLAN of the TEMP writes main feeds.
#[test]
fn temp_feeds_are_explained() {
    let s = with_plans(
        SETUP,
        "
CREATE TEMP TABLE c1 AS SELECT b FROM m WHERE b > 1;
CREATE TEMP TABLE c2 AS SELECT m.id, t.y FROM m JOIN aux.t ON t.x = m.id;
INSERT INTO temp.c1 SELECT x FROM tt JOIN m ON m.id = tt.x;
SELECT rowid, * FROM c1;
SELECT rowid, * FROM c2;
",
    );
    same("feeds", &s);
}

/// Correlated writes over 4,000 rows seek: each took a scan of `m` per
/// row before.
#[test]
fn lookups_seek() {
    let setup = lines(
        "
ATTACH '{d}/a.db' AS aux;
CREATE TABLE m(id INTEGER PRIMARY KEY, a, b INT);
CREATE INDEX mb ON m(b);
CREATE TABLE aux.t(x INTEGER PRIMARY KEY, y);
CREATE TEMP TABLE tt(x INTEGER PRIMARY KEY, y);
WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < 4000) INSERT INTO m SELECT i, 'v' || i, i * 3 FROM k;
INSERT INTO aux.t(x) SELECT id FROM m;
INSERT INTO tt(x) SELECT id FROM m;
",
    );
    let mut s = setup;
    s.extend(lines(
        "
UPDATE aux.t SET y = (SELECT a FROM m WHERE m.id = t.x);
UPDATE tt SET y = (SELECT a FROM m WHERE m.b = tt.x);
DELETE FROM aux.t WHERE NOT EXISTS (SELECT 1 FROM m WHERE m.b = t.x);
SELECT count(*), max(y), min(y) FROM aux.t;
SELECT count(*), max(y), min(y), count(y) FROM tt;
",
    ));
    let start = Instant::now();
    same("seek", &s);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(20), "took {took:?}");
}

/// Parameters in a TEMP `INSERT ... SELECT` that reads main.
#[test]
fn parameters_in_a_temp_insert_select() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in lines(
            "
CREATE TABLE m(id INTEGER PRIMARY KEY, a);
INSERT INTO m VALUES (1, 'one'), (2, 'two'), (3, 'three');
CREATE TEMP TABLE tt(x, y);
",
        ) {
            exec(&mut db, &s).await.expect("setup");
        }
        let mut st = db
            .prepare("INSERT INTO tt SELECT ?2, a FROM m WHERE id >= ?1")
            .await
            .expect("prepare");
        st.bind_value(1, hipp::Value::Integer(2)).expect("bind");
        st.bind_value(2, hipp::Value::Text(b"p")).expect("bind");
        while st.step().await.expect("step") == Step::Row {}
        drop(st);
        assert_eq!(
            rows(&mut db, "SELECT x, y FROM tt").await,
            ["p|two", "p|three"]
        );
    });
}

async fn exec<S: Storage>(db: &mut Connection<S>, sql: &str) -> Result<(), hipp::Error<S::Error>> {
    let mut st = db.prepare(sql).await?;
    while st.step().await? == Step::Row {}
    Ok(())
}

async fn rows<S: Storage>(db: &mut Connection<S>, sql: &str) -> Vec<String> {
    let mut st = db.prepare(sql).await.ok().expect("prepare");
    let mut out = Vec::new();
    while st.step().await.ok().expect("step") == Step::Row {
        let mut l = String::new();
        for i in 0..st.column_count() {
            if i > 0 {
                l.push('|');
            }
            value(&st, i, &mut l);
        }
        out.push(l);
    }
    out
}

/// How the storages below behave: whether a read first returns
/// `Pending`, and how many more reads succeed.
#[derive(Clone)]
struct Knobs {
    slow: Rc<Cell<bool>>,
    left: Rc<Cell<usize>>,
}

/// A device whose reads wait once and can be made to fail.
struct Device(MemStorage, Knobs);

impl Storage for Device {
    type Error = MemError;
    type Sidecar = MemSidecar;
    async fn len(&self) -> Result<u64, MemError> {
        self.0.len().await
    }
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), MemError> {
        let mut waited = !self.1.slow.get();
        std::future::poll_fn(|cx| {
            if waited {
                return Poll::Ready(());
            }
            waited = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        let left = self.1.left.get();
        if left == 0 {
            return Err(MemError);
        }
        self.1.left.set(left - 1);
        self.0.read_at(offset, buf).await
    }
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), MemError> {
        self.0.write_at(offset, buf).await
    }
    async fn set_len(&mut self, len: u64) -> Result<(), MemError> {
        self.0.set_len(len).await
    }
    async fn sync(&mut self) -> Result<(), MemError> {
        self.0.sync().await
    }
    async fn sidecar(&mut self, kind: Sidecar) -> Result<MemSidecar, MemError> {
        self.0.sidecar(kind).await
    }
}

/// Main and an attached database on `Device`s, main far larger than its
/// four-page cache.
async fn devices() -> (Connection<Device>, Knobs) {
    let k = Knobs {
        slow: Rc::new(Cell::new(false)),
        left: Rc::new(Cell::new(usize::MAX)),
    };
    let cfg = Config {
        cache_pages: 8,
        ..Config::default()
    };
    let mut db = Connection::open(Device(MemStorage::new(), k.clone()), cfg)
        .await
        .expect("open");
    let hook = Knobs {
        slow: Rc::new(Cell::new(false)),
        left: Rc::new(Cell::new(usize::MAX)),
    };
    db.set_attach_hook(move |_: AttachTarget<'_>| Some(Device(MemStorage::new(), hook.clone())));
    for s in lines(
        "
ATTACH 'x' AS aux;
CREATE TABLE m(id INTEGER PRIMARY KEY, a, b);
CREATE INDEX mb ON m(b);
WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < 2000) INSERT INTO m SELECT i, 'some longer text ' || i, i * 2 FROM k;
CREATE TABLE aux.t(x INTEGER PRIMARY KEY, y);
INSERT INTO aux.t VALUES (10, 0), (900, 0), (1990, 0);
CREATE TEMP TABLE tt(x INTEGER PRIMARY KEY, y);
INSERT INTO tt SELECT * FROM aux.t;
",
    ) {
        exec(&mut db, &s).await.expect("setup");
    }
    (db, k)
}

const LOOKUPS: [(&str, &str); 2] = [
    (
        "UPDATE aux.t SET y = (SELECT a FROM m WHERE m.b = t.x)",
        "SELECT y FROM aux.t",
    ),
    (
        "UPDATE tt SET y = (SELECT a FROM m WHERE m.b = tt.x)",
        "SELECT y FROM tt",
    ),
];
const FOUND: [&str; 3] = [
    "some longer text 5",
    "some longer text 450",
    "some longer text 995",
];

/// Reads that wait (a `Pending` of the device's own, not a page
/// request) resume; only the pages the seeks visit are read.
#[test]
fn slow_reads_resume_and_stay_few() {
    block_on(async {
        let (mut db, k) = devices().await;
        k.slow.set(true);
        for (sql, check) in LOOKUPS {
            k.left.set(60);
            exec(&mut db, sql).await.expect("within 60 reads");
            k.left.set(usize::MAX);
            assert_eq!(rows(&mut db, check).await, FOUND);
        }
    });
}

/// A read error of main ends the statement as a storage error at
/// whichever read it comes, undoing it, and the next run works.
#[test]
fn a_failed_read_is_the_statements_error() {
    block_on(async {
        let (mut db, k) = devices().await;
        for (sql, check) in LOOKUPS {
            let mut failed = 0;
            for n in 0.. {
                k.left.set(n);
                let r = exec(&mut db, sql).await;
                k.left.set(usize::MAX);
                match r {
                    Err(hipp::Error::Storage(MemError)) => {
                        failed += 1;
                        assert_eq!(rows(&mut db, check).await, ["0", "0", "0"], "read {n}");
                    }
                    Err(e) => panic!("{sql}, read {n}: {e:?}"),
                    Ok(()) => break,
                }
            }
            assert!(failed > 2, "{failed}");
            assert_eq!(rows(&mut db, check).await, FOUND);
        }
    });
}

/// A statement dropped while it waits for a page leaves nothing behind:
/// a table of the TEMP database is not taken for the one main lent.
#[test]
fn dropped_part_way() {
    block_on(async {
        let (mut db, k) = devices().await;
        for polls in 1..12 {
            for (sql, _) in LOOKUPS {
                k.slow.set(true);
                {
                    let mut f = Box::pin(exec(&mut db, sql));
                    let mut n = 0;
                    std::future::poll_fn(|cx| {
                        n += 1;
                        if n > polls || f.as_mut().poll(cx).is_ready() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                }
                k.slow.set(false);
                assert_eq!(
                    rows(&mut db, "SELECT count(*) FROM m").await,
                    ["2000"],
                    "{polls}"
                );
                for r in ["ROLLBACK", "CREATE TEMP TABLE m(q)"] {
                    let _ = exec(&mut db, r).await;
                }
                assert_eq!(rows(&mut db, "SELECT count(*) FROM temp.m").await, ["0"]);
                exec(&mut db, "DROP TABLE temp.m").await.expect("drop");
            }
        }
        for (sql, check) in LOOKUPS {
            exec(&mut db, sql).await.expect("runs again");
            assert_eq!(rows(&mut db, check).await, FOUND);
        }
    });
}

/// An application's function (leaf `functions`) in main's expression
/// index, read by a write of an attached and of a TEMP table: the lent
/// catalog knows it, so the index is sought.
#[cfg(feature = "functions")]
#[test]
fn a_lent_index_on_an_application_function() {
    use hipp::FunctionFlags;
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        db.create_scalar_function(
            "half",
            1,
            FunctionFlags::DETERMINISTIC,
            |c| Ok(c.int(0) / 2),
        )
        .expect("define");
        for s in [
            "CREATE TABLE m(id INTEGER PRIMARY KEY, a INT)",
            "INSERT INTO m VALUES (1, 20), (2, 40), (3, 61)",
            "CREATE INDEX mh ON m(half(a))",
            "ATTACH ':memory:' AS aux",
            "CREATE TABLE aux.t(x, y)",
            "INSERT INTO aux.t VALUES (10, 0), (30, 0), (5, 0)",
            "CREATE TEMP TABLE tt AS SELECT * FROM aux.t",
        ] {
            rows(&mut db, s).await;
        }
        for t in ["aux.t", "tt"] {
            let q = format!("UPDATE {t} SET y = (SELECT half(m.id * 10) FROM m WHERE half(a) = x)");
            let plan = rows(&mut db, &format!("EXPLAIN QUERY PLAN {q}")).await;
            assert!(
                plan.iter()
                    .any(|l| l.ends_with("SEARCH m USING INDEX mh (<expr>=?)")
                        || l.ends_with("SEARCH m USING COVERING INDEX mh (<expr>=?)")),
                "{plan:?}"
            );
            rows(&mut db, &q).await;
            assert_eq!(
                rows(&mut db, &format!("SELECT x, y FROM {t}")).await,
                ["10|5", "30|15", "5|"]
            );
        }
    });
}
