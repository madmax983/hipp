//! hipp-cli v0.17 (leaf `planner`): RIGHT and FULL joins take part in
//! the join planner, byte-for-byte the pin's stdout.
//!
//! - Their tables are ordered and indexed as any join's, under the rules
//!   the pin keeps for them (`JT_RIGHT` / `JT_LTORJ`: only a table's own
//!   ON terms, no automatic or OR loops on the right side).
//! - The rows no left row matched are told by key, and read through the
//!   WHERE clause's own index (`sqlite3WhereRightJoinLoop`).
//! - OUTER JOIN strength reduction covers RIGHT and FULL.
//! - FROM subqueries beside them are merged (`flattenSubquery` 3, 26, 27).
//!
//! The rows are in the pin's order; the plans come from EXPLAIN QUERY
//! PLAN statements.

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

fn temp_db(tag: &str) -> PathBuf {
    let dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17rj-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("test.db")
}

/// A script on stdin: stdout and stderr.
fn run_stdin(bin: &Path, db: &Path, input: &str) -> (String, String) {
    use std::io::Write;
    let mut child = Command::new(bin)
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("cli spawns");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("cli finishes");
    (
        String::from_utf8(out.stdout).expect("utf8 stdout"),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// `setup` then `script`, each engine on its own fresh file: stdout
/// identical and nothing on stderr.
fn same(tag: &str, setup: &str, script: &str) {
    let h = temp_db(&format!("{tag}-h"));
    let o = temp_db(&format!("{tag}-o"));
    let input = format!("{setup}\n{script}");
    let (a, ae) = run_stdin(&oracle(), &o, &input);
    let (b, be) = run_stdin(&hipp_bin(), &h, &input);
    assert_eq!(b, a, "script:\n{input}");
    assert!(ae.is_empty(), "pin stderr {ae}: {input}");
    assert!(be.is_empty(), "hipp stderr {be}: {input}");
}

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b INT, c TEXT);
INSERT INTO t VALUES(1,4,'a'),(2,2,'c'),(3,5,'b'),(4,2,'a'),(5,1,'d'),(6,3,'c');
CREATE INDEX tb ON t(b);
CREATE TABLE u(d INT, e INT, f TEXT);
INSERT INTO u VALUES(3,1,'b'),(1,6,'a'),(5,2,'d'),(3,4,'c'),(9,1,'a'),(2,2,'b'),(NULL,3,'e');
CREATE INDEX ud ON u(d);
CREATE TABLE w(g INT, h INT, k TEXT);
INSERT INTO w VALUES(4,3,'d'),(1,1,'a'),(4,2,'b'),(2,5,'c'),(1,2,'a'),(8,NULL,'z');
CREATE INDEX wgh ON w(g,h);
CREATE TABLE z(m INT PRIMARY KEY, n INT, o TEXT) WITHOUT ROWID;
INSERT INTO z VALUES(1,3,'c'),(2,1,'a'),(3,3,'b'),(7,2,'d');
CREATE INDEX zn ON z(n);
CREATE VIEW v AS SELECT d, e + 1 AS x FROM u WHERE e < 5;";

/// Each statement, then its plan.
fn with_plans(stmts: &[&str]) -> String {
    let mut s = String::new();
    for q in stmts {
        s.push_str(q);
        s.push_str(";\nEXPLAIN QUERY PLAN ");
        s.push_str(q);
        s.push_str(";\n");
    }
    s
}

/// The matched loop over a RIGHT / FULL JOIN's right side searches an
/// index, and the table left of it takes only its own ON's terms.
#[test]
fn indexed_right_side() {
    same(
        "indexed_r",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t RIGHT JOIN u ON t.a = u.d",
            "SELECT * FROM u RIGHT JOIN t ON t.a = u.d",
            "SELECT * FROM t FULL JOIN u ON t.a = u.d",
            "SELECT * FROM u FULL JOIN w ON g = d AND h = e",
            "SELECT * FROM u RIGHT JOIN z ON m = d",
            "SELECT * FROM z FULL JOIN t ON n = b",
            "SELECT * FROM t FULL JOIN u ON a < d",
            "SELECT * FROM t i RIGHT JOIN t j ON i.b = j.b",
            "SELECT * FROM t RIGHT JOIN u ON a = d AND a > 2 AND e < 4",
            "SELECT count(*) FROM u FULL JOIN t ON a = d",
        ]),
    );
}

/// The rows no left row matched come through the WHERE clause's own
/// index (`RIGHT-JOIN`'s loop), after every matched row.
#[test]
fn unmatched_rows() {
    same(
        "unmatched",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t RIGHT JOIN u ON a = e WHERE d = 3",
            "SELECT * FROM t RIGHT JOIN u ON a = e WHERE d > 2",
            "SELECT * FROM t RIGHT JOIN w ON a = h WHERE g = 4 AND h > 1",
            "SELECT * FROM u RIGHT JOIN t ON d = b WHERE t.a IN (1, 5)",
            "SELECT * FROM u FULL JOIN t ON d = b WHERE t.a > 3 OR t.a IS NULL",
            "SELECT * FROM u RIGHT JOIN z ON d = m WHERE n = 3",
            "SELECT * FROM t RIGHT JOIN u ON a = e WHERE d IS NULL",
            "SELECT * FROM t RIGHT JOIN u ON a = e WHERE d = 3 AND e IN (SELECT h FROM w)",
        ]),
    );
}

/// Several tables: the join order past a RIGHT JOIN, CROSS and LEFT JOIN
/// beside it, ORDER BY / GROUP BY / DISTINCT / min() over it.
#[test]
fn longer_joins() {
    same(
        "longer_jo",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t JOIN u ON a = d RIGHT JOIN w ON g = a",
            "SELECT * FROM t RIGHT JOIN u ON a = d JOIN w ON g = d",
            "SELECT * FROM t LEFT JOIN u ON a = d FULL JOIN w ON g = e",
            "SELECT * FROM t FULL JOIN u ON a = d LEFT JOIN z ON m = d",
            "SELECT * FROM t CROSS JOIN u ON a = d RIGHT JOIN w ON g = a",
            "SELECT * FROM t RIGHT JOIN u ON a = d RIGHT JOIN w ON g = d",
            "SELECT * FROM t RIGHT JOIN u ON a = d ORDER BY d",
            "SELECT * FROM t RIGHT JOIN w ON a = h ORDER BY g DESC",
            "SELECT d, count(*) FROM t RIGHT JOIN u ON a = d GROUP BY d",
            "SELECT DISTINCT d FROM t FULL JOIN u ON a = d",
            "SELECT min(d) FROM t RIGHT JOIN u ON a = d",
            "SELECT * FROM t LEFT JOIN w ON a = h ORDER BY g DESC",
            "SELECT a, (SELECT count(*) FROM u RIGHT JOIN w ON d = g WHERE h = t.b) FROM t",
            "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u FULL JOIN w ON d = g WHERE e = a)",
        ]),
    );
}

/// A WHERE term that rejects a join's NULL rows makes RIGHT an inner join,
/// and FULL a LEFT, RIGHT or inner one (the pin's strength reduction).
#[test]
fn simplified() {
    same(
        "simplifie",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t RIGHT JOIN u ON a = d WHERE b > 2",
            "SELECT * FROM t FULL JOIN u ON a = d WHERE b > 2",
            "SELECT * FROM t FULL JOIN u ON a = d WHERE e > 2",
            "SELECT * FROM t FULL JOIN u ON a = d WHERE b > 1 AND e > 1",
            "SELECT * FROM t RIGHT JOIN u ON a = d WHERE a IS NOT NULL",
            "SELECT * FROM t RIGHT JOIN u ON a = d WHERE a IS NULL",
            "SELECT * FROM t JOIN w ON a = g RIGHT JOIN u ON a = d WHERE h = 2",
            "SELECT * FROM t FULL JOIN u ON a = d FULL JOIN w ON g = d WHERE a = 4",
        ]),
    );
}

/// FROM subqueries and views: merged when left of a RIGHT / FULL JOIN
/// (an expression column NULL on its NULL row) or past it, kept as its
/// right side; one with a RIGHT JOIN merged only as the first source.
#[test]
fn subqueries() {
    same(
        "subquerie",
        SETUP,
        &with_plans(&[
            "SELECT * FROM (SELECT a, b FROM t WHERE b > 1) s RIGHT JOIN u ON s.a = d",
            "SELECT * FROM v RIGHT JOIN t ON v.d = a",
            "SELECT * FROM (SELECT 5 AS k, b FROM t) s FULL JOIN u ON s.b = d",
            "SELECT * FROM (SELECT n + 1 AS x FROM z) s RIGHT JOIN u ON s.x = d",
            "SELECT * FROM (SELECT n FROM z) s RIGHT JOIN u ON s.n = d",
            "SELECT DISTINCT s.b FROM (SELECT a, b FROM t) s RIGHT JOIN u ON s.a = d",
            "SELECT * FROM t RIGHT JOIN (SELECT d, e FROM u WHERE e > 1) s ON s.d = a",
            "SELECT * FROM t RIGHT JOIN (SELECT d, e FROM u) s ON s.d = a WHERE b > 2",
            "SELECT * FROM t RIGHT JOIN u ON a = d JOIN (SELECT g, h FROM w WHERE h > 1) s ON s.g = d",
            "SELECT * FROM t RIGHT JOIN u ON a = d JOIN (SELECT g, max(h) AS x FROM w GROUP BY g) s ON s.g = d WHERE s.g = 1",
            "SELECT * FROM (SELECT a, d FROM t RIGHT JOIN u ON a = e) s JOIN w ON g = s.d",
            "SELECT * FROM w JOIN (SELECT a, d FROM t RIGHT JOIN u ON a = e) s ON g = s.d",
            "SELECT * FROM t RIGHT JOIN (SELECT e, d FROM u ORDER BY e LIMIT 5) s ON s.e = a ORDER BY s.e DESC",
            "SELECT * FROM t RIGHT JOIN u ON a = d JOIN (SELECT a AS p FROM t UNION ALL SELECT g FROM w) s ON s.p = d",
        ]),
    );
}

/// INDEXED BY and NOT INDEXED on either side.
#[test]
fn hints() {
    same(
        "hints",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t i INDEXED BY tb RIGHT JOIN t j ON i.b = j.a",
            "SELECT * FROM t i RIGHT JOIN t j INDEXED BY tb ON i.a = j.b",
            "SELECT * FROM t i NOT INDEXED FULL JOIN t j NOT INDEXED ON i.b = j.b WHERE j.b > 1",
        ]),
    );
}

/// With `sqlite_stat1`: Bloom filters on the lookups, and the plans the
/// statistics change.
#[test]
fn analyzed() {
    let setup = format!("{SETUP}\nANALYZE;");
    same(
        "analyzed",
        &setup,
        &with_plans(&[
            "SELECT * FROM t RIGHT JOIN u ON a = d",
            "SELECT * FROM u FULL JOIN t ON b = e WHERE a > 2",
            "SELECT * FROM z RIGHT JOIN t ON n = b AND a = 5",
            "SELECT * FROM u FULL JOIN t ON d = b, z WHERE m = 2",
            "SELECT * FROM u, (SELECT DISTINCT g, h, k FROM w) l",
        ]),
    );
}

/// Tables of attached and the TEMP database, WITHOUT ROWID ones too: a
/// merged subquery's expression is NULL in the join's NULL rows, and only
/// there (its guard reads the table's own key).
#[test]
fn other_databases() {
    same(
        "other_dbs",
        "ATTACH ':memory:' AS x;
CREATE TABLE u(d INT, e INT); INSERT INTO u VALUES(1,1),(2,2),(9,3);
CREATE TABLE w(k INT, v INT, PRIMARY KEY(k)) WITHOUT ROWID; INSERT INTO w VALUES(1,10),(2,NULL);
CREATE TABLE x.w(v INT, k INT, PRIMARY KEY(k)) WITHOUT ROWID; INSERT INTO x.w VALUES(NULL,1),(5,2);
CREATE TABLE x.t(a INT, b INT); INSERT INTO x.t VALUES(NULL,1),(7,2);
CREATE TEMP TABLE tt(a INT, b INT); INSERT INTO tt VALUES(NULL,1),(7,2);
CREATE TEMP TABLE tw(a INT, k INT, PRIMARY KEY(k)) WITHOUT ROWID; INSERT INTO tw VALUES(NULL,1),(7,2);",
        &with_plans(&[
            "SELECT u.d, s.n, s.k FROM u LEFT JOIN (SELECT coalesce(v,-1) n, k FROM w) s ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM u LEFT JOIN (SELECT coalesce(v,-1) n, k FROM x.w) s ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM u LEFT JOIN (SELECT coalesce(a,-1) n, b k FROM x.t) s ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM u LEFT JOIN (SELECT coalesce(a,-1) n, b k FROM tt) s ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM u LEFT JOIN (SELECT coalesce(a,-1) n, k FROM tw) s ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM (SELECT coalesce(v,-1) n, k FROM x.w) s RIGHT JOIN u ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM (SELECT coalesce(a,-1) n, b k FROM x.t) s FULL JOIN u ON s.k=u.d",
            "SELECT u.d, s.n, s.k FROM u RIGHT JOIN (SELECT coalesce(a,-1) n, k FROM tw) s ON s.k=u.d WHERE s.k>1",
            "SELECT u.d, tw.a FROM u RIGHT JOIN tw ON tw.k=u.d WHERE tw.k>0",
            "SELECT u.d, tw.v FROM u RIGHT JOIN x.w tw ON tw.k=u.d AND u.d=1 WHERE tw.k IN (1,2)",
        ]),
    );
}
