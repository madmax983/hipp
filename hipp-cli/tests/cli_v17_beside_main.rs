//! hipp-cli v0.17 differentials for writes that run on an attached or the
//! TEMP database and need main while they run (leaf `temp_triggers`,
//! `session::trigger::xdb`): those that read a table-valued function main
//! answers (`pragma_*`, `dbstat`), and those whose TEMP triggers write
//! the tables they read through indexes (issue #99). Each script runs
//! over stdin on hipp and on the pinned oracle in twin directories; the
//! output of every statement must be the same, and so must which fail.

use std::path::{Path, PathBuf};
use std::process::Command;

fn hipp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hipp"))
}

fn oracle() -> PathBuf {
    if let Ok(p) = std::env::var("HIPP_ORACLE") {
        return PathBuf::from(p);
    }
    let pinned = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hipp-design/oracle/sqlite3");
    if pinned.exists() {
        return pinned;
    }
    PathBuf::from("/usr/bin/sqlite3")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17mfn-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::canonicalize(&dir).expect("canonical dir")
}

fn run_stdin(bin: &Path, dir: &Path, input: &str) -> String {
    use std::io::Write;
    let mut child = Command::new(bin)
        .arg("main.db")
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("cli spawns");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("cli finishes");
    String::from_utf8_lossy(&out.stdout).replace(dir.to_string_lossy().as_ref(), "{d}")
}

fn integrity_ok(dir: &Path) {
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.extension().is_some_and(|x| x == "db") {
            let out = Command::new(oracle())
                .arg(&p)
                .arg("PRAGMA integrity_check;")
                .output()
                .expect("oracle");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "ok\n",
                "{}",
                p.display()
            );
        }
    }
}

/// Every line of `script` after a marker row: its output on hipp and on
/// the pin.
fn same(tag: &str, script: &[&str]) {
    let mut input = String::new();
    let mut stmts = Vec::new();
    for l in script.iter().flat_map(|s| s.lines()).map(str::trim) {
        if l.is_empty() {
            continue;
        }
        input.push_str(&format!(
            "SELECT '#~{}';\n{l}\nSELECT changes();\n",
            stmts.len()
        ));
        stmts.push(l);
    }
    let (h, o) = (temp_dir(&format!("{tag}-h")), temp_dir(&format!("{tag}-o")));
    let hipp = run_stdin(&hipp_bin(), &h, &input);
    let pin = run_stdin(&oracle(), &o, &input);
    let (mut a, mut b) = (hipp.split("#~"), pin.split("#~"));
    let mut bad = String::new();
    loop {
        match (a.next(), b.next()) {
            (None, None) => break,
            (x, y) if x == y => {}
            (x, y) => bad.push_str(&format!("hipp {x:?}\npin  {y:?}\n")),
        }
    }
    assert!(
        bad.is_empty(),
        "{tag}: statements differ:\n{bad}\n{stmts:#?}"
    );
    integrity_ok(&h);
}

const SETUP: &str = r#"
ATTACH 'aux.db' AS aux;
CREATE TABLE m(id INTEGER PRIMARY KEY, name TEXT, z REAL); CREATE TABLE names(n TEXT);
INSERT INTO names VALUES('m'),('t'),('tt'); INSERT INTO m VALUES(1,'a',2.5);
CREATE TABLE aux.t(id INTEGER PRIMARY KEY, x, y TEXT); INSERT INTO aux.t VALUES(1,1,'m'),(2,2,'t'),(3,3,'tt');
CREATE INDEX aux.tx ON t(x); CREATE TEMP TABLE tt(a,b); INSERT INTO tt VALUES('m',0),('t',0);
CREATE TABLE aux.m(q);
"#;

/// Each script on databases of its own.
fn each(tag: &str, scripts: &[&str]) {
    for (i, s) in scripts.iter().enumerate() {
        same(&format!("{tag}{i}"), &[SETUP, s]);
    }
}

/// Writes of an attached table.
#[test]
fn main_functions_attached() {
    each(
        "attached",
        &[
            r#"
INSERT INTO aux.t(y) SELECT p.name FROM pragma_table_info('m') p WHERE p.arg='m' LIMIT 2;
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(y) SELECT name FROM pragma_table_info WHERE arg IN ('m','t','m');
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(y) SELECT quick_check FROM pragma_quick_check WHERE arg IN ('m','names');
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(y) SELECT * FROM pragma_quick_check('nosuch');
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(y) SELECT name FROM pragma_index_list('t');
INSERT INTO aux.t(y) SELECT name FROM pragma_index_info('tx');
SELECT * FROM aux.t;
SELECT changes(),total_changes(),last_insert_rowid();
"#,
            r#"
INSERT INTO aux.t(y) SELECT foreign_keys FROM pragma_foreign_keys;
PRAGMA foreign_keys=1;
INSERT INTO aux.t(y) SELECT foreign_keys FROM pragma_foreign_keys;
INSERT INTO aux.t(y) SELECT * FROM pragma_user_version;
SELECT * FROM aux.t;
"#,
            r#"
UPDATE aux.t SET y=p.name FROM pragma_table_info('m') p WHERE p.cid=t.id;
SELECT * FROM aux.t;
UPDATE tt SET b=p.name FROM pragma_table_info('m') p WHERE p.cid=1;
SELECT * FROM tt;
"#,
            r#"
DELETE FROM aux.t WHERE EXISTS(SELECT 1 FROM pragma_table_info(t.y) WHERE name='q');
SELECT * FROM aux.t;
DELETE FROM aux.t WHERE y IN (SELECT name FROM pragma_table_list) RETURNING *;
"#,
            r#"
EXPLAIN QUERY PLAN UPDATE tt SET b=(SELECT count(*) FROM pragma_table_info(tt.a));
EXPLAIN QUERY PLAN INSERT INTO aux.t(y) SELECT name FROM pragma_table_info WHERE arg='m';
EXPLAIN QUERY PLAN DELETE FROM tt WHERE a IN (SELECT name FROM dbstat);
"#,
            r#"
INSERT INTO aux.t(y) SELECT name FROM dbstat WHERE schema='aux';
INSERT INTO aux.t(y) SELECT name FROM dbstat('temp',1);
UPDATE tt SET b=(SELECT sum(pgsize) FROM dbstat('aux'));
SELECT * FROM aux.t;
SELECT * FROM tt;
"#,
            r#"
UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y));
SELECT * FROM aux.t;
"#,
            r#"
UPDATE aux.t SET y=(SELECT group_concat(name) FROM pragma_table_info('m'));
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT cid,name FROM pragma_table_info('m');
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT cid,p.name FROM names, pragma_table_info(n) p;
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT cid,name FROM pragma_table_info('m','aux');
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT seq,name FROM pragma_database_list;
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT 7,* FROM pragma_integrity_check;
SELECT * FROM aux.t;
"#,
            r#"
UPDATE aux.t SET y=(SELECT * FROM pragma_quick_check);
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT pageno,name FROM dbstat;
SELECT * FROM aux.t;
"#,
            r#"
INSERT INTO aux.t(x,y) SELECT pageno,name FROM dbstat('aux');
SELECT * FROM aux.t;
"#,
            r#"
CREATE TABLE aux.c AS SELECT * FROM pragma_table_info('m');
SELECT * FROM aux.c;
SELECT sql FROM aux.sqlite_schema WHERE name='c';
"#,
            r#"
UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y,'nosuch'));
SELECT * FROM aux.t;
"#,
            r#"
EXPLAIN QUERY PLAN UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y));
"#,
            r#"
UPDATE aux.t SET x=(SELECT group_concat(name) FROM m JOIN pragma_table_info('m') USING(name));
SELECT * FROM aux.t;
"#,
        ],
    );
}

/// Writes of a TEMP table.
#[test]
fn main_functions_temp() {
    each(
        "temp",
        &[
            r#"
UPDATE tt SET b=(SELECT group_concat(name) FROM pragma_table_info WHERE arg IN (tt.a,'names'));
SELECT * FROM tt;
"#,
            r#"
UPDATE tt SET b=(SELECT count(*) FROM pragma_table_info(tt.a));
SELECT * FROM tt;
"#,
            r#"
UPDATE tt SET b=(SELECT group_concat(name) FROM pragma_table_info('t'));
SELECT * FROM tt;
"#,
            r#"
DELETE FROM tt WHERE a IN (SELECT name FROM pragma_table_list);
SELECT * FROM tt;
"#,
            r#"
UPDATE tt SET b=(SELECT * FROM pragma_integrity_check);
SELECT * FROM tt;
"#,
            r#"
UPDATE tt SET b=(SELECT count(*) FROM dbstat);
SELECT * FROM tt;
"#,
            r#"
WITH c AS (SELECT name FROM pragma_table_info('m')) INSERT INTO tt SELECT name,1 FROM c RETURNING *;
"#,
            r#"
INSERT INTO tt SELECT name,cid FROM pragma_table_info('t') RETURNING a;
"#,
            r#"
CREATE TEMP TABLE c AS SELECT * FROM pragma_table_info('t');
SELECT * FROM c;
"#,
        ],
    );
}

/// Through views: a stored one may not (`trusted_schema` is off in the
/// shell), a TEMP one may.
#[test]
fn main_functions_views() {
    each(
        "views",
        &[
            r#"
CREATE VIEW aux.v AS SELECT * FROM pragma_table_info('m');
UPDATE m SET name=(SELECT max(name) FROM aux.v);
INSERT INTO tt(a) SELECT name FROM aux.v;
SELECT * FROM m;
"#,
            r#"
CREATE VIEW w AS SELECT median(id) i FROM m;
UPDATE aux.t SET x=(SELECT i FROM w);
SELECT * FROM aux.t;
CREATE TEMP VIEW w2 AS SELECT median(id) i FROM main.m;
UPDATE aux.t SET x=(SELECT i FROM w2);
SELECT * FROM aux.t;
"#,
            r#"
CREATE TEMP VIEW w2 AS SELECT * FROM pragma_integrity_check, pragma_database_list;
UPDATE tt SET b=(SELECT group_concat(name) FROM w2);
SELECT * FROM tt;
UPDATE aux.t SET y=(SELECT group_concat(name) FROM w2);
SELECT * FROM aux.t;
"#,
            r#"
CREATE VIEW aux.v AS SELECT * FROM pragma_table_info('m');
SELECT * FROM aux.v;
INSERT INTO aux.t(y) SELECT name FROM aux.v;
SELECT * FROM aux.t;
"#,
            r#"
CREATE VIEW aux.v AS SELECT * FROM pragma_database_list;
SELECT seq,name FROM aux.v;
INSERT INTO aux.t(y) SELECT name FROM aux.v;
SELECT * FROM aux.t;
"#,
            r#"
CREATE VIEW v AS SELECT * FROM pragma_table_info('m');
INSERT INTO aux.t(y) SELECT name FROM v;
SELECT * FROM aux.t;
"#,
            r#"
CREATE TEMP VIEW v AS SELECT * FROM pragma_table_info('t');
INSERT INTO aux.t(y) SELECT name FROM v;
SELECT * FROM aux.t;
UPDATE tt SET b=(SELECT max(name) FROM v);
SELECT * FROM tt;
"#,
        ],
    );
}

/// In the programs of main, attached and TEMP triggers.
#[test]
fn main_functions_triggers() {
    each(
        "triggers",
        &[
            r#"
CREATE TRIGGER tg AFTER INSERT ON m BEGIN UPDATE names SET n=(SELECT count(*) FROM pragma_table_info('m')); END;
INSERT INTO m VALUES(5,5,5);
SELECT * FROM names;
"#,
            r#"
CREATE TEMP TRIGGER tg AFTER INSERT ON tt BEGIN UPDATE tt SET b=(SELECT count(*) FROM pragma_table_info('m')); END;
INSERT INTO tt VALUES(5,5);
SELECT * FROM tt;
"#,
            r#"
CREATE TEMP TRIGGER tg AFTER INSERT ON aux.t BEGIN UPDATE tt SET b=(SELECT count(*) FROM pragma_table_info(new.y)); UPDATE aux.t SET y=(SELECT group_concat(name) FROM pragma_database_list) WHERE id=new.id; END;
INSERT INTO aux.t(y) VALUES('m');
SELECT * FROM tt;
SELECT * FROM aux.t;
"#,
            r#"
CREATE TRIGGER aux.tr AFTER INSERT ON aux.t BEGIN UPDATE t SET y=(SELECT group_concat(name) FROM pragma_table_info('m')); END;
INSERT INTO aux.t(x) VALUES(9);
SELECT * FROM aux.t;
"#,
            r#"
CREATE TEMP TRIGGER g AFTER UPDATE ON aux.t BEGIN INSERT INTO names VALUES(new.x); END;
UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y));
SELECT * FROM names;
"#,
        ],
    );
}

/// Inside a transaction, over its own uncommitted tables; DETACH after.
#[test]
fn main_functions_txn() {
    each(
        "txn",
        &[
            r#"
BEGIN;
INSERT INTO m VALUES(7,7,7);
CREATE TABLE late(q1,q2);
INSERT INTO aux.t(y) SELECT name FROM pragma_table_info('late');
UPDATE tt SET b=(SELECT count(*) FROM pragma_table_info('late'));
COMMIT;
SELECT * FROM aux.t;
SELECT * FROM tt;
SELECT count(*) FROM m;
"#,
            r#"
BEGIN;
UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y));
ROLLBACK;
SELECT * FROM aux.t;
UPDATE aux.t SET x=(SELECT count(*) FROM pragma_table_info(t.y));
DETACH aux;
SELECT 5;
"#,
        ],
    );
}

/// TEMP triggers whose programs write the tables the firing statement
/// reads by index: each row's lookups see the writes of the ones before,
/// and unordered rows come in the pin's (index) order.
const FIRING: &str = r#"
ATTACH 'aux.db' AS aux;
CREATE TABLE m(k INTEGER PRIMARY KEY,v INT,w COLLATE NOCASE); CREATE INDEX mv ON m(v,w); CREATE INDEX mw ON m(w);
WITH c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<900) INSERT INTO m SELECT i,(i*37)%101,'w'||(i*53)%97 FROM c;
CREATE TABLE mr(k TEXT PRIMARY KEY,v) WITHOUT ROWID; INSERT INTO mr SELECT 'k'||(k%50),max(v) FROM m GROUP BY k%50; CREATE INDEX mrv ON mr(v);
CREATE TABLE aux.u(k INTEGER PRIMARY KEY,v); CREATE INDEX aux.uv ON u(v); INSERT INTO aux.u SELECT k,(v*7)%31 FROM m WHERE k<200;
CREATE TEMP TABLE g(k INTEGER PRIMARY KEY,v); CREATE INDEX temp.gv ON g(v DESC); INSERT INTO g SELECT k,(v*11)%29 FROM m WHERE k<100;
CREATE TABLE aux.t(id INTEGER PRIMARY KEY,a,b,c); CREATE TEMP TABLE s(id INTEGER PRIMARY KEY,a,b,c); CREATE TEMP TABLE lg(x,y,z);
"#;

fn firing(tag: &str, t: &str) {
    let on = |s: &str| s.replace("$t", t);
    same(
        tag,
        &[
            FIRING,
            &on(r#"
CREATE TEMP TRIGGER ins AFTER INSERT ON $t BEGIN INSERT INTO m(v,w) VALUES(new.a+1000,'n'||new.id); UPDATE m SET v=v+1 WHERE k=new.id; DELETE FROM mr WHERE k='k'||new.id; INSERT INTO lg VALUES('i',new.id,new.a); END;
CREATE TEMP TRIGGER upd AFTER UPDATE ON $t BEGIN UPDATE m SET v=-new.id WHERE v=new.a; UPDATE u SET v=v+1 WHERE k=new.id; INSERT INTO g(v) VALUES(new.id); INSERT INTO lg VALUES('u',new.id,new.b); END;
CREATE TEMP TRIGGER del BEFORE DELETE ON $t BEGIN DELETE FROM m WHERE v=old.a; INSERT INTO lg SELECT 'd',old.id,count(*) FROM m; END;
INSERT INTO $t(a,b) SELECT v,w FROM m WHERE v>95;
INSERT INTO $t(a,b) SELECT m.v,u.k FROM m JOIN aux.u ON u.v=m.v WHERE m.v<4;
INSERT INTO $t(a,b) SELECT v,k FROM mr WHERE v>90;
INSERT INTO $t(a,b) SELECT v,k FROM g WHERE v>20 RETURNING id,a;
SELECT * FROM $t;
UPDATE $t SET b=(SELECT count(*) FROM m WHERE v=$q.a),c=(SELECT k FROM mr WHERE v>$q.id) WHERE id%3=0;
UPDATE $t SET c=(SELECT max(w) FROM m WHERE v=$q.a) WHERE a IN (SELECT v FROM aux.u WHERE k<9);
UPDATE $t SET b=m.w FROM m WHERE m.k=$q.id AND $q.id<30;
UPDATE $t SET c=(SELECT group_concat(k) FROM g WHERE v=$q.id) WHERE id<25 RETURNING id,c;
DELETE FROM $t WHERE a=(SELECT v FROM m WHERE k=$q.id) OR EXISTS(SELECT 1 FROM mr WHERE v=$q.a);
SELECT * FROM $t; SELECT rowid,* FROM lg; SELECT * FROM m ORDER BY k; SELECT * FROM mr; SELECT * FROM u ORDER BY k; SELECT * FROM g ORDER BY k;
EXPLAIN QUERY PLAN INSERT INTO $t(a,b) SELECT m.v,u.k FROM m JOIN aux.u ON u.v=m.v WHERE m.v<4;
EXPLAIN QUERY PLAN UPDATE $t SET b=(SELECT count(*) FROM m WHERE v=$q.a),c=(SELECT v FROM g WHERE k=$q.id);
BEGIN;
UPDATE $t SET c=(SELECT count(*) FROM m WHERE v=$q.a);
DELETE FROM $t WHERE id IN (SELECT k FROM m WHERE v<0);
ROLLBACK;
SELECT * FROM $t; SELECT count(*),sum(v) FROM m;
"#)
            .replace("$q", t.rsplit('.').next().unwrap_or(t)),
        ],
    );
}

#[test]
fn trigger_programs_write_what_an_attached_write_reads() {
    firing("fa", "aux.t");
}

#[test]
fn trigger_programs_write_what_a_temp_write_reads() {
    firing("ft", "temp.s");
}

/// A write names its target as written in EXPLAIN QUERY PLAN, and
/// count(*) the table it counts, whichever database that is in.
#[test]
fn names_in_a_write_plan() {
    same(
        "eqp",
        &[
            FIRING,
            r#"
CREATE TEMP TRIGGER tr AFTER UPDATE ON m BEGIN SELECT 1; END;
EXPLAIN QUERY PLAN UPDATE main.m SET v=1 WHERE k=2;
EXPLAIN QUERY PLAN UPDATE m SET v=1 WHERE k=2;
EXPLAIN QUERY PLAN UPDATE main.m AS q SET v=1 WHERE k=2;
EXPLAIN QUERY PLAN UPDATE main.m SET w=1 FROM g WHERE m.v=g.k;
EXPLAIN QUERY PLAN DELETE FROM main.m WHERE v=2;
EXPLAIN QUERY PLAN UPDATE m SET v=(SELECT count(*) FROM g);
EXPLAIN QUERY PLAN UPDATE m SET v=(SELECT count(*) FROM aux.u);
EXPLAIN QUERY PLAN UPDATE aux.u SET v=(SELECT count(*) FROM g);
EXPLAIN QUERY PLAN UPDATE u SET v=(SELECT count(*) FROM main.m);
"#,
        ],
    );
}
