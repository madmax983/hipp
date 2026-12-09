//! hipp-cli v0.17 (#60, leaf `planner`): a multi-row VALUES in FROM
//! read as SQLite reads it, byte-for-byte the pinned oracle's stdout.
//!
//! The pin's parser turns a constant multi-row VALUES into a co-routine
//! (`sqlite3MultiValues`, `N-ROW VALUES CLAUSE`) and the flattener
//! brings it up into its reader, so the join planner orders it with the
//! reader's tables: a 1,048,576-row estimate, an automatic index set up
//! at the reduced cost of an ephemeral source, and a Bloom filter. A
//! chain of one-row selects (`SCAN n CONSTANT ROWS`: a WITH clause, a
//! CAST or a subquery in the first row) and a UNION ALL of such parts
//! stay subqueries that the planner orders by their row counts. Without
//! an ORDER BY, the rows come in the order of the pin's join. The plans
//! come from EXPLAIN QUERY PLAN statements.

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
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17vj-{tag}"));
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

#[test]
fn values_clause_in_the_join_order() {
    same(
        "clause",
        SETUP,
        &with_plans(&[
            // The VALUES rows drive the join: rows in their order.
            "SELECT * FROM t, (VALUES (2),(1),(3)) AS v WHERE t.a = v.column1",
            "SELECT * FROM (VALUES (2),(1),(3)) AS v, t WHERE t.a = v.column1",
            "SELECT b FROM t, (VALUES (3),(1)) AS v WHERE t.a = v.column1 AND t.b > 'a'",
            // An automatic index and a Bloom filter on the VALUES.
            "SELECT * FROM u, (VALUES (3),(1)) AS v WHERE u.c = v.column1",
            "SELECT * FROM (VALUES (2),(1),(3)) AS v JOIN u ON u.c = v.column1",
            "SELECT count(*) FROM (VALUES (1),(2),(3)) AS v, w WHERE v.column1 = w.f",
            "SELECT * FROM w LEFT JOIN (VALUES (3,'a'),(1,'b')) AS v ON w.e = v.column1",
            "SELECT * FROM (VALUES (1),(2)) AS v LEFT JOIN w ON w.e = v.column1",
            "SELECT * FROM (VALUES (1),(2)) AS a, (VALUES (2),(3)) AS b WHERE a.column1 = b.column1",
            // No join term: FROM order.
            "SELECT * FROM t, (VALUES (2),(1),(3)) AS v",
            "SELECT * FROM t JOIN (VALUES (2),(1),(3)) AS v ON t.b < 'z'",
            // A lone VALUES, and one under a subquery or IN.
            "SELECT * FROM (VALUES (2),(1),(3))",
            "SELECT column1 FROM (VALUES (2),(1),(3)) WHERE column1 > 1",
            "SELECT * FROM t, (SELECT * FROM (VALUES (2),(1))) AS v WHERE t.a = v.column1",
            "SELECT * FROM t WHERE a IN (SELECT column1 FROM (VALUES (2),(1)))",
            "SELECT (SELECT max(column1) FROM (VALUES (1),(2))) FROM w",
            // A compound arm's VALUES is flattened; a window's is read
            // in the window's subquery.
            "SELECT * FROM (VALUES (1),(2)) UNION ALL SELECT 3",
            "SELECT row_number() OVER () FROM (VALUES (1),(2))",
            // Not flattened: a DISTINCT reader's LEFT JOIN right side, and
            // a RIGHT JOIN's right operand.
            "SELECT DISTINCT * FROM w LEFT JOIN (VALUES (1),(2)) v ON v.column1 = w.e",
            "SELECT * FROM w RIGHT JOIN (VALUES (1),(2)) v ON v.column1 = w.e",
            // ... unless the WHERE makes the LEFT JOIN inner.
            "SELECT DISTINCT w.e FROM w LEFT JOIN (VALUES (2,1),(3,2)) AS v ON v.column1 = w.f, t WHERE t.b = v.column1",
            "SELECT * FROM t, (VALUES (2),(1),(3)) AS v WHERE t.a = v.column1 ORDER BY v.column1",
        ]),
    );
}

#[test]
fn constant_row_chains_in_the_join_order() {
    same(
        "chains",
        SETUP,
        &with_plans(&[
            // `SCAN n CONSTANT ROWS`: n rows, ordered as such.
            "SELECT * FROM t, (VALUES (CAST(2 AS INT)),(1)) AS v WHERE t.a = v.column1",
            "WITH x AS (SELECT 1) SELECT * FROM t, (VALUES (2),(1),(3)) AS v WHERE t.a = v.column1",
            "SELECT * FROM w, (VALUES (random()),(2)) v WHERE v.column1 = w.e",
            "SELECT * FROM w, (VALUES (1),((SELECT 2))) v WHERE v.column1 = w.e",
            "SELECT * FROM t, (SELECT 2 AS x) v WHERE t.a = v.x",
            "SELECT * FROM t, (SELECT 2 AS x UNION ALL SELECT 1) v WHERE t.a = v.x",
            // A one-row select before a VALUES co-routine.
            "SELECT * FROM w, (VALUES (CAST(2 AS INT)),(3),(1)) v WHERE w.e = v.column1",
            "SELECT * FROM w, (SELECT 2 AS x UNION ALL VALUES (3),(1)) v WHERE w.e = v.x",
            // A CROSS JOIN's subquery is materialized.
            "SELECT DISTINCT w.e FROM w CROSS JOIN (VALUES (CAST(1 AS INT)),(3)) AS v LEFT JOIN w AS x ON x.f = w.f WHERE v.column1 = w.e",
        ]),
    );
}

/// The planner's other inputs the corpus met: a LEFT JOIN that changes
/// nothing omitted after the one past it, and a DISTINCT whose ORDER BY
/// repeats its result list (a GROUP BY to the pin) omitting none.
#[test]
fn noop_left_joins() {
    same(
        "noop",
        SETUP,
        &with_plans(&[
            "SELECT DISTINCT t.a FROM t LEFT JOIN u ON u.c = t.a LEFT JOIN w ON w.e = u.c",
            "SELECT DISTINCT t.a FROM t LEFT JOIN u ON u.c = t.a LEFT JOIN w ON w.e = u.c ORDER BY 1",
            "SELECT DISTINCT w.e FROM w LEFT JOIN t ON t.a = w.f ORDER BY 1",
            "SELECT DISTINCT t.b FROM t LEFT JOIN u ON u.c = t.a ORDER BY t.b",
        ]),
    );
}

/// A small deterministic generator (an LCG): `n` joins of two or three
/// sources over the tables and VALUES lists of mixed types, some with a
/// CAST first row, with `,` / JOIN / LEFT JOIN / CROSS JOIN, count(*),
/// DISTINCT and ORDER BY.
fn corpus(seed: u64, n: usize) -> Vec<String> {
    let mut s = seed;
    let mut next = move |m: u64| {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (s >> 33) % m
    };
    let tabs: [(&str, [&str; 2]); 3] = [("t", ["a", "b"]), ("u", ["c", "d"]), ("w", ["e", "f"])];
    let lits = ["1", "2", "3", "NULL", "'x'", "'p'", "2.0", "'2'"];
    let mut out = Vec::new();
    for _ in 0..n {
        let ns = 2 + next(2) as usize;
        let mut srcs: Vec<(String, String, Vec<String>)> = Vec::new();
        for i in 0..ns {
            let alias = format!("s{i}");
            if next(2) == 0 {
                let (nm, cols) = tabs[next(3) as usize];
                srcs.push((
                    nm.to_string(),
                    alias,
                    cols.iter().map(|c| (*c).to_string()).collect(),
                ));
            } else {
                let rows = 2 + next(3);
                let k = 1 + next(2) as usize;
                let cast = next(7) == 0;
                let mut v = String::from("(VALUES ");
                for r in 0..rows {
                    if r > 0 {
                        v.push(',');
                    }
                    v.push('(');
                    for j in 0..k {
                        if j > 0 {
                            v.push(',');
                        }
                        let l = lits[next(lits.len() as u64) as usize];
                        if cast && r == 0 {
                            v.push_str(&format!("CAST({l} AS INT)"));
                        } else {
                            v.push_str(l);
                        }
                    }
                    v.push(')');
                }
                v.push(')');
                srcs.push((v, alias, (1..=k).map(|j| format!("column{j}")).collect()));
            }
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
            match next(4) {
                0 => {
                    from.push_str(&format!(", {a_src} AS {a_alias}"));
                    conds.push(cond);
                }
                1 => from.push_str(&format!(" JOIN {a_src} AS {a_alias} ON {cond}")),
                2 => from.push_str(&format!(" LEFT JOIN {a_src} AS {a_alias} ON {cond}")),
                _ => {
                    from.push_str(&format!(" CROSS JOIN {a_src} AS {a_alias}"));
                    conds.push(cond);
                }
            }
        }
        let items = match next(3) {
            0 => "*".to_string(),
            1 => "count(*)".to_string(),
            _ => format!("DISTINCT {}.{}", srcs[0].1, srcs[0].2[0]),
        };
        let mut q = format!("SELECT {items} FROM {from}");
        if !conds.is_empty() {
            q.push_str(" WHERE ");
            q.push_str(&conds.join(" AND "));
        }
        if items != "count(*)" && next(5) == 0 {
            q.push_str(" ORDER BY 1");
        }
        out.push(q);
    }
    out
}

#[test]
fn generated_values_joins() {
    let qs = corpus(60, 240);
    for (k, chunk) in qs.chunks(40).enumerate() {
        let stmts: Vec<&str> = chunk.iter().map(String::as_str).collect();
        same(&format!("gen{k}"), SETUP, &with_plans(&stmts));
    }
}
