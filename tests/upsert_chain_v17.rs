//! v0.17 parity units `upsert_chain` (#45) and the missing scalar
//! functions (#56), against the pinned oracle (SQLite 3.54.1):
//!
//! - An INSERT takes a chain of `ON CONFLICT` clauses; only the last
//!   may omit its target. The conflicts are checked in the pin's
//!   order (the targeted indexes in clause order, then the others; the
//!   rowid first unless the first clause targets an index, then right
//!   after the clause before the rowid's), and the first conflict
//!   decides: its own clause (the first that names its constraint, or
//!   the untargeted last one), else the statement's conflict action.
//!   EXPLAIN QUERY PLAN shows each DO UPDATE once per check it codes.
//! - `unistr()`, `unistr_quote()` and `sqlite_source_id()` answer as
//!   the pin; `sqlite_compileoption_used()` / `_get()` answer from
//!   hipp's own claimed options (the pin's depend on its C build).
//!   `sqlite_offset()` stays unknown: the pin's build leaves it out.
//!
//! Each script's rows (or the presence of an error) must be the
//! pin's.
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

/// One statement's rows in the shell's list rendering (an EXPLAIN
/// QUERY PLAN as the shell's tree).
async fn collect(db: &mut Connection<FileStorage>, sql: &str) -> Result<Vec<u8>, HErr> {
    let mut q = db.prepare(sql).await?;
    let eqp = sql.starts_with("EXPLAIN QUERY PLAN");
    let mut out: Vec<u8> = Vec::new();
    let mut plan: Vec<(i64, i64, String)> = Vec::new();
    while q.step().await? == Step::Row {
        if eqp {
            let d = String::from_utf8_lossy(q.column_bytes(3).unwrap_or(&[])).to_string();
            plan.push((
                q.column_i64(0).unwrap_or(0),
                q.column_i64(1).unwrap_or(0),
                d,
            ));
            continue;
        }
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
    if eqp {
        out.extend_from_slice(render(&plan).as_bytes());
    }
    Ok(out)
}

/// The pin shell's `eqp_render` of (id, parent, detail) rows.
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
    let path = common::temp_db(&format!("v17up-{tag}"));
    common::cli(&path, schema);
    path
}

/// hipp's answer to a script (statements separated by `;;`), on a
/// fresh connection to `path`, stopping at the first error.
fn hipp_script(path: &Path, sc: &str) -> Result<String, String> {
    block_on(async {
        let fs = FileStorage::open(path).expect("fs open");
        #[cfg(feature = "vm")]
        let cfg = Config::default().vm_off(true);
        #[cfg(not(feature = "vm"))]
        let cfg = Config::default();
        let mut db = Connection::open(fs, cfg).await.expect("open");
        let mut out = Vec::new();
        for st in sc.split(";;").map(str::trim).filter(|s| !s.is_empty()) {
            match collect(&mut db, st).await {
                Ok(r) => out.extend_from_slice(&r),
                Err(e) => return Err(format!("{e:?}")),
            }
        }
        Ok(String::from_utf8_lossy(&out).to_string())
    })
}

/// Each script run on a fresh file by each engine: the same rows and
/// the same error presence, and the same file contents after it.
fn script_same(tag: &str, schema: &str, scripts: &[&str]) {
    let mut bad = Vec::new();
    for (k, sc) in scripts.iter().enumerate() {
        let path = fresh(&format!("{tag}{k}"), schema);
        let p = pin(&path, sc);
        let path2 = fresh(&format!("{tag}{k}h"), schema);
        let h = hipp_script(&path2, sc);
        match (&p, &h) {
            (Ok(a), Ok(b)) if a == b => {}
            (Err(_), Err(_)) => {}
            _ => bad.push(format!("{sc}\n  pin : {p:?}\n  hipp: {h:?}")),
        }
        // The rows the statements left, read back by the pin.
        let dump = "SELECT * FROM u ORDER BY 1";
        if schema.contains("TABLE u") && pin(&path, dump) != pin(&path2, dump) {
            bad.push(format!("{sc}\n  table u differs after the script"));
        }
    }
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
}

const U: &str = "CREATE TABLE u(k INTEGER PRIMARY KEY, j UNIQUE, m UNIQUE, v);
INSERT INTO u VALUES (1, 1, 1, 1), (2, 2, 2, 2);";

#[test]
fn issue_45_reproduction() {
    let path = fresh(
        "i45",
        "CREATE TABLE u (k PRIMARY KEY, j UNIQUE, v); INSERT INTO u VALUES (1, 1, 1);",
    );
    let got = hipp_script(
        &path,
        "INSERT INTO u VALUES (2, 1, 5) ON CONFLICT (k) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v WHERE v < 10;; SELECT * FROM u",
    );
    assert_eq!(got.as_deref(), Ok("1|1|5\n"));
}

#[test]
fn chained_upsert_clause_choice() {
    script_same(
        "pick",
        U,
        &[
            // The first conflict in check order decides.
            "INSERT INTO u VALUES (3, 1, 3, 9) ON CONFLICT (k) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v",
            "INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (m) DO UPDATE SET v = 30 ON CONFLICT (j) DO UPDATE SET v = 10",
            "INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            "INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (k) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            "INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (rowid) DO UPDATE SET v = 10",
            // The rowid is checked after the first clause's index,
            // here before m's: no clause of its own fails it.
            "INSERT INTO u VALUES (1, 7, 2, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            "INSERT INTO u VALUES (1, 7, 2, 5) ON CONFLICT (m) DO UPDATE SET v = 30 ON CONFLICT (j) DO UPDATE SET v = 10",
            // ... unless a clause before the rowid's arbitrates it.
            "INSERT INTO u VALUES (1, 2, 7, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (k) DO NOTHING ON CONFLICT (m) DO UPDATE SET v = 10",
            "INSERT INTO u VALUES (1, 7, 2, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10 ON CONFLICT (k) DO NOTHING",
            // A repeated target never fires; the untargeted last
            // clause takes the rest.
            "INSERT INTO u VALUES (5, 1, 9, 5) ON CONFLICT (j) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = 0",
            "INSERT INTO u VALUES (5, 2, 1, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (j) DO NOTHING ON CONFLICT DO UPDATE SET v = 99",
            "INSERT INTO u VALUES (5, 9, 1, 5) ON CONFLICT (j) DO NOTHING ON CONFLICT (j) DO NOTHING",
            // Multi-row, RETURNING, excluded, a filter, a SELECT source.
            "INSERT INTO u VALUES (6, 6, 6, 6), (1, 6, 9, 0), (7, 1, 7, 0), (8, 2, 1, 0) ON CONFLICT (m) DO UPDATE SET v = v + 10 ON CONFLICT (j) DO UPDATE SET v = v + 100 ON CONFLICT DO NOTHING RETURNING k, v",
            "INSERT INTO u VALUES (3, 1, 3, 9), (4, 2, 4, 9) ON CONFLICT (k) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v * 2 WHERE excluded.k > 3 RETURNING *",
            "INSERT INTO u SELECT 1, 2, 1, 5 WHERE 1 ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            // A subquery in a later clause only (expanded like the
            // first clause's).
            "INSERT INTO u VALUES (1, 7, 1, 5) ON CONFLICT (j) DO NOTHING ON CONFLICT (m) DO UPDATE SET v = (SELECT max(k) + 40 FROM u) WHERE EXISTS (SELECT 1 FROM u WHERE k = 2)",
            // OR IGNORE / OR REPLACE for the unarbitrated conflicts.
            "INSERT OR IGNORE INTO u VALUES (1, 7, 2, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            "INSERT OR REPLACE INTO u VALUES (1, 7, 7, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10",
            // A DO UPDATE that itself conflicts fails the statement.
            "INSERT INTO u VALUES (3, 1, 2, 9) ON CONFLICT (j) DO UPDATE SET m = 2 ON CONFLICT (m) DO UPDATE SET v = 0",
        ],
    );
}

#[test]
fn chained_upsert_composite_collated_and_without_rowid_targets() {
    script_same(
        "keys",
        "CREATE TABLE w(a, b, c, v, UNIQUE(a, b), UNIQUE(c)); INSERT INTO w VALUES (1, 1, 1, 0);
CREATE TABLE n(a TEXT, b, v, UNIQUE(a COLLATE NOCASE), UNIQUE(b)); INSERT INTO n VALUES ('x', 1, 0);
CREATE TABLE r(k, j, v, PRIMARY KEY(k, j)) WITHOUT ROWID; CREATE UNIQUE INDEX rv ON r(v); INSERT INTO r VALUES (1, 1, 1);",
        &[
            "INSERT INTO w VALUES (1, 1, 2, 5) ON CONFLICT (c) DO NOTHING ON CONFLICT (b, a) DO UPDATE SET v = excluded.v;; SELECT * FROM w",
            "INSERT INTO w VALUES (1, 1, 1, 5) ON CONFLICT (c) DO UPDATE SET v = 7 ON CONFLICT (b, a) DO UPDATE SET v = 8;; SELECT * FROM w",
            "INSERT INTO n VALUES ('X', 2, 5) ON CONFLICT (b) DO NOTHING ON CONFLICT (a COLLATE NOCASE) DO UPDATE SET v = 9;; SELECT * FROM n",
            "INSERT INTO n VALUES ('X', 2, 5) ON CONFLICT (b) DO NOTHING ON CONFLICT (a COLLATE BINARY) DO UPDATE SET v = 9;; SELECT * FROM n",
            "INSERT INTO r VALUES (1, 1, 2) ON CONFLICT (v) DO UPDATE SET v = 50 ON CONFLICT (j, k) DO UPDATE SET v = 60;; SELECT * FROM r",
            "INSERT INTO r VALUES (1, 1, 1) ON CONFLICT (v) DO UPDATE SET v = 50 ON CONFLICT (j, k) DO UPDATE SET v = 60;; SELECT * FROM r",
            "INSERT INTO r VALUES (2, 2, 1) ON CONFLICT (k, j) DO NOTHING ON CONFLICT (v) DO UPDATE SET v = 70;; SELECT * FROM r",
        ],
    );
}

#[test]
fn chained_upsert_errors() {
    script_same(
        "err",
        U,
        &[
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT DO NOTHING ON CONFLICT (j) DO NOTHING",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT DO NOTHING ON CONFLICT DO NOTHING",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (v) DO NOTHING",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (nope) DO NOTHING",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (m) DO UPDATE SET nope = 1",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING RETURNING k ON CONFLICT (m) DO NOTHING",
            "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (m) DO NOTHING RETURNING k",
        ],
    );
}

#[test]
fn chained_upsert_triggers_and_foreign_keys() {
    script_same(
        "trig",
        "CREATE TABLE u(k INTEGER PRIMARY KEY, j UNIQUE, m UNIQUE, v);
CREATE TABLE log(a, b);
CREATE TRIGGER tu AFTER UPDATE ON u BEGIN INSERT INTO log VALUES ('u', new.v); END;
CREATE TRIGGER ti AFTER INSERT ON u BEGIN INSERT INTO log VALUES ('i', new.v); END;
INSERT INTO u VALUES (1, 1, 1, 1);",
        &[
            "INSERT INTO u VALUES (2, 1, 5, 5) ON CONFLICT (k) DO UPDATE SET v = 1 ON CONFLICT (j) DO UPDATE SET v = 55;; SELECT * FROM log",
            "INSERT INTO u VALUES (2, 2, 2, 5) ON CONFLICT (k) DO UPDATE SET v = 1 ON CONFLICT (j) DO UPDATE SET v = 55;; SELECT * FROM log",
            "CREATE TRIGGER t2 AFTER INSERT ON log WHEN new.a = 'x' BEGIN INSERT INTO u VALUES (1, 9, 1, 0) ON CONFLICT (j) DO NOTHING ON CONFLICT (m) DO UPDATE SET v = v + 1000; END;; INSERT INTO log VALUES ('x', 0);; SELECT * FROM u",
        ],
    );
    script_same(
        "fk",
        "PRAGMA foreign_keys = ON;
CREATE TABLE p(id INTEGER PRIMARY KEY, j UNIQUE);
CREATE TABLE u(k INTEGER PRIMARY KEY, j UNIQUE, m UNIQUE, v REFERENCES p(j));
INSERT INTO p VALUES (1, 10), (2, 20); INSERT INTO u VALUES (1, 1, 1, 10);",
        &[
            "PRAGMA foreign_keys = ON;; INSERT INTO u VALUES (2, 1, 2, 20) ON CONFLICT (m) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v;; SELECT * FROM u",
            "PRAGMA foreign_keys = ON;; INSERT INTO u VALUES (2, 1, 2, 30) ON CONFLICT (m) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v;; SELECT * FROM u",
        ],
    );
}

#[cfg(feature = "explain")]
#[test]
fn chained_upsert_plans() {
    script_same(
        "eqp",
        U,
        &[
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT (k) DO UPDATE SET v = (SELECT min(j) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (m) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT DO UPDATE SET v = (SELECT min(k) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (m) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT (j) DO UPDATE SET v = (SELECT min(k) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT (j) DO UPDATE SET v = (SELECT min(k) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT DO UPDATE SET v = (SELECT max(v) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u(j, m, v) VALUES (1, 1, 5) ON CONFLICT DO UPDATE SET v = (SELECT max(v) FROM u)",
            "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO NOTHING ON CONFLICT (m) DO UPDATE SET v = (SELECT min(k) FROM u) RETURNING (SELECT 7)",
        ],
    );
}

#[test]
fn unistr_source_id_and_unistr_quote() {
    script_same(
        "fn",
        "CREATE TABLE s(x); INSERT INTO s VALUES ('a\\u0042'), (NULL), (x'5c5c');",
        &[
            "SELECT sqlite_source_id(), sqlite_version()",
            r"SELECT unistr('a\0041é\+01F600\U0001F600\\b'), unistr(NULL), unistr(12), typeof(unistr(x'41'))",
            r"SELECT hex(unistr('\0000z')), hex(unistr('\D800')), hex(unistr('\U7FFFFFFF')), hex(unistr('￿'))",
            "SELECT unistr(x), typeof(unistr(x)) FROM s",
            r"SELECT unistr('\q')",
            r"SELECT unistr('ab\')",
            r"SELECT unistr('\12')",
            r"SELECT unistr('\u12g4')",
            r"SELECT unistr('\+12345')",
            "SELECT unistr()",
            "SELECT unistr(1, 2)",
            "SELECT unistr_quote('it''s'), unistr_quote(char(1, 92, 10)), unistr_quote(char(92)), unistr_quote(1.5), unistr_quote(7), unistr_quote(x'00ff'), unistr_quote(NULL)",
            "SELECT sqlite_offset(x) FROM s",
            "CREATE TABLE g(a, b AS (sqlite_source_id()))",
            "CREATE TABLE g(a, b AS (unistr(a)));; INSERT INTO g(a) VALUES ('\\0041');; SELECT * FROM g",
            "CREATE TABLE g(a);; CREATE INDEX gi ON g(sqlite_compileoption_used(a))",
        ],
    );
}

/// The compile options hipp claims (its own, not the pin's C build's):
/// `sqlite_compileoption_get` walks them, `sqlite_compileoption_used`
/// finds each by name, with or without `SQLITE_` and a `=value`.
#[test]
fn compile_option_functions() {
    let path = fresh("co", "CREATE TABLE z(x);");
    let all = hipp_script(
        &path,
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 40) SELECT sqlite_compileoption_get(i) FROM n WHERE sqlite_compileoption_get(i) IS NOT NULL",
    )
    .expect("runs");
    let opts: Vec<&str> = all.lines().collect();
    assert!(opts.contains(&"THREADSAFE=0"), "{opts:?}");
    let mut sorted = opts.clone();
    sorted.sort_unstable();
    assert_eq!(opts, sorted, "the pin lists its options sorted");
    for o in &opts {
        let base = o.split('=').next().unwrap_or(o);
        for name in [
            o.to_string(),
            format!("sqlite_{}", base.to_lowercase()),
            base.to_string(),
        ] {
            let got = hipp_script(
                &path,
                &format!("SELECT sqlite_compileoption_used('{name}')"),
            );
            assert_eq!(got.as_deref(), Ok("1\n"), "{name}");
        }
    }
    let got = hipp_script(
        &path,
        "SELECT sqlite_compileoption_used('THREADSAFE=1'), sqlite_compileoption_used('THREAD'), sqlite_compileoption_used(''), sqlite_compileoption_used('ENABLE_GEOPOLY'), sqlite_compileoption_used(NULL), sqlite_compileoption_used(0)",
    );
    assert_eq!(got.as_deref(), Ok("0|0|0|0||0\n"));
    let got = hipp_script(
        &path,
        "SELECT sqlite_compileoption_get(-1), sqlite_compileoption_get(4294967296 + 0) = sqlite_compileoption_get(0), sqlite_compileoption_get('0') = sqlite_compileoption_get(0.9), sqlite_compileoption_get(NULL) = sqlite_compileoption_get(0), sqlite_compileoption_get(1000)",
    );
    assert_eq!(got.as_deref(), Ok("|1|1|1|\n"));
    #[cfg(feature = "fts5")]
    assert!(opts.contains(&"ENABLE_FTS5"));
    assert_eq!(opts.contains(&"ENABLE_FTS3"), cfg!(feature = "fts4"));
    assert_eq!(opts.contains(&"ENABLE_FTS4"), cfg!(feature = "fts4"));
    #[cfg(not(feature = "json"))]
    assert!(opts.contains(&"OMIT_JSON"));
    #[cfg(feature = "json")]
    assert!(!opts.contains(&"OMIT_JSON"));
}
