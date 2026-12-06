//! v0.17 (#59): the LIKE / GLOB optimisation (`isLikeOrGlob`).
//!
//! `x LIKE 'aBc%'` on a NOCASE index (GLOB on a BINARY one) is the
//! pin's virtual range `x >= 'ABC' AND x < 'abd'`: EXPLAIN QUERY PLAN's
//! `SEARCH t USING INDEX i (x>? AND x<?)`, and the rows in the index's
//! order, its TEXT range and then the same range as BLOBs. A pattern
//! that starts with a wildcard, a non-TEXT column with a numeric
//! prefix, a collation that does not fit and NOT LIKE keep the scan.
//!
//! Each query's rows (in order) and plan must be the pin's.
#![cfg(feature = "sql")]

mod common;

use hipp::storage::{FileError, block_on};
use hipp::{Config, Connection, Error, FileStorage, Step, Value};
use std::path::{Path, PathBuf};

type HErr = Error<FileError>;

/// The CLI's list rendering of a REAL.
fn fmt_real(f: f64) -> Vec<u8> {
    let mut t = hipp::arena::AVec::new();
    hipp::record::render_real(if f == 0.0 { 0.0 } else { f }, &mut t);
    t.as_slice().to_vec()
}

/// One statement's rows in the shell's list rendering.
async fn collect(db: &mut Connection<FileStorage>, sql: &str) -> Result<Vec<u8>, HErr> {
    let mut q = db.prepare(sql).await?;
    let mut out: Vec<u8> = Vec::new();
    while q.step().await? == Step::Row {
        for i in 0..q.column_count() {
            if i > 0 {
                out.push(b'|');
            }
            match q.column_value(i) {
                Some(Value::Null) | None => {}
                Some(Value::Integer(v)) => out.extend_from_slice(v.to_string().as_bytes()),
                Some(Value::Real(f)) => out.extend_from_slice(&fmt_real(f)),
                Some(Value::Text(b)) | Some(Value::Blob(b)) => out.extend_from_slice(b),
            }
        }
        out.push(b'\n');
    }
    Ok(out)
}

/// The pin shell's `eqp_render` of (id, parent, detail) rows.
#[cfg(feature = "explain")]
fn render(rows: &[(i64, i64, String)]) -> String {
    fn level(rows: &[(i64, i64, String)], parent: i64, prefix: &mut String, out: &mut String) {
        let kids: Vec<&(i64, i64, String)> = rows.iter().filter(|r| r.1 == parent).collect();
        for (i, r) in kids.iter().enumerate() {
            let more = i + 1 < kids.len();
            out.push_str(prefix);
            out.push_str(if more { "|--" } else { "`--" });
            out.push_str(&r.2);
            out.push('\n');
            let n = prefix.len();
            prefix.push_str(if more { "|  " } else { "   " });
            level(rows, r.0, prefix, out);
            prefix.truncate(n);
        }
    }
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::from("QUERY PLAN\n");
    level(rows, 0, &mut String::new(), &mut out);
    out
}

#[cfg(feature = "explain")]
async fn eqp_of(db: &mut Connection<FileStorage>, sql: &str) -> Result<String, String> {
    let mut st = db
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .await
        .map_err(|e| format!("{e:?}"))?;
    let mut rows = Vec::new();
    while let Step::Row = st.step().await.map_err(|e| format!("{e:?}"))? {
        let id = st.column_i64(0).expect("id");
        let parent = st.column_i64(1).expect("parent");
        let d = String::from_utf8(st.column_bytes(3).expect("detail").to_vec()).expect("utf8");
        rows.push((id, parent, d));
    }
    Ok(render(&rows))
}

/// Without `explain` there is no plan to compare.
#[cfg(not(feature = "explain"))]
async fn eqp_of(_db: &mut Connection<FileStorage>, _sql: &str) -> Result<String, String> {
    Err(String::new())
}

/// One query's answer: its rows (or the error) and its plan.
type Answer = (Result<Vec<u8>, String>, Result<String, String>);

/// Each query's answer from hipp, on the frozen VM when `vm` is set
/// and the hidden `vm` feature is on (else on today's executor).
fn hipp_answers_on(path: &Path, qs: &[String], vm: bool) -> Vec<Answer> {
    block_on(async {
        let fs = FileStorage::open(path).expect("fs open");
        // (The frozen VM, `vm`, keeps its own OFFSET / ORDER BY
        // handling: these shapes run on today's executor.)
        #[cfg(feature = "vm")]
        let cfg = Config::default().vm_off(!vm);
        #[cfg(not(feature = "vm"))]
        let cfg = {
            let _ = vm;
            Config::default()
        };
        let mut db = Connection::open(fs, cfg).await.expect("open");
        let mut out = Vec::new();
        for q in qs {
            let rows = collect(&mut db, q).await.map_err(|e| format!("{e:?}"));
            let plan = eqp_of(&mut db, q).await;
            out.push((rows, plan));
        }
        out
    })
}

/// The pin's output of `sql` on `path`, or its error.
fn pin(path: &Path, sql: &str) -> Result<String, String> {
    let out = std::process::Command::new(common::oracle())
        .arg(path)
        .arg(sql)
        .output()
        .expect("oracle runs");
    if out.status.success() && out.stderr.is_empty() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).to_string())
    }
}

fn fresh(tag: &str, schema: &str) -> PathBuf {
    let path = common::temp_db(&format!("v17like-{tag}"));
    common::cli(&path, schema);
    path
}

/// Whether a plan difference is the pre-existing gap `gaps_plan_cli`
/// recorded: the pin flattens a compound FROM subquery whose arms
/// agree in affinity into its reader, hipp keeps a co-routine.
fn compound_flattened(pin_plan: &str, hipp_plan: &str) -> bool {
    (pin_plan.starts_with("QUERY PLAN\n`--COMPOUND QUERY")
        || pin_plan.starts_with("QUERY PLAN\n`--MERGE (")
        || pin_plan.starts_with("QUERY PLAN\n|--COMPOUND QUERY")
        || pin_plan.starts_with("QUERY PLAN\n|--MERGE ("))
        && hipp_plan.starts_with("QUERY PLAN\n|--CO-ROUTINE")
}

/// Every difference of `qs` on the file at `path`: rows in order and
/// (with `plans`) plans.
fn diffs_on(path: &Path, qs: &[String], plans: bool) -> Vec<String> {
    diffs_vm(path, qs, plans, false)
}

/// `diffs_on`, on the frozen VM when `vm` is set (`hipp_answers_on`).
fn diffs_vm(path: &Path, qs: &[String], plans: bool, vm: bool) -> Vec<String> {
    let got = hipp_answers_on(path, qs, vm);
    let mut bad = Vec::new();
    for (q, (rows, plan)) in qs.iter().zip(got) {
        let p_rows = pin(path, q);
        match (&rows, &p_rows) {
            (Ok(h), Ok(p)) if h.as_slice() == p.as_bytes() => {}
            (Err(_), Err(_)) => {}
            _ => bad.push(format!(
                "{q}\n  pin rows : {p_rows:?}\n  hipp rows: {:?}",
                rows.as_ref()
                    .map(|r| String::from_utf8_lossy(r).to_string())
            )),
        }
        if !plans || !cfg!(feature = "explain") {
            continue;
        }
        let p_plan = pin(path, &format!("EXPLAIN QUERY PLAN {q}"));
        match (&plan, &p_plan) {
            (Ok(h), Ok(p)) if h == p || compound_flattened(p, h) => {}
            (Err(_), Err(_)) => {}
            _ => bad.push(format!(
                "{q}\n  pin plan : {p_plan:?}\n  hipp plan: {plan:?}"
            )),
        }
    }
    bad
}

/// A small xorshift PRNG (tests/fuzz_smoke.rs style).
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
    fn n(&mut self, k: u64) -> u64 {
        self.next() % k
    }
    fn pick<'a>(&mut self, l: &[&'a str]) -> &'a str {
        l[self.n(l.len() as u64) as usize]
    }
}

const SCHEMA: &str = "CREATE TABLE t(z TEXT COLLATE NOCASE, y TEXT, n, w);
CREATE INDEX tz ON t(z); CREATE INDEX ty ON t(y); CREATE INDEX tn ON t(n);
CREATE TABLE d(k TEXT COLLATE NOCASE, v); CREATE INDEX dk ON d(k DESC);
INSERT INTO t VALUES('abc','abc','abc',1),('ABd','ABd','ab',2),('b','b',12,3),
 (x'616263',x'616263',x'6162',4),('ab','ab','x',5),('a@x','a@x',5,6),('x%y','x%y',1,7),
 ('Abz','abz',1,8),(x'41427a','aZ',2,9),('éa','éa',3,10),(NULL,NULL,NULL,11),
 ('a_b','a_b','-1',12),(12,'12',-5,13),('abÿ','b','c',14);
INSERT INTO d SELECT z, w FROM t;";

#[test]
fn like_and_glob_ranges_match_the_pin() {
    let path = fresh("like", SCHEMA);
    let qs: Vec<String> = [
        "SELECT rowid, z FROM t WHERE z LIKE 'ab%'",
        "SELECT rowid, y FROM t WHERE y GLOB 'ab*'",
        "SELECT rowid, y FROM t WHERE y LIKE 'ab%'",
        "SELECT rowid, z FROM t WHERE z GLOB 'ab*'",
        "SELECT rowid, n FROM t WHERE n LIKE 'ab%'",
        "SELECT rowid, n FROM t WHERE n LIKE '12%'",
        "SELECT rowid, n FROM t WHERE n LIKE '-%'",
        "SELECT rowid, z FROM t WHERE z LIKE 'a_%'",
        "SELECT rowid, z FROM t WHERE z LIKE 'AB%' ORDER BY z DESC",
        "SELECT rowid, z FROM t WHERE z LIKE 'a@%'",
        "SELECT rowid, z FROM t WHERE z LIKE 'x!%%' ESCAPE '!'",
        "SELECT rowid, z FROM t WHERE z LIKE 'a!_%' ESCAPE '!'",
        "SELECT rowid, z FROM t WHERE z LIKE 'ab%' AND z > 'abc'",
        "SELECT rowid, z FROM t WHERE z LIKE '%ab'",
        "SELECT rowid, z FROM t WHERE z LIKE 'abc'",
        "SELECT rowid, z FROM t WHERE z NOT LIKE 'ab%'",
        "SELECT rowid, z FROM t WHERE z LIKE 'ab%' OR z = 'b'",
        "SELECT rowid FROM t WHERE rowid LIKE 'ab%'",
        "SELECT rowid, z FROM t WHERE z LIKE 'é%'",
        "SELECT count(*) FROM t WHERE z LIKE 'ab%'",
        "SELECT rowid, z FROM t WHERE like('ab%', z)",
        "SELECT rowid, z FROM t WHERE z LIKE 'ab%' COLLATE binary",
        "SELECT a.rowid, b.rowid FROM t AS a JOIN t AS b ON b.z LIKE 'ab%' WHERE a.w = 1",
        "SELECT rowid FROM t WHERE z LIKE 'ab%' AND y GLOB 'a*'",
        "SELECT rowid, z FROM t WHERE z LIKE 'ab'||char(255)||'%'",
        "SELECT rowid, k FROM d WHERE k LIKE 'ab%'",
        "SELECT rowid, k FROM d WHERE k LIKE 'ab%' ORDER BY k",
        "SELECT rowid, k FROM d WHERE k LIKE 'ab%' ORDER BY k DESC",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let bad = diffs_on(&path, &qs, true);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn like_writes_match_the_pin() {
    for (k, q) in [
        "UPDATE t SET w = w + 100 WHERE z LIKE 'ab%' RETURNING rowid, w",
        "DELETE FROM t WHERE y GLOB 'ab*' RETURNING rowid",
    ]
    .iter()
    .enumerate()
    {
        let path = fresh(&format!("likew{k}"), SCHEMA);
        let opath = fresh(&format!("likew{k}o"), SCHEMA);
        let got = hipp_answers_on(&path, &[q.to_string()], false);
        let want = pin(&opath, q);
        let rows = got[0]
            .0
            .as_ref()
            .map(|r| String::from_utf8_lossy(r).to_string());
        assert_eq!(rows.ok(), want.ok(), "{q}");
        let after = "SELECT rowid, z, w FROM t ORDER BY rowid";
        assert_eq!(
            pin(&path, after),
            pin(&opath, after),
            "{q}: the table after"
        );
    }
}

/// Generated patterns over generated data: rows in order and plans.
#[test]
fn like_patterns_generated() {
    let path = fresh("likegen", SCHEMA);
    let mut rng = Rng(0x5eed_1ce5);
    let pieces = ["a", "A", "b", "@", "_", "%", "x", "é", "1", "-", "Z", "["];
    let mut qs = Vec::new();
    for _ in 0..120 {
        let n = 1 + rng.n(4);
        let mut pat = String::new();
        for _ in 0..n {
            pat.push_str(rng.pick(&pieces));
        }
        let col = rng.pick(&["z", "y", "n"]);
        let op = rng.pick(&["LIKE", "GLOB"]);
        let pat = if op == "GLOB" {
            pat.replace('%', "*").replace('_', "?")
        } else {
            pat
        };
        let ord = rng.pick(&["", " ORDER BY 2", " ORDER BY 2 DESC"]);
        qs.push(format!(
            "SELECT rowid, {col} FROM t WHERE {col} {op} '{pat}'{ord}"
        ));
    }
    let bad = diffs_on(&path, &qs, true);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A UTF-16LE database: the same rows in the same order (a non-ASCII
/// prefix reads the whole index; the pin's prefix stops before it).
#[cfg(feature = "utf16")]
#[test]
fn like_in_a_utf16_database() {
    let path = fresh(
        "like16",
        &format!(
            "PRAGMA encoding = 'UTF-16le'; {SCHEMA} INSERT INTO t(z, y) VALUES ('éb', 'éb'), ('Éc', 'é');"
        ),
    );
    let qs: Vec<String> = [
        "SELECT rowid, z FROM t WHERE z LIKE 'é%'",
        "SELECT rowid, y FROM t WHERE y GLOB 'é*'",
        "SELECT rowid, z FROM t WHERE z LIKE 'ab%'",
        "SELECT rowid, y FROM t WHERE y GLOB 'ab*'",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let bad = diffs_on(&path, &qs, false);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
