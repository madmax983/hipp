//! v0.17 `temp_triggers` unit (issues #57, #96, #97, #98): TEMP
//! triggers on the tables and views of any database, whose bodies read
//! and write main, TEMP and attached tables, all rolled back together,
//! and ALTER TABLE rewriting them, differentially vs the pinned oracle
//! (SQLite 3.54.1, live). Leaf `temp_triggers` (`xl`).
//!
//! Probed on the pin first:
//! - `CREATE TEMP TRIGGER tr AFTER INSERT ON t` (or `ON main.t`) binds
//!   to main's `t` when TEMP has no `t`; the binding is fixed at
//!   CREATE (a later TEMP `t` does not capture it). The row is stored
//!   in `sqlite_temp_master` with `TEMP` stripped and the qualifier
//!   kept.
//! - TEMP triggers fire before main's own, in creation order.
//! - Only a trigger whose schema is TEMP may name `db.table` write
//!   targets (`triggerStepAllocate`).
//! - A body's RAISE(ABORT) or failing step rolls back the statement in
//!   every database it wrote; RAISE(FAIL) / OR FAIL keep the rows
//!   written so far, in every database.
//! - `DROP TABLE main.t` drops the TEMP triggers on it.
//!
//! Read in the pin's source (`alter.c`), each with a case in
//! `fixtures/temp_triggers/alter.txt`:
//! - ALTER TABLE RENAME renames a trigger step's target by its bare
//!   name, in whichever database the step's table is, so a step that
//!   writes a same-named table elsewhere makes the ALTER fail.
//! - RENAME COLUMN of a TEMP table reads the TEMP texts a second time
//!   against the old columns, so a trigger that names the column
//!   usually makes the ALTER fail.
//!
//! Every script runs on both engines in twin directories, statement
//! by statement: rows (EXPLAIN QUERY PLAN as the pin shell's tree),
//! and whether the statement failed, must agree.

#![cfg(all(feature = "temp_triggers", feature = "planner"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use std::path::{Path, PathBuf};

fn fresh_dir(tag: &str) -> PathBuf {
    let p = common::temp_db(&format!("v17tt-{tag}"));
    p.parent().expect("dir").to_path_buf()
}

fn value(q: &hipp::Statement<'_, FileStorage>, i: usize, line: &mut String) {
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
                        // (The shell prints a value's lines as lines.)
                        b.extend(l.split('\n').map(str::to_string));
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

/// Run on a thread with the stack the trigger depth limit (1000)
/// needs in a debug build, as `tests/triggers_v16.rs` does. A level
/// that crosses databases takes about 0.5 MB there, a little more with
/// the `vm` feature.
fn hipp_run(dir: &Path, stmts: &[String]) -> Vec<Block> {
    let dir = dir.to_path_buf();
    let stmts = stmts.to_vec();
    std::thread::Builder::new()
        .stack_size(1024 * 1024 * 1024)
        .spawn(move || {
            block_on(async {
                let fs = FileStorage::open(dir.join("main.db")).expect("fs open");
                let mut db = Connection::open(fs, Config::default().max_trigger_depth(1000))
                    .await
                    .expect("open");
                let r = run_on(&mut db, &stmts).await;
                db.close().await.expect("close");
                r
            })
        })
        .expect("thread")
        .join()
        .expect("hipp thread")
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
    for (i, (h, o)) in hb.iter().zip(ob.iter()).enumerate() {
        assert_eq!(
            h,
            o,
            "{tag}: statement {} differs: {}",
            i + 1,
            stmts.get(i).map_or("", |s| s.as_str())
        );
    }
}

fn lines(script: &str) -> Vec<String> {
    script
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .map(|l| l.trim_end_matches(';').to_string())
        .collect()
}

/// A deterministic xorshift stream.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn int(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.int(xs.len() as u64) as usize]
    }
}

#[test]
fn oracle_is_the_pin() {
    assert!(
        common::oracle_is_pinned(),
        "oracle is {}, not the 3.54.1 pin",
        common::oracle_version()
    );
}

/// Firing order (TEMP before main's own, creation order), writes of
/// attached and main tables from the body, RAISE(ABORT) rolling back
/// every database, in autocommit and inside a transaction.
#[test]
fn order_and_rollback() {
    same(
        "order",
        &lines(
            "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a INTEGER PRIMARY KEY,b TEXT COLLATE NOCASE);
CREATE TABLE aux.u(x,y);
CREATE TABLE log(m);
CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO aux.u VALUES(new.a,new.b); INSERT INTO log VALUES('tr'); END;
CREATE TRIGGER mtr AFTER INSERT ON t BEGIN INSERT INTO log VALUES('mtr'); END;
CREATE TEMP TRIGGER tr2 AFTER INSERT ON t BEGIN INSERT INTO log VALUES('tr2'); END;
CREATE TEMP TRIGGER tr0 AFTER INSERT ON t BEGIN INSERT INTO log VALUES('tr0'); END;
INSERT INTO t VALUES(1,'x');
SELECT * FROM aux.u;
SELECT * FROM log;
SELECT type,name,tbl_name,sql FROM sqlite_temp_master;
BEGIN;
INSERT INTO t VALUES(2,'y');
SELECT * FROM aux.u;
COMMIT;
SELECT * FROM aux.u;
CREATE TEMP TRIGGER tc AFTER INSERT ON t BEGIN INSERT INTO log VALUES('tc'); SELECT RAISE(ABORT,'stop') WHERE new.a=3; END;
INSERT INTO t VALUES(3,'z');
SELECT * FROM t;
SELECT * FROM aux.u;
SELECT count(*) FROM log;
BEGIN;
INSERT INTO t VALUES(4,'w');
INSERT INTO t VALUES(3,'z');
SELECT * FROM t;
SELECT * FROM aux.u;
SELECT count(*) FROM log;
ROLLBACK;
SELECT * FROM aux.u;
SELECT * FROM t;",
        ),
    );
}

/// Qualified ON, `CREATE TRIGGER temp.x`, a later TEMP table of the
/// same name, CREATE-time and prepare-time errors, and the DROP TABLE
/// rules.
#[test]
fn binding_and_errors() {
    same(
        "bind",
        &lines(
            "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a);
CREATE TABLE aux.u(x);
CREATE TABLE aux.t(z);
CREATE TABLE log(m);
CREATE TEMP TRIGGER tm AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES('tm'); END;
CREATE TRIGGER temp.ty AFTER INSERT ON t BEGIN INSERT INTO log VALUES('ty'); END;
SELECT name,tbl_name,sql FROM sqlite_temp_master;
INSERT INTO t VALUES(2);
SELECT * FROM log;
CREATE TEMP TABLE t(q);
INSERT INTO temp.t VALUES(4);
INSERT INTO main.t VALUES(5);
SELECT * FROM log;
CREATE TEMP TRIGGER tq AFTER INSERT ON main.t BEGIN INSERT INTO t VALUES(new.a); END;
INSERT INTO main.t VALUES(8);
SELECT * FROM temp.t;
CREATE TEMP TRIGGER bad AFTER INSERT ON nosuch.t BEGIN SELECT 1; END;
CREATE TEMP TRIGGER bad AFTER INSERT ON nosuch BEGIN SELECT 1; END;
CREATE TRIGGER mq AFTER INSERT ON main.t BEGIN INSERT INTO aux.u VALUES(1); END;
CREATE TEMP TRIGGER tw AFTER INSERT ON main.t BEGIN INSERT INTO aux.nosuch VALUES(1); END;
INSERT INTO main.t VALUES(9);
SELECT count(*) FROM main.t;
DROP TRIGGER tw;
DROP TABLE temp.t;
SELECT name,tbl_name FROM sqlite_temp_master;
INSERT INTO main.t VALUES(10);
SELECT * FROM log;
DROP TABLE main.t;
SELECT name,tbl_name FROM sqlite_temp_master;",
        ),
    );
}

/// WHEN, UPDATE OF, RAISE(IGNORE), bodies writing main, TEMP and
/// attached tables, OR IGNORE / REPLACE, and errors in a body found
/// when the firing statement is prepared.
#[test]
fn bodies_and_clauses() {
    same(
        "body",
        &lines(
            "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a,b);
CREATE TABLE log(m);
CREATE TABLE aux.u(x);
INSERT INTO aux.u VALUES(10);
CREATE TEMP TRIGGER m2 AFTER INSERT ON t BEGIN INSERT INTO main.log VALUES(new.a); UPDATE aux.u SET x=x+1; DELETE FROM temp.tt; END;
CREATE TEMP TABLE tt(q);
INSERT INTO tt VALUES(1);
INSERT INTO t VALUES(1,2);
SELECT * FROM log;
SELECT * FROM aux.u;
SELECT * FROM tt;
CREATE TEMP TRIGGER m3 BEFORE UPDATE OF b ON t BEGIN INSERT INTO log VALUES('b'||old.b||new.b||new.rowid); END;
UPDATE t SET a=5;
UPDATE t SET b=7;
SELECT * FROM log;
CREATE TEMP TRIGGER m4 BEFORE DELETE ON t BEGIN SELECT RAISE(IGNORE) WHERE old.a=5; END;
DELETE FROM t;
SELECT * FROM t;
CREATE TEMP TRIGGER m5 AFTER INSERT ON t WHEN new.a > 10 BEGIN INSERT INTO tt VALUES(new.a); END;
INSERT INTO t VALUES(11,0);
INSERT INTO t VALUES(3,0);
SELECT * FROM tt;
CREATE TEMP TRIGGER m6 AFTER INSERT ON t BEGIN INSERT INTO log VALUES(new.nosuch); END;
INSERT INTO t VALUES(1,1);
SELECT count(*) FROM t;
DROP TRIGGER m6;
CREATE TEMP TRIGGER m7 AFTER INSERT ON t BEGIN INSERT INTO t2 VALUES(new.a); END;
INSERT INTO t VALUES(1,1);
CREATE TABLE t2(z UNIQUE);
INSERT INTO t VALUES(1,1);
INSERT OR IGNORE INTO t VALUES(1,1);
SELECT count(*) FROM t;
SELECT * FROM t2;
INSERT OR REPLACE INTO t VALUES(1,9);
SELECT count(*) FROM t;
SELECT changes(), total_changes();
INSERT INTO t VALUES(40,4);
SELECT changes(), last_insert_rowid();
SELECT * FROM aux.u;
SELECT * FROM log;",
        ),
    );
}

/// The attached table's own triggers (RAISE ABORT / FAIL), UNIQUE
/// failures in the attached write, savepoints, ROLLBACK TO, OR FAIL
/// and RAISE(ROLLBACK) from inside a TEMP trigger's body.
#[test]
fn attached_triggers_and_savepoints() {
    same(
        "aux",
        &lines(
            "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a INTEGER PRIMARY KEY, b);
CREATE TABLE aux.u(x UNIQUE, y);
CREATE TABLE aux.alog(m);
CREATE TRIGGER aux.ut AFTER INSERT ON u BEGIN INSERT INTO alog VALUES('ut '||new.x); SELECT RAISE(ABORT,'ut-abort') WHERE new.x=99; SELECT RAISE(FAIL,'ut-fail') WHERE new.x=98; END;
CREATE TEMP TABLE tl(m);
CREATE TEMP TRIGGER tt AFTER INSERT ON t BEGIN INSERT INTO tl VALUES('tt '||new.b); INSERT INTO aux.u VALUES(new.b, new.a); END;
INSERT INTO t VALUES(1, 10);
SELECT * FROM aux.u;
SELECT * FROM aux.alog;
SELECT * FROM tl;
INSERT INTO t VALUES(2, 10);
SELECT * FROM t;
SELECT * FROM tl;
SELECT * FROM aux.alog;
INSERT INTO t VALUES(3, 99);
SELECT * FROM t;
SELECT * FROM aux.alog;
SELECT * FROM tl;
INSERT INTO t SELECT 4, 20 UNION ALL SELECT 5, 98 UNION ALL SELECT 6, 21;
SELECT * FROM t;
SELECT * FROM aux.u;
SELECT * FROM tl;
BEGIN;
INSERT INTO t VALUES(7, 30);
SAVEPOINT s1;
INSERT INTO t VALUES(8, 31);
INSERT INTO t VALUES(9, 30);
SELECT * FROM aux.u;
ROLLBACK TO s1;
SELECT * FROM aux.u;
SELECT * FROM tl;
INSERT INTO t VALUES(10, 98);
SELECT * FROM t;
SELECT * FROM aux.u;
RELEASE s1;
COMMIT;
SELECT * FROM aux.u;
SELECT * FROM tl;
SELECT * FROM aux.alog;
INSERT OR FAIL INTO t SELECT 11, 40 UNION ALL SELECT 12, 40;
SELECT * FROM t;
SELECT * FROM aux.u;
CREATE TEMP TRIGGER rb AFTER INSERT ON t WHEN new.b = 777 BEGIN SELECT RAISE(ROLLBACK, 'rolled'); END;
BEGIN;
INSERT INTO t VALUES(13, 50);
INSERT INTO t VALUES(14, 777);
SELECT * FROM t;
SELECT * FROM aux.u;
SELECT * FROM tl;
INSERT INTO t VALUES(15, 60);
SELECT changes(), last_insert_rowid();
SELECT total_changes();",
        ),
    );
}

/// Recursion and the depth limit, `recursive_triggers`, WITHOUT
/// ROWID tables, upsert, RETURNING, REPLACE deleting a row, and
/// changes() / last_insert_rowid() inside a body.
#[test]
fn recursion_and_upsert() {
    same(
        "rec",
        &lines(
            "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID;
CREATE TABLE c(n);
INSERT INTO c VALUES(0);
CREATE TABLE aux.h(k, v);
CREATE TEMP TABLE th(k, v);
CREATE TEMP TRIGGER ti AFTER INSERT ON t BEGIN UPDATE c SET n = n + 1; INSERT INTO aux.h VALUES(new.a, new.b); INSERT INTO th SELECT k, v FROM aux.h WHERE k = new.a; END;
CREATE TEMP TRIGGER tu AFTER UPDATE ON t BEGIN INSERT INTO aux.h VALUES('u:'||old.b, new.b); END;
CREATE TEMP TRIGGER td BEFORE DELETE ON t WHEN (SELECT count(*) FROM th) > 2 BEGIN INSERT INTO aux.h VALUES('d', old.a); END;
INSERT INTO t VALUES('x', 1), ('y', 2);
SELECT * FROM c;
SELECT * FROM aux.h;
SELECT * FROM th;
INSERT INTO t VALUES('x', 5) ON CONFLICT(a) DO UPDATE SET b = excluded.b;
SELECT * FROM t;
SELECT * FROM aux.h;
INSERT INTO t VALUES('z', 3) RETURNING a, b;
SELECT * FROM th;
DELETE FROM t WHERE a = 'y';
SELECT * FROM aux.h;
PRAGMA recursive_triggers = 1;
CREATE TEMP TRIGGER tdel AFTER DELETE ON t BEGIN INSERT INTO aux.h VALUES('del', old.a); END;
REPLACE INTO t VALUES('z', 9);
SELECT * FROM aux.h;
PRAGMA recursive_triggers = 0;
CREATE TABLE r(n);
CREATE TEMP TRIGGER rec AFTER INSERT ON r WHEN new.n < 5 BEGIN INSERT INTO r VALUES(new.n + 1); END;
INSERT INTO r VALUES(1);
SELECT * FROM r;
PRAGMA recursive_triggers = 1;
INSERT INTO r VALUES(1);
SELECT * FROM r;
SELECT count(*) FROM r;
CREATE TEMP TRIGGER inf AFTER INSERT ON r BEGIN INSERT INTO r VALUES(new.n); END;
INSERT INTO r VALUES(100);
SELECT count(*) FROM r;
DROP TRIGGER inf;
CREATE TABLE p(id INTEGER PRIMARY KEY, q);
CREATE TEMP TRIGGER pchg AFTER INSERT ON p BEGIN INSERT INTO th VALUES(changes(), last_insert_rowid()); END;
INSERT INTO p VALUES(41, 'a');
INSERT INTO p(q) VALUES('b'),('c');
SELECT * FROM th WHERE k >= 0 AND typeof(k) = 'integer';
SELECT changes(), last_insert_rowid();",
        ),
    );
}

/// NEW / OLD values keep their type, affinity and collation in the
/// body: reals, -0.0, the integer extremes, blobs, quotes, Unicode,
/// infinities, a column's NOCASE, the rowid alias.
#[test]
fn new_values_keep_type() {
    same(
        "lit",
        &lines(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT COLLATE NOCASE, c, d REAL);
CREATE TABLE out(k, v);
CREATE TEMP TRIGGER tv AFTER INSERT ON t BEGIN INSERT INTO out VALUES('a', new.a); INSERT INTO out VALUES('c', new.c); INSERT INTO out VALUES('d', new.d); INSERT INTO out VALUES('typ', typeof(new.c) || typeof(new.d)); INSERT INTO out VALUES('eq5', new.a = '5'); INSERT INTO out VALUES('rid', new.rowid = '1'); INSERT INTO out VALUES('nocase', 'B' = new.b); INSERT INTO out VALUES('idq', new.id = '1'); END;
INSERT INTO t VALUES(1, 5, 'b', 0.1 + 0.2, -0.0);
INSERT INTO t VALUES(2, -9223372036854775808, 'it''s', x'00ff10', 1e300);
INSERT INTO t VALUES(3, 9223372036854775807, 'Ünïcode', -1.5e-300, -1e999);
INSERT INTO t VALUES(4, NULL, NULL, 'quote''s \"x\"', 1e999);
INSERT INTO t VALUES(-7, -3, 'x', -12, 2.5);
SELECT k, quote(v), typeof(v) FROM out;
SELECT count(*) FROM out WHERE k='c' AND v = 0.1 + 0.2;",
        ),
    );
}

/// EXPLAIN QUERY PLAN with TEMP triggers, ADD COLUMN, and rolled
/// back CREATE / DROP TRIGGER and DROP TABLE.
#[test]
fn plans_alter_and_rollback() {
    same(
        "misc",
        &lines(
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b);
CREATE INDEX tb ON t(b);
CREATE TABLE log(m);
INSERT INTO t VALUES(1,1),(2,2),(3,3);
CREATE TEMP TRIGGER td AFTER DELETE ON t BEGIN INSERT INTO log VALUES(old.a); END;
CREATE TEMP TRIGGER tu AFTER UPDATE ON t BEGIN INSERT INTO log VALUES('u'||new.b); END;
EXPLAIN QUERY PLAN DELETE FROM t WHERE b = 2;
DELETE FROM t WHERE b = 2;
UPDATE t SET b = b + 10 WHERE b > 0;
SELECT * FROM log;
ALTER TABLE t ADD COLUMN c;
INSERT INTO t VALUES(9,9,9);
DELETE FROM t WHERE a = 9;
SELECT * FROM log;
BEGIN;
CREATE TEMP TRIGGER tx AFTER INSERT ON t BEGIN INSERT INTO log VALUES('x'); END;
ROLLBACK;
INSERT INTO t VALUES(20,20,20);
SELECT name FROM sqlite_temp_master;
BEGIN;
DROP TRIGGER td;
ROLLBACK;
DELETE FROM t WHERE a = 20;
SELECT * FROM log;
BEGIN;
DROP TABLE t;
SELECT name FROM sqlite_temp_master;
ROLLBACK;
SELECT name FROM sqlite_temp_master;
DELETE FROM t WHERE a = 1;
SELECT * FROM log;",
        ),
    );
}

/// Foreign key actions fire the child's TEMP triggers (CASCADE), and a
/// TEMP trigger's writes count toward the statement's immediate
/// constraint check (a parent row written AFTER the child's INSERT).
#[cfg(feature = "foreign_keys")]
#[test]
fn foreign_key_actions() {
    same(
        "fk",
        &lines(
            "PRAGMA foreign_keys=ON
CREATE TABLE p(id INTEGER PRIMARY KEY, v)
CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE)
CREATE TABLE d(id INTEGER PRIMARY KEY, pid REFERENCES p(id))
CREATE TABLE log(x)
INSERT INTO p VALUES(1,'a'),(2,'b')
INSERT INTO c VALUES(10,1),(11,2)
CREATE TEMP TRIGGER cd AFTER DELETE ON c BEGIN INSERT INTO log VALUES('cd'||old.id); END
CREATE TEMP TRIGGER cu AFTER UPDATE ON c BEGIN INSERT INTO log VALUES('cu'||new.pid); END
CREATE TEMP TRIGGER pi BEFORE INSERT ON d BEGIN INSERT INTO p VALUES(new.pid, 'auto'); END
DELETE FROM p WHERE id=1
UPDATE p SET id=5 WHERE id=2
SELECT * FROM log
SELECT * FROM c
INSERT INTO d VALUES(1, 7)
SELECT * FROM p
INSERT INTO d VALUES(2, 99) 
CREATE TEMP TRIGGER pd AFTER DELETE ON p BEGIN DELETE FROM d WHERE pid=old.id; END
DELETE FROM p WHERE id=7
SELECT * FROM d
SELECT * FROM p",
        ),
    );
    same(
        "fk2",
        &lines(
            "PRAGMA foreign_keys=ON
CREATE TABLE p(id INTEGER PRIMARY KEY, v)
CREATE TABLE d(id INTEGER PRIMARY KEY, pid REFERENCES p(id))
CREATE TABLE log(x)
CREATE TEMP TRIGGER pa AFTER INSERT ON d BEGIN INSERT OR IGNORE INTO p VALUES(new.pid, 'late'); END
INSERT INTO d VALUES(1, 7)
SELECT * FROM p
CREATE TEMP TRIGGER du AFTER UPDATE OF v ON p BEGIN UPDATE d SET pid = 8 WHERE pid = old.id; END
UPDATE p SET v='x' WHERE id=7
SELECT * FROM d
CREATE TEMP TRIGGER du2 AFTER UPDATE OF v ON p BEGIN INSERT OR IGNORE INTO p VALUES(8, 'fix'); END
UPDATE p SET v='y' WHERE id=7
SELECT * FROM d
SELECT * FROM p
DELETE FROM d
CREATE TEMP TRIGGER pdel BEFORE DELETE ON p BEGIN DELETE FROM d WHERE pid = old.id; END
INSERT INTO d VALUES(5, 7)
DELETE FROM p WHERE id = 7
SELECT * FROM p
SELECT * FROM d",
        ),
    );
}

/// Every `== name` case of a fixture (one statement a line), each in
/// its own pair of directories: every statement's answer agrees with
/// the pin. All the cases run before the first difference is
/// reported, so one failure shows its whole extent.
fn same_cases(tag: &str, text: &str) {
    let mut bad = Vec::new();
    let mut n = 0;
    for case in text.split("\n== ").skip(1) {
        let (name, script) = case.split_once('\n').expect("a case has statements");
        let stmts = lines(script);
        let (hb, ob) = answers(&format!("{tag}{n}"), &stmts);
        n += 1;
        for (i, (h, o)) in hb.iter().zip(ob.iter()).enumerate() {
            if h != o {
                bad.push(format!(
                    "{name}: statement {} differs: {}\n  hipp {h:?}\n  pin  {o:?}",
                    i + 1,
                    stmts[i]
                ));
            }
        }
    }
    assert!(n > 20, "the fixture is read");
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
}

/// TEMP triggers on attached tables, on TEMP tables and on views of
/// any database, whose bodies read and write every database (#96),
/// and the fidelity cases (#98): text NEW/OLD values with NUL bytes
/// or invalid UTF-8, COLLATE, firing order, prepare-time errors at
/// any depth, `changes()`, foreign keys.
#[cfg(feature = "foreign_keys")]
#[test]
fn cross_database_cases() {
    same_cases("xdb", include_str!("fixtures/temp_triggers/cross_db.txt"));
}

/// ALTER TABLE rewrites the TEMP triggers and TEMP views that name the
/// table, in whichever database it is (#97).
#[cfg(feature = "foreign_keys")]
#[test]
fn alter_cases() {
    same_cases("alt", include_str!("fixtures/temp_triggers/alter.txt"));
}

/// A cross-database write that fails leaves no database changed, on
/// disk as well as in memory.
#[test]
fn a_failed_write_changes_no_file() {
    let dir = fresh_dir("atomic");
    let setup = lines(
        "ATTACH '{d}/aux.db' AS aux
CREATE TABLE t(a)
CREATE TABLE aux.u(x UNIQUE)
INSERT INTO aux.u VALUES(3)
CREATE TEMP TRIGGER r AFTER INSERT ON aux.u BEGIN INSERT INTO main.t VALUES(new.x); INSERT INTO aux.u SELECT 3 WHERE new.x = 9; END
INSERT INTO aux.u VALUES(1)
INSERT INTO aux.u VALUES(5), (9)
SELECT * FROM t",
    );
    let setup: Vec<String> = setup
        .iter()
        .map(|s| s.replace("{d}", &dir.to_string_lossy()))
        .collect();
    let r = hipp_run(&dir, &setup);
    assert_eq!(r[6], vec!["!".to_string()]);
    assert_eq!(r[7], vec!["1".to_string()]);
    // The files, read by the oracle after the connection closed.
    let sql = "PRAGMA integrity_check; SELECT * FROM ";
    assert_eq!(
        common::cli(&dir.join("main.db"), &format!("{sql}t")).trim(),
        "ok\n1"
    );
    assert_eq!(
        common::cli(&dir.join("aux.db"), &format!("{sql}u ORDER BY x")).trim(),
        "ok\n1\n3"
    );
}

/// One random ALTER script: tables `ta`..`td` spread over main, an
/// attached database and TEMP, TEMP views and triggers over them, then
/// ALTERs, each followed by the three schemas, a write to every table
/// and its rows. (TEMP tables get no RENAME COLUMN here: the pin
/// refuses most of those once a TEMP trigger reads the table, which
/// `alter.txt` covers.)
fn random_alter_script(rng: &mut Rng) -> Vec<String> {
    let mut s = lines("ATTACH '{d}/aux.db' AS aux");
    let mut tabs: Vec<(&str, String, Vec<String>)> = Vec::new();
    for n in ["ta", "tb", "tc", "td"] {
        let db = rng.pick(&["main", "aux", "temp", "main"]);
        let cols: Vec<String> = ["a", "b", "c"][..2 + rng.int(2) as usize]
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        s.push(format!("CREATE TABLE {db}.{n}({})", cols.join(",")));
        tabs.push((db, n.to_string(), cols));
    }
    let name = |rng: &mut Rng, t: &(&str, String, Vec<String>)| {
        if rng.int(2) == 0 {
            t.1.clone()
        } else {
            format!("{}.{}", t.0, t.1)
        }
    };
    let col = |rng: &mut Rng, t: &(&str, String, Vec<String>)| {
        t.2[rng.int(t.2.len() as u64) as usize].clone()
    };
    for i in 0..rng.int(3) {
        let t = &tabs[rng.int(4) as usize];
        let (c, d, n) = (col(rng, t), col(rng, t), name(rng, t));
        s.push(format!(
            "CREATE TEMP VIEW v{i}(p, q) AS SELECT {c}, x.{d} FROM {n} AS x WHERE \"{c}\" IS NOT 77"
        ));
    }
    for i in 0..rng.int(4) + 1 {
        let on = &tabs[rng.int(4) as usize];
        let (event, row) = *[("INSERT", "new"), ("UPDATE", "new"), ("DELETE", "old")]
            .get(rng.int(3) as usize)
            .expect("three events");
        let mut body = String::new();
        for _ in 0..rng.int(3) + 1 {
            let t = &tabs[rng.int(4) as usize];
            let u = &tabs[rng.int(4) as usize];
            let (tn, un, c, d, v) = (
                name(rng, t),
                name(rng, u),
                col(rng, t),
                col(rng, u),
                col(rng, on),
            );
            body.push_str(&match rng.int(5) {
                0 => format!("INSERT INTO {tn}({c}) VALUES({row}.{v}); "),
                1 => format!("INSERT INTO {tn}({c}) SELECT y.{d} FROM {un} AS y LIMIT 2; "),
                2 => format!(
                    "UPDATE {tn} SET {c} = (SELECT max({d}) FROM {un}) WHERE {c} = {row}.{v}; "
                ),
                3 => format!("DELETE FROM {tn} WHERE {c} = {row}.{v} + 3; "),
                _ => format!("SELECT {c} FROM {tn} WHERE {c} IN (SELECT {d} FROM {un}); "),
            });
        }
        let (n, w) = (name(rng, on), col(rng, on));
        s.push(format!(
            "CREATE TEMP TRIGGER r{i} AFTER {event} ON {n} WHEN {row}.{w} IS NOT 4 BEGIN {body}END"
        ));
    }
    for k in 0..rng.int(4) + 2 {
        let at = rng.int(4) as usize;
        let n = format!("{}.{}", tabs[at].0, tabs[at].1);
        let c = col(rng, &tabs[at]);
        match rng.int(4) {
            0 => {
                s.push(format!("ALTER TABLE {n} RENAME TO n{k}"));
                tabs[at].1 = format!("n{k}");
            }
            1 if tabs[at].0 != "temp" => {
                s.push(format!("ALTER TABLE {n} RENAME COLUMN {c} TO k{k}"));
                for x in &mut tabs[at].2 {
                    if *x == c {
                        *x = format!("k{k}");
                    }
                }
            }
            // (A column that a trigger reads stays, with an error.)
            2 => s.push(format!("ALTER TABLE {n} DROP COLUMN {c}")),
            _ => {
                s.push(format!("ALTER TABLE {n} ADD COLUMN w{k} DEFAULT 7"));
                tabs[at].2.push(format!("w{k}"));
            }
        }
        for db in ["temp", "main", "aux"] {
            s.push(format!(
                "SELECT name, tbl_name, sql FROM {db}.sqlite_master"
            ));
        }
        for t in &tabs {
            let c = col(rng, t);
            let v = rng.int(5);
            s.push(match rng.int(3) {
                0 => format!("UPDATE {}.{} SET {c} = {v}", t.0, t.1),
                1 => format!("DELETE FROM {}.{} WHERE {c} = {v}", t.0, t.1),
                _ => format!("INSERT INTO {}.{}({c}) VALUES({v})", t.0, t.1),
            });
        }
        for t in &tabs {
            s.push(format!("SELECT * FROM {}.{}", t.0, t.1));
        }
    }
    s
}

/// Generated ALTER scripts agree with the pin, statement by statement
/// (and the corpus reaches ALTERs that succeed and ALTERs that fail).
#[test]
fn generated_alter_scripts() {
    let mut rng = Rng(0x97_a17e_4d5b);
    let (mut ok, mut failed) = (0, 0);
    for k in 0..200 {
        let s = random_alter_script(&mut rng);
        let (hb, ob) = answers(&format!("galt{k}"), &s);
        for (i, (h, o)) in hb.iter().zip(ob.iter()).enumerate() {
            assert_eq!(
                h,
                o,
                "script {k}: statement {} differs: {}\n{}",
                i + 1,
                s[i],
                s.join(";\n")
            );
            if s[i].starts_with("ALTER") {
                if h.is_empty() {
                    ok += 1;
                } else {
                    failed += 1;
                }
            }
        }
    }
    assert!(ok >= 100 && failed >= 20, "{ok} ran, {failed} failed");
}

/// One random script: main tables with TEMP triggers that write an
/// attached table, a TEMP table and main, some aborting on a value,
/// driven by INSERT / UPDATE / DELETE / REPLACE under the conflict
/// clauses, in autocommit, in transactions and under savepoints; each
/// write followed by every table.
fn random_script(rng: &mut Rng) -> Vec<String> {
    let mut s = lines(
        "ATTACH '{d}/aux.db' AS aux;
CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c);
CREATE TABLE m(k, v);
CREATE TABLE aux.u(x UNIQUE, y);
CREATE TEMP TABLE tl(e, v)",
    );
    let bodies = [
        "INSERT INTO aux.u VALUES(new.b, new.c)",
        "INSERT OR IGNORE INTO aux.u VALUES(new.b, new.c)",
        "INSERT OR REPLACE INTO aux.u VALUES(new.b, new.c)",
        "UPDATE aux.u SET y = coalesce(y, 0) + 1",
        "DELETE FROM aux.u WHERE x = old.b",
        "INSERT INTO tl VALUES('ev', new.a)",
        "INSERT INTO m VALUES('k', new.c)",
        "SELECT RAISE(ABORT, 'no') WHERE new.c = 7",
        "SELECT RAISE(FAIL, 'fail') WHERE new.c = 6",
        "SELECT RAISE(IGNORE) WHERE new.c = 5",
    ];
    let events = ["INSERT", "UPDATE", "DELETE"];
    for i in 0..rng.int(4) + 1 {
        let ev = rng.pick(&events);
        let when = rng.pick(&["BEFORE", "AFTER"]);
        let mut body = String::new();
        for _ in 0..rng.int(3) + 1 {
            let b = rng.pick(&bodies);
            let b = match ev {
                "INSERT" => b.replace("old.", "new."),
                "DELETE" => b.replace("new.", "old."),
                _ => b.to_string(),
            };
            body.push_str(&b);
            body.push_str("; ");
        }
        s.push(format!(
            "CREATE TEMP TRIGGER g{i} {when} {ev} ON t BEGIN {body}END"
        ));
    }
    let mut depth = 0;
    let mut txn = false;
    for _ in 0..rng.int(14) + 6 {
        let a = rng.int(6);
        let b = rng.int(5);
        let c = rng.int(9);
        let or = rng.pick(&["", "OR IGNORE ", "OR REPLACE ", "OR FAIL ", "OR ABORT "]);
        match rng.int(10) {
            0 if !txn => {
                s.push("BEGIN".into());
                txn = true;
            }
            1 if txn => {
                s.push(rng.pick(&["COMMIT", "ROLLBACK"]).into());
                txn = false;
                depth = 0;
            }
            2 => {
                s.push(format!("SAVEPOINT s{depth}"));
                depth += 1;
            }
            3 if depth > 0 => {
                depth -= 1;
                s.push(format!(
                    "{} s{depth}",
                    rng.pick(&["RELEASE", "ROLLBACK TO"])
                ));
            }
            4 => s.push(format!("UPDATE {or}t SET c = {c} WHERE a = {a}")),
            5 => s.push(format!("UPDATE {or}t SET b = {b}, c = {c} WHERE a <= {a}")),
            6 => s.push(format!("DELETE FROM t WHERE a = {a}")),
            7 => s.push(format!(
                "INSERT {or}INTO t VALUES({a}, {b}, {c}), ({}, {}, {c})",
                a + 1,
                b + 1
            )),
            _ => s.push(format!("INSERT {or}INTO t VALUES({a}, {b}, {c})")),
        }
        for q in [
            "SELECT * FROM t ORDER BY a",
            "SELECT * FROM aux.u ORDER BY x",
            "SELECT * FROM tl",
            "SELECT * FROM m",
        ] {
            s.push(q.into());
        }
    }
    if txn {
        s.push("COMMIT".into());
    }
    s.push("SELECT * FROM aux.u ORDER BY x".into());
    s
}

/// Generated scripts: every statement's answer agrees with the pin
/// (and the corpus reaches failing statements and attached writes).
#[test]
fn generated_scripts() {
    let mut rng = Rng(0x57_7e4d_7219);
    let (mut failed, mut written) = (0, 0);
    for k in 0..200 {
        let s = random_script(&mut rng);
        let (hb, ob) = answers(&format!("gen{k}"), &s);
        for (i, (h, o)) in hb.iter().zip(ob.iter()).enumerate() {
            assert_eq!(h, o, "gen{k}: statement {} differs: {}", i + 1, s[i]);
        }
        failed += hb
            .iter()
            .filter(|b| b.last().is_some_and(|l| l == "!"))
            .count();
        written += usize::from(hb.last().is_some_and(|b| !b.is_empty()));
    }
    assert!(
        failed >= 20 && written >= 10,
        "{failed} failed, {written} wrote aux"
    );
}
