//! hipp-cli v0.17 (#60, last part, leaf `planner`): how the pin plans a
//! query around its subqueries, byte-for-byte its stdout.
//!
//! - A UNION ALL FROM subquery is flattened into its reader, one copy
//!   of the reader per arm (`flattenSubquery`'s compound case), and a
//!   compound's ORDER BY names its columns by position.
//! - A materialized subquery is read backwards where that delivers the
//!   reader's ORDER BY; a co-routine is not.
//! - A correlated subquery's join is planned for the rows the
//!   enclosing loops run it (`nQueryLoop`).
//! - A term the reader's constants fix is pushed into the subquery
//!   (`propagateConstants` before `pushDownWhereTerms`), into a window
//!   query on its PARTITION BY columns only.
//! - A sort after an ordered prefix sorts the remaining terms
//!   (`nOBSat`) under joins and windows too.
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
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17un-{tag}"));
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
CREATE TABLE u(d INT, e INT, f TEXT);
INSERT INTO u VALUES(3,1,'b'),(1,6,'a'),(5,2,'d'),(3,4,'c'),(6,1,'a'),(2,2,'b');
CREATE INDEX ud ON u(d);
CREATE TABLE w(g INT, h INT, k TEXT);
INSERT INTO w VALUES(4,3,'d'),(1,1,'a'),(4,2,'b'),(2,5,'c'),(1,2,'a');
CREATE INDEX wgh ON w(g,h);
CREATE TABLE z(m INT, n INT, o TEXT);
INSERT INTO z VALUES(1,3,'c'),(2,1,'a'),(3,3,'b'),(4,2,'d');
CREATE VIEW v AS SELECT a, b, c FROM t UNION ALL SELECT d, e, f FROM u;";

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

/// UNION ALL flattened into its reader: alone, in joins on either side,
/// under ORDER BY, LIMIT, an aggregate, nested, and where it may not be.
#[test]
fn union_all_flattened() {
    same(
        "unfold",
        SETUP,
        &with_plans(&[
            "SELECT * FROM v WHERE a = 3",
            "SELECT b, a + 1 FROM v WHERE b > 2 ORDER BY b",
            "SELECT a FROM v ORDER BY a DESC LIMIT 3",
            "SELECT * FROM v, w WHERE g = v.a",
            "SELECT * FROM w, v WHERE g = v.b AND v.a > 1",
            "SELECT * FROM v JOIN z ON m = v.a ORDER BY v.a, n",
            "SELECT * FROM v LEFT JOIN w ON g = v.a",
            "SELECT * FROM w LEFT JOIN v ON v.a = g",
            "SELECT count(*), max(a) FROM v",
            "SELECT DISTINCT a FROM v WHERE a < 4",
            "SELECT count(*) FROM (SELECT a FROM v WHERE b = 2)",
            "SELECT a FROM (SELECT a, b FROM v UNION ALL SELECT m, n FROM z) WHERE b = 3 ORDER BY 1",
            "SELECT d FROM u UNION SELECT a FROM (SELECT a FROM t UNION ALL SELECT g FROM w) ORDER BY 1",
            "SELECT a, (SELECT max(b) FROM v WHERE v.a = t.b) FROM t",
            "SELECT * FROM t WHERE a IN (SELECT b FROM v WHERE a > 2)",
            "SELECT a FROM (SELECT a FROM t UNION ALL SELECT d FROM u LIMIT 8) WHERE a > 1",
        ]),
    );
}

/// A compound's ORDER BY by name, alias and position, in either
/// direction, with a COLLATE.
#[test]
fn compound_order_by_name() {
    same(
        "names",
        SETUP,
        &with_plans(&[
            "SELECT a, b FROM t UNION ALL SELECT d, e FROM u ORDER BY a",
            "SELECT a, b FROM t UNION ALL SELECT d, e FROM u ORDER BY e DESC, d",
            "SELECT a AS p, b FROM t UNION SELECT g, h FROM w ORDER BY p DESC",
            "SELECT a, c FROM t EXCEPT SELECT g, k FROM w ORDER BY c, a",
            "SELECT a, c FROM t UNION ALL SELECT d, f FROM u ORDER BY c COLLATE NOCASE, a",
            "SELECT a, c FROM t UNION SELECT d, f FROM u ORDER BY c COLLATE NOCASE, a",
            "SELECT a, b FROM t INTERSECT SELECT d, e FROM u UNION ALL SELECT g, h FROM w ORDER BY b",
        ]),
    );
}

/// A subquery's own order read backwards when it is materialized.
#[test]
fn read_in_reverse() {
    same(
        "reverse",
        SETUP,
        &with_plans(&[
            "WITH s AS MATERIALIZED (SELECT g, h FROM w ORDER BY g LIMIT 4) SELECT * FROM s ORDER BY g DESC",
            "SELECT * FROM (SELECT g, h FROM w ORDER BY g LIMIT 4) ORDER BY g DESC",
            "SELECT * FROM (SELECT d, e FROM u ORDER BY d LIMIT 5) AS s, z WHERE m = s.e ORDER BY s.d DESC",
            "WITH s AS MATERIALIZED (SELECT d, e FROM u ORDER BY d DESC, e LIMIT 5) SELECT * FROM s, z WHERE m = s.e ORDER BY s.d, s.e DESC",
            "WITH s AS MATERIALIZED (SELECT g AS p, h FROM w ORDER BY g LIMIT 9) SELECT p, count(*) FROM s GROUP BY p ORDER BY p DESC",
            "WITH s AS MATERIALIZED (SELECT a FROM t UNION SELECT d FROM u) SELECT a FROM s ORDER BY a DESC LIMIT 2",
        ]),
    );
}

/// Joins inside correlated subqueries, planned for the enclosing loops.
#[test]
fn correlated_joins() {
    same(
        "correlated",
        SETUP,
        &with_plans(&[
            "SELECT a, (SELECT max(l.n) FROM w i, z l WHERE i.h = l.m AND i.k = t.c) FROM t",
            "SELECT a, (SELECT group_concat(l.n) FROM w i, z l WHERE i.h = l.n AND i.g = t.b) FROM t",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM z i, z l WHERE i.m = l.n AND i.n = t.b)",
            "SELECT m FROM z WHERE n IN (SELECT i.e FROM u i, w j WHERE i.e = j.h AND j.k = z.o)",
            "SELECT t.a, (SELECT count(*) FROM z i, z j WHERE i.m = j.n AND i.n = t.b) FROM t, u WHERE t.b = u.e",
            "SELECT (SELECT count(*) FROM (SELECT d FROM u GROUP BY d) AS g, z WHERE g.d = z.m AND z.n = t.a) FROM t",
        ]),
    );
}

/// Terms with propagated constants, and into a window's partition.
#[test]
fn pushed_down() {
    same(
        "pushed",
        SETUP,
        &with_plans(&[
            "SELECT * FROM (SELECT d AS p, count(*) AS q FROM u GROUP BY d) AS s, t WHERE t.a = 3 AND s.p = t.a",
            "SELECT * FROM t JOIN (SELECT g AS p, max(h) AS q FROM w GROUP BY g) AS s ON s.p = t.b WHERE t.b = 4",
            "SELECT * FROM (SELECT DISTINCT g AS p, k AS q FROM w) AS s, z WHERE z.m = 4 AND s.p <= z.m",
            "SELECT * FROM (SELECT d AS p, e AS q FROM u UNION SELECT g, h FROM w) AS s, t WHERE t.a = 2 AND s.p = t.a",
            "SELECT * FROM (SELECT d AS p, row_number() OVER (PARTITION BY d ORDER BY e) AS q FROM u) WHERE p = 3",
            "SELECT * FROM (SELECT d AS p, row_number() OVER (PARTITION BY d ORDER BY e) AS q FROM u) WHERE q = 1",
            "SELECT * FROM (SELECT d AS p, row_number() OVER (ORDER BY e, d) AS q FROM u) WHERE p = 3",
        ]),
    );
}

/// A sorter after an ordered prefix, from a join's path and a window's
/// partitions.
#[test]
fn partly_ordered() {
    same(
        "partly",
        SETUP,
        &with_plans(&[
            "SELECT d, n FROM u, z WHERE e = m ORDER BY d, n",
            "SELECT g, h, sum(h) OVER (PARTITION BY g ORDER BY k) FROM w",
            "SELECT g, h, rank() OVER (PARTITION BY g ORDER BY h) AS r FROM w ORDER BY g, h DESC",
            "SELECT a, b, row_number() OVER (ORDER BY a, b, c) AS r, max(b) OVER (ORDER BY a) FROM t",
            "SELECT a, b, rank() OVER (PARTITION BY a ORDER BY b) AS r FROM t ORDER BY r, a",
            "SELECT a, m, sum(n) OVER (PARTITION BY a ORDER BY m) FROM t, z ORDER BY a, m",
        ]),
    );
}

type Next<'a> = &'a mut dyn FnMut(u64) -> usize;

const TABS: [(&str, [&str; 3]); 4] = [
    ("t", ["a", "b", "c"]),
    ("u", ["d", "e", "f"]),
    ("w", ["g", "h", "k"]),
    ("z", ["m", "n", "o"]),
];

/// `SELECT .. AS p, .. AS q FROM ..`, of a kind the reader flattens,
/// materializes or runs as a co-routine.
fn sub(next: Next<'_>) -> String {
    let (t1, [x, y, s]) = TABS[next(4)];
    let (t2, [x2, y2, _]) = TABS[next(4)];
    let ord = ["1", "1 DESC", "2, 1", "1, 2 DESC"][next(4)];
    let cmp = ["<", "=", ">"][next(3)];
    let n = 1 + next(5);
    match next(8) {
        0..=2 => format!(
            "SELECT {x} AS p, {y} AS q FROM {t1} UNION ALL SELECT {x2}, {y2} FROM {t2} WHERE {y2} {cmp} {n}"
        ),
        3 => format!("SELECT {x} AS p, count(*) AS q FROM {t1} GROUP BY {x}"),
        4 => format!(
            "SELECT {x} AS p, {y} AS q FROM {t1} ORDER BY {ord} LIMIT {}",
            n + 2
        ),
        5 => format!("SELECT {x} AS p, {y} AS q FROM {t1} UNION SELECT {x2}, {y2} FROM {t2}"),
        6 => format!(
            "SELECT {x} AS p, row_number() OVER (PARTITION BY {x} ORDER BY {y}, {s}) AS q FROM {t1}"
        ),
        _ => format!("SELECT DISTINCT {x} AS p, {y} AS q FROM {t1}"),
    }
}

/// A small deterministic generator (an LCG): `n` readers of [`sub`],
/// alone or joined, with a term on a constant, ORDER BY and LIMIT, and
/// joins inside correlated subqueries.
fn corpus(seed: u64, n: usize) -> Vec<String> {
    let mut s = seed;
    let mut next = move |m: u64| {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((s >> 33) % m) as usize
    };
    let mut out = Vec::new();
    for _ in 0..n {
        let (t, [x, y, _]) = TABS[next(4)];
        if next(4) == 0 {
            let ((t1, [i0, i1, _]), (t2, [l0, l1, _])) = (TABS[next(4)], TABS[next(4)]);
            let (on, by) = ([i0, i1][next(2)], [l0, l1][next(2)]);
            let what = ["max(l.", "count(l.", "group_concat(l."][next(3)];
            out.push(format!(
                "SELECT {x}, (SELECT {what}{l1}) FROM {t1} AS i, {t2} AS l WHERE i.{on} = l.{by} AND i.{i1} = {t}.{y}) FROM {t}"
            ));
            continue;
        }
        let body = sub(&mut next);
        let (with, src) = match next(3) {
            0 => (format!("WITH s AS MATERIALIZED ({body}) "), "s".to_string()),
            _ => (String::new(), format!("({body}) AS s")),
        };
        let (from, mut conds) = match next(5) {
            0 | 1 => (src, Vec::new()),
            2 => (format!("{src}, {t}"), vec![format!("s.p = {y}")]),
            3 => (format!("{t}, {src}"), vec![format!("s.p = {x}")]),
            _ => (format!("{src} LEFT JOIN {t} ON {x} = s.p"), Vec::new()),
        };
        let k = 1 + next(5);
        match next(4) {
            0 => conds.push(format!("s.p = {k}")),
            1 => conds.push(format!("s.q < {k}")),
            2 if conds.len() == 1 => {
                conds.push(format!(
                    "{} = {k}",
                    if conds[0].ends_with(x) { x } else { y }
                ));
            }
            _ => {}
        }
        let mut q = format!("{with}SELECT p, q FROM {from}");
        if !conds.is_empty() {
            q.push_str(&format!(" WHERE {}", conds.join(" AND ")));
        }
        match next(6) {
            0 => q.push_str(" ORDER BY p"),
            1 => q.push_str(" ORDER BY p DESC"),
            2 => q.push_str(" ORDER BY p DESC, q"),
            3 => q.push_str(" ORDER BY q, p LIMIT 3"),
            _ => {}
        }
        out.push(q);
    }
    out
}

#[test]
fn generated_subquery_readers() {
    let qs = corpus(60, 400);
    for (k, chunk) in qs.chunks(50).enumerate() {
        let stmts: Vec<&str> = chunk.iter().map(String::as_str).collect();
        same(&format!("gen{k}"), SETUP, &with_plans(&stmts));
    }
}
