//! hipp-cli v0.17 differentials for names in statements that span
//! databases (leaf `attach`, follow-up of issue #99): a query's views,
//! common table expressions and tables of one name in several databases.
//! Each script runs over stdin on hipp and on the pinned oracle in twin
//! directories; the output of every statement must be the same (a
//! marker row before each tells them apart), and so must which fail.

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
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17nam-{tag}"));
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
CREATE TABLE m(id INTEGER PRIMARY KEY,a,b INT); INSERT INTO m VALUES(1,'x',5),(2,'y',6),(3,'z',9);CREATE INDEX mb ON m(b);
CREATE TABLE base(k,l);INSERT INTO base VALUES('main',1);
CREATE VIEW v AS SELECT id,a FROM m WHERE b>5;
CREATE VIEW w AS SELECT v.id,k FROM v,base;
CREATE VIEW inner1 AS WITH v AS (SELECT 5 AS z) SELECT * FROM v, w;
CREATE VIEW inner2 AS SELECT * FROM (WITH v AS (SELECT 5 AS z) SELECT * FROM v), v;
CREATE VIEW cols(p,q) AS SELECT id,b FROM m;
ATTACH 'aux.db' AS aux; CREATE TABLE aux.u(y,z);INSERT INTO aux.u VALUES(1,2);CREATE TABLE aux.base(k,l);INSERT INTO aux.base VALUES('aux',2);
CREATE VIEW aux.v AS SELECT k,l FROM base;CREATE TABLE aux.w(x,y);
CREATE TEMP TABLE tt(p,q);INSERT INTO tt VALUES(1,2);
CREATE TEMP VIEW tv AS SELECT m.id, u.z FROM m, aux.u; CREATE TEMP VIEW tv2 AS SELECT * FROM tt; CREATE TEMP VIEW tv3 AS SELECT * FROM tv,main.v;
"#;

/// `CREATE TABLE aux.x AS SELECT` from a main or TEMP view.
#[test]
fn create_table_as_from_views() {
    same(
        "ctas",
        &[
            SETUP,
            r#"
CREATE TABLE aux.c1 AS SELECT * FROM main.v;
SELECT * FROM aux.c1; SELECT sql FROM aux.sqlite_schema WHERE name='c1';
CREATE TABLE aux.c2 AS SELECT * FROM cols WHERE p>1; SELECT * FROM aux.c2; SELECT sql FROM aux.sqlite_schema WHERE name='c2';
CREATE TABLE IF NOT EXISTS aux.c2 AS SELECT * FROM cols; SELECT * FROM aux.c2;
CREATE TABLE aux."as" AS WITH z AS (SELECT * FROM cols) SELECT * FROM z; SELECT * FROM aux."as";
CREATE TABLE aux.c3 AS WITH v AS (SELECT 9 AS n) SELECT * FROM v, main.v AS k; SELECT * FROM aux.c3;
CREATE TABLE aux.c4 AS SELECT * FROM inner1; SELECT * FROM aux.c4;
CREATE TABLE aux.c5 AS SELECT * FROM inner2; SELECT * FROM aux.c5;
CREATE TABLE aux.c6 AS SELECT * FROM tv; SELECT * FROM aux.c6;
CREATE TABLE aux.c7 AS SELECT * FROM tv3; SELECT * FROM aux.c7;
CREATE TABLE aux.c8 AS VALUES (1,2),(3,4); SELECT * FROM aux.c8;
"#,
        ],
    );
}

/// A CTE named like a view the statement reads from another database, or
/// like a table that view reads.
#[test]
fn ctes_named_like_views() {
    same(
        "cte",
        &[
            SETUP,
            r#"
INSERT INTO aux.u WITH v AS (SELECT 7 AS p, 8 AS q) SELECT * FROM v;
INSERT INTO aux.u WITH v AS (SELECT 7 AS p) SELECT v.p,k.id FROM v, main.v AS k;
INSERT INTO aux.u WITH v AS (SELECT 7 AS p) SELECT p,id FROM v, main.v;
INSERT INTO aux.u SELECT * FROM (WITH v AS (SELECT 1 AS p) SELECT * FROM v), (SELECT id FROM main.v);
INSERT INTO aux.u SELECT v.p,v2.id FROM (WITH v AS (SELECT 1 AS p) SELECT * FROM v) AS v, (SELECT v.id FROM main.v) v2;
UPDATE aux.u SET z=(WITH v AS (SELECT 5 AS k) SELECT k FROM v)+(SELECT max(id) FROM main.v) WHERE y=7;
UPDATE aux.u SET z=(WITH m AS (SELECT 5 AS k) SELECT max(k) FROM m, main.v) WHERE y=1;
UPDATE aux.u SET z=z+100 WHERE z IN (SELECT id FROM main.v WHERE main.v.id>1) OR EXISTS(WITH v AS (SELECT 5 AS k) SELECT 1 FROM v WHERE k=z);
WITH v(id) AS (SELECT 105) DELETE FROM aux.u WHERE z IN v OR y IN (SELECT id+6 FROM main.v WHERE id=1);
SELECT * FROM aux.u;
INSERT INTO tt WITH v AS (SELECT 7 AS p, 8 AS q) SELECT v.p, x.id FROM v, main.v x;
INSERT INTO tt WITH v AS (SELECT 7 AS p, 8 AS q) SELECT v.p, k FROM v, aux.v;
INSERT INTO tt SELECT main.v.id, aux.v.k FROM main.v, aux.v;
INSERT INTO tt SELECT v.id, 0 FROM main.v LEFT JOIN w USING(id) ORDER BY v.id;
SELECT * FROM tt;
INSERT INTO aux.w SELECT w.id,w.k FROM main.w;
INSERT INTO aux.w SELECT * FROM main.w WHERE NOT EXISTS (SELECT 1 FROM aux.w WHERE x=9);
INSERT INTO aux.w SELECT a.id,b.l FROM main.v a, v b;
SELECT * FROM aux.w;
"#,
        ],
    );
}

/// Main's statements that read a TEMP view and an attached table, or a
/// TEMP view beside a CTE of its name.
#[test]
fn temp_views_across_databases() {
    same(
        "tv",
        &[
            SETUP,
            r#"
CREATE TABLE aux.c1 AS SELECT * FROM main.v;
SELECT * FROM aux.c1, tv;
SELECT * FROM aux.c1 JOIN tv USING(id);
SELECT * FROM temp.tv, aux.c1;
SELECT tv.id, temp.tv.z, c1.a FROM tv LEFT JOIN aux.c1 ON c1.id=tv.id;
SELECT * FROM aux.c1, tv2; SELECT * FROM aux.c1, tv3 AS q;
WITH tv AS (SELECT 1 AS one) SELECT * FROM tv, temp.tv, aux.c1;
SELECT * FROM aux.v, main.v, tv;
SELECT (SELECT count(*) FROM tv), k FROM aux.v;
CREATE TABLE mm AS SELECT * FROM aux.c1, tv; SELECT * FROM mm;
INSERT INTO base SELECT a,z FROM aux.c1, tv; SELECT * FROM main.base;
UPDATE base SET l=(SELECT max(z) FROM tv, aux.c1); SELECT * FROM main.base;
WITH tv AS (SELECT 1 AS one) SELECT * FROM tv, temp.tv;
WITH m AS (SELECT 1 AS id) SELECT * FROM m, tv2;
WITH m AS (SELECT 1 AS id) SELECT * FROM m, tv;

CREATE TEMP VIEW tw AS SELECT * FROM base;
WITH base AS (SELECT 1 AS k) SELECT * FROM tw; 
WITH base AS (SELECT 1 AS k), tw AS (SELECT 2) SELECT * FROM tw, temp.tw AS q, base;
WITH base AS (SELECT 'n' AS k) INSERT INTO base SELECT tw.k, 5 FROM tw, base; SELECT * FROM main.base;
WITH z AS (SELECT * FROM tw) UPDATE base SET l=(SELECT count(*) FROM z); SELECT * FROM main.base;
WITH tt AS (SELECT 3 AS p) SELECT * FROM tv2, tt;
WITH tt AS (SELECT 3 AS p) SELECT * FROM tv2, temp.tt, tt AS j;
CREATE TABLE m3 AS WITH base AS (SELECT 1 AS k) SELECT * FROM tw; SELECT * FROM m3;
SELECT * FROM (WITH tw AS (SELECT 1 AS k) SELECT * FROM tw), tw;
"#,
        ],
    );
}

/// The plans of such statements.
#[test]
fn plans() {
    same(
        "plans",
        &[
            SETUP,
            r#"
CREATE TABLE aux.c1 AS SELECT * FROM main.v;
.eqp on
.eqp on
INSERT INTO aux.u WITH v AS (SELECT 7 AS p) SELECT v.p,id FROM v, main.v;
CREATE TABLE aux.d1 AS SELECT * FROM v WHERE id=2;
CREATE TABLE aux.d2 AS SELECT * FROM main.v WHERE id=2;
SELECT * FROM tv, aux.c1 WHERE tv.id=2;
"#,
        ],
    );
}

/// A qualified name is never a CTE; `"temp"` may be quoted.
#[test]
fn qualified_names_beside_ctes() {
    same(
        "qual",
        &[r#"
CREATE TABLE m(id);INSERT INTO m VALUES(1);CREATE TABLE base(k);INSERT INTO base VALUES('main');CREATE TEMP TABLE tt(p);INSERT INTO tt VALUES(3);
ATTACH 'aux.db' AS aux;CREATE TABLE aux.base(k);INSERT INTO aux.base VALUES('aux');CREATE TABLE aux.u(y);CREATE TEMP TABLE base(k); INSERT INTO base VALUES('temp');
WITH base AS (SELECT 'cte' AS k) SELECT * FROM aux.base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM aux.base, base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM aux.base AS a, main.base AS b, temp.base AS c, base AS d;
INSERT INTO aux.u WITH base AS (SELECT 'cte' AS k) SELECT * FROM aux.base; SELECT * FROM aux.u; DELETE FROM aux.u;
INSERT INTO aux.u WITH base AS (SELECT 'cte' AS k) SELECT a.k||b.k||c.k||d.k FROM aux.base AS a, main.base AS b, temp.base AS c, base AS d; SELECT * FROM aux.u; DELETE FROM aux.u;
WITH base AS (SELECT 'cte' AS k) INSERT INTO aux.base SELECT * FROM base; SELECT * FROM aux.base;
WITH base AS (SELECT 'cte' AS k) UPDATE aux.base SET k=(SELECT k FROM base)||(SELECT max(k) FROM aux.base)||k; SELECT * FROM aux.base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM temp.base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM temp.base, base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM main.base;
WITH base AS (SELECT 'cte' AS k) SELECT * FROM "temp".base, main.base;
WITH base AS (SELECT 'cte' AS k) INSERT INTO temp.base SELECT * FROM temp.base; SELECT * FROM temp.base;
WITH base AS (SELECT 'cte' AS k) INSERT INTO temp.base SELECT base.k FROM temp.base AS b, base, main.base; SELECT * FROM temp.base;
WITH base AS (SELECT 'cte' AS k) INSERT INTO base SELECT base.k FROM temp.base AS b, base, main.base AS c; SELECT * FROM temp.base;
WITH base AS (SELECT 'cte' AS k) DELETE FROM base WHERE k IN (SELECT k FROM base); SELECT * FROM temp.base;
SELECT 'x' IN temp.base, 'temp' IN aux.base;
"#],
    );
}

/// `*` over two sources of one name.
#[test]
fn star_over_sources_of_one_name() {
    same(
        "star",
        &[r#"
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);ATTACH 'aux.db' AS aux;CREATE TABLE aux.t(a,b);INSERT INTO aux.t VALUES(3,4);CREATE TEMP TABLE s(a);INSERT INTO s VALUES(7);CREATE TABLE main.s(a);INSERT INTO main.s VALUES(8);
SELECT * FROM t, aux.t;
SELECT * FROM t, t;
SELECT t.* FROM t, aux.t;
SELECT t.* FROM t, t;
SELECT * FROM s, main.s;
WITH t AS (SELECT 5 AS a, 6 AS b) SELECT * FROM main.t, t;
SELECT * FROM t AS x, aux.t AS x;
SELECT * FROM (SELECT 1 AS a) x, (SELECT 2 AS a) x;
SELECT rowid FROM t, aux.t;
SELECT main.t.a FROM t, aux.t;
SELECT count(*) FROM (SELECT * FROM t, aux.t);
CREATE TABLE z AS SELECT * FROM t, aux.t; SELECT * FROM z;
SELECT * FROM t NATURAL JOIN aux.t; SELECT * FROM t JOIN aux.t USING(a);
SELECT * FROM (SELECT 1 AS a, 2 AS a);
SELECT * FROM (SELECT 1 AS a, 2 AS a) x, (SELECT 1 AS a, 3 AS a) x;
SELECT EXISTS(SELECT * FROM t,t);
"#],
    );
    same(
        "star-views",
        &[r#"
CREATE TABLE t(a,b);INSERT INTO t VALUES(1,2);CREATE TEMP TABLE t(a,b);INSERT INTO temp.t VALUES(5,6);
SELECT '1';WITH t AS (SELECT 3 AS a) SELECT * FROM main.t, t;
SELECT '2';WITH t AS (SELECT 3 AS a) SELECT * FROM t, main.t;
SELECT '3';WITH t AS (SELECT 3 AS a) SELECT t.* FROM t, main.t;
SELECT '4';WITH t AS (SELECT 3 AS a) SELECT t.a FROM t, main.t;
SELECT '5';SELECT * FROM (SELECT 3 AS a) AS t, main.t;
SELECT '6';SELECT * FROM main.t, (SELECT 3 AS a) AS t;
SELECT '7';WITH t AS (SELECT 3 AS a) SELECT * FROM t, t;
SELECT '8';WITH t AS (SELECT 3 AS a) SELECT * FROM t, (SELECT 4 AS a) AS t;
SELECT '9';CREATE VIEW v AS SELECT 9 AS a; CREATE TEMP VIEW v AS SELECT 10 AS a;SELECT * FROM main.v, temp.v;
SELECT '10';SELECT * FROM main.v, (SELECT 4 AS a) AS v;
SELECT '11';WITH v AS (SELECT 3 AS a) SELECT * FROM v, main.v;
SELECT '12';SELECT * FROM (SELECT 4 AS a) AS v NATURAL JOIN main.v;
"#],
    );
}

/// `VACUUM temp INTO` does nothing, as on the pin.
#[test]
fn vacuum_temp_into() {
    same(
        "vacuum",
        &[
            SETUP,
            r#"
VACUUM temp INTO 'zz.db'; VACUUM temp INTO nosuch; VACUUM temp INTO (SELECT 1 FROM nosuch);
BEGIN; VACUUM temp INTO 'q.db'; COMMIT;
"#,
        ],
    );
    for d in ["vacuum-h", "vacuum-o"] {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17nam-{d}"));
        assert!(!dir.join("zz.db").exists(), "{d}");
    }
}
