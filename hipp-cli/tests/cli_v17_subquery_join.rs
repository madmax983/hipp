//! hipp-cli v0.17 (#60, leaf `planner`): FROM subqueries in SQLite's
//! join order, byte-for-byte the pinned oracle's stdout.
//!
//! The pin codes each FROM subquery before it plans its reader and
//! copies the subquery's `nSelectRow` to the source's row estimate: 320
//! or its LIMIT's, then its WHERE's output estimate when smaller (less
//! 30 under DISTINCT), 0 for an aggregate with no GROUP BY, at most 66
//! with one, and a compound's arms added (UNION, UNION ALL), the
//! smaller (INTERSECT) or the right one (EXCEPT). The join planner
//! orders the subquery with the reader's tables by that estimate, with
//! an automatic index and a Bloom filter where they pay, and a full
//! scan of the subquery delivers the reader's ORDER BY terms its own
//! ORDER BY repeats. Without an ORDER BY, the rows come in the order of
//! the pin's join. The plans come from EXPLAIN QUERY PLAN statements.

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
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17sj-{tag}"));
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

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b);
INSERT INTO t VALUES(1,'x'),(2,'y'),(3,'z');
CREATE TABLE u(c, d);
INSERT INTO u VALUES(2,'p'),(1,'q'),(3,'r'),(2,'s');
CREATE INDEX ud ON u(c);
CREATE TABLE w(e, f);
INSERT INTO w VALUES(3,1),(1,2),(2,3);";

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

/// Each estimate: a GROUP BY (66), an aggregate (0), a LIMIT, DISTINCT
/// (less 30), a WHERE, a join, and the compounds.
#[test]
fn subquery_estimates() {
    same(
        "estimates",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t, (SELECT c, count(*) AS n FROM u GROUP BY c) AS g WHERE g.c = t.a",
            "SELECT * FROM (SELECT c, count(*) AS n FROM u GROUP BY c) AS g, t WHERE g.c = t.a",
            "SELECT * FROM w, (SELECT max(c) AS m FROM u) AS s WHERE s.m = w.e",
            "SELECT * FROM (SELECT max(c) AS m FROM u) AS s, w WHERE s.m = w.e",
            "SELECT * FROM w, (SELECT c, d FROM u LIMIT 2) AS s WHERE s.c = w.e",
            "SELECT * FROM (SELECT c, d FROM u LIMIT 2) AS s, w WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT DISTINCT c FROM u) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c, d FROM u WHERE c > 1) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c, d FROM u WHERE c = 2) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT u.c, t.b FROM u, t WHERE u.c = t.a) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c FROM u UNION SELECT a FROM t) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c FROM u INTERSECT SELECT a FROM t) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c FROM u EXCEPT SELECT a FROM t) AS s WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c FROM u UNION ALL SELECT a FROM t LIMIT 3) AS s WHERE s.c = w.e",
        ]),
    );
}

/// A LEFT JOIN, and a subquery's ORDER BY delivering its reader's.
#[test]
fn subquery_orders() {
    same(
        "orders",
        SETUP,
        &with_plans(&[
            "SELECT * FROM t LEFT JOIN (SELECT c, count(*) AS n FROM u GROUP BY c) AS g ON g.c = t.a",
            "SELECT * FROM (SELECT c, d FROM u ORDER BY c DESC LIMIT 3) AS s, w WHERE s.c = w.e",
            "SELECT * FROM w, (SELECT c, d FROM u ORDER BY c LIMIT 3) AS s WHERE s.c = w.e ORDER BY s.c",
            "SELECT * FROM (SELECT c, d FROM u ORDER BY c LIMIT 3) AS s, w WHERE s.c = w.e ORDER BY s.c, w.f",
            "SELECT * FROM (SELECT a FROM t UNION SELECT e FROM w) AS s JOIN u ON u.c = s.a ORDER BY s.a",
        ]),
    );
}

/// An aggregate's one row, and three sources of which two are
/// subqueries.
#[test]
fn subquery_nested() {
    // A subquery inside a correlated subquery, through an automatic
    // index computed against the reader's row (rows only: the pin
    // starts that join's solver at `nQueryLoop`, which hipp does not
    // model).
    same(
        "correlated",
        SETUP,
        "SELECT (SELECT count(*) FROM (SELECT c FROM u GROUP BY c) AS g, w WHERE g.c = w.e AND w.f = t.a) FROM t;",
    );
    same(
        "nested",
        SETUP,
        &with_plans(&[
            "SELECT * FROM (SELECT count(*) AS n FROM u) AS g, w WHERE g.n = w.e",
            "SELECT * FROM t, (SELECT c FROM u GROUP BY c) AS g, (SELECT e FROM w LIMIT 2) AS h WHERE g.c = t.a AND h.e = g.c",
        ]),
    );
}

/// A small deterministic generator (an LCG): `n` joins of two or three
/// sources over the tables and FROM subqueries of each estimate's shape
/// (GROUP BY, LIMIT, DISTINCT, ORDER BY with a LIMIT, an aggregate, a
/// WHERE, UNION / INTERSECT / EXCEPT), with `,` / JOIN / LEFT JOIN,
/// count(*) and ORDER BY.
fn corpus(seed: u64, n: usize) -> Vec<String> {
    let mut s = seed;
    let mut next = move |m: u64| {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (s >> 33) % m
    };
    let tabs: [(&str, [&str; 2]); 3] = [("t", ["a", "b"]), ("u", ["c", "d"]), ("w", ["e", "f"])];
    let kv = || vec!["k".to_string(), "v".to_string()];
    let k = || vec!["k".to_string()];
    let mut out = Vec::new();
    for _ in 0..n {
        let ns = 2 + next(2) as usize;
        let mut srcs: Vec<(String, String, Vec<String>)> = Vec::new();
        for i in 0..ns {
            let alias = format!("s{i}");
            let (nm, cols) = tabs[next(3) as usize];
            let (n2, c2) = tabs[next(3) as usize];
            let (c0, c1) = (cols[0], cols[1]);
            let (src, names) = match next(10) {
                0..=2 => (nm.to_string(), vec![c0.to_string(), c1.to_string()]),
                3 => (
                    format!("(SELECT {c0} AS k, count(*) AS v FROM {nm} GROUP BY 1)"),
                    kv(),
                ),
                4 => (
                    format!(
                        "(SELECT {c0} AS k, {c1} AS v FROM {nm} LIMIT {})",
                        1 + next(4)
                    ),
                    kv(),
                ),
                5 => (format!("(SELECT DISTINCT {c1} AS k FROM {nm})"), k()),
                6 => (
                    format!("(SELECT {c0} AS k, {c1} AS v FROM {nm} ORDER BY 1 DESC LIMIT 3)"),
                    kv(),
                ),
                7 => (format!("(SELECT max({c0}) AS k FROM {nm})"), k()),
                8 => (
                    format!("(SELECT {c0} AS k, {c1} AS v FROM {nm} WHERE {c0} > 1)"),
                    kv(),
                ),
                _ => {
                    let op = ["UNION", "INTERSECT", "EXCEPT"][next(3) as usize];
                    (
                        format!(
                            "(SELECT {c0} AS k FROM {nm} {op} SELECT {} FROM {n2})",
                            c2[0]
                        ),
                        k(),
                    )
                }
            };
            srcs.push((src, alias, names));
        }
        let mut from = format!("{} AS {}", srcs[0].0, srcs[0].1);
        let mut conds = Vec::new();
        for i in 1..ns {
            let (a_src, a_alias, a_cols) = &srcs[i];
            let b = &srcs[next(i as u64) as usize];
            let cond = format!(
                "{a_alias}.{} = {}.{}",
                a_cols[next(a_cols.len() as u64) as usize],
                b.1,
                b.2[next(b.2.len() as u64) as usize]
            );
            match next(3) {
                0 => {
                    from.push_str(&format!(", {a_src} AS {a_alias}"));
                    conds.push(cond);
                }
                1 => from.push_str(&format!(" JOIN {a_src} AS {a_alias} ON {cond}")),
                _ => from.push_str(&format!(" LEFT JOIN {a_src} AS {a_alias} ON {cond}")),
            }
        }
        let count = next(3) == 0;
        let items = if count { "count(*)" } else { "*" };
        let mut q = format!("SELECT {items} FROM {from}");
        if !conds.is_empty() {
            q.push_str(" WHERE ");
            q.push_str(&conds.join(" AND "));
        }
        if !count && next(4) == 0 {
            q.push_str(&format!(" ORDER BY {}.{}", srcs[0].1, srcs[0].2[0]));
        }
        out.push(q);
    }
    out
}

#[test]
fn generated_subquery_joins() {
    let qs = corpus(61, 240);
    for (k, chunk) in qs.chunks(40).enumerate() {
        let stmts: Vec<&str> = chunk.iter().map(String::as_str).collect();
        same(&format!("gen{k}"), SETUP, &with_plans(&stmts));
    }
}
