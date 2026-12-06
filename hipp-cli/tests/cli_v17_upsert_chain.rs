//! hipp-cli v0.17 parity unit `upsert_chain` (#45, #56): chained
//! upserts (several `ON CONFLICT` clauses on one INSERT) and the
//! functions `unistr`, `unistr_quote` and `sqlite_source_id`, as the
//! shell shows them: byte-for-byte the pinned oracle's (SQLite 3.54.1)
//! stdout, failing exactly where it fails.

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
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17up-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("test.db")
}

/// A script on stdin: stdout, whether stderr had anything, and
/// whether the shell exited 0.
fn run_stdin(bin: &Path, db: &Path, input: &str) -> (String, bool, bool) {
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
        !out.stderr.is_empty(),
        out.status.success(),
    )
}

/// `setup` then `script` on stdin, each engine on its own fresh
/// file: the same stdout, the same error presence and exit status.
fn same(tag: &str, setup: &str, script: &str) {
    let h = temp_db(&format!("{tag}-h"));
    let o = temp_db(&format!("{tag}-o"));
    let input = format!("{setup}\n{script}");
    let want = run_stdin(&oracle(), &o, &input);
    let got = run_stdin(&hipp_bin(), &h, &input);
    assert_eq!(got, want, "script:\n{input}");
}

const SETUP: &str = "CREATE TABLE u(k INTEGER PRIMARY KEY, j UNIQUE, m UNIQUE, v);
INSERT INTO u VALUES (1, 1, 1, 1), (2, 2, 2, 2);";

#[test]
fn chained_upserts_pick_the_clause_the_pin_picks() {
    same(
        "pick",
        SETUP,
        "INSERT INTO u VALUES (3, 1, 3, 9) ON CONFLICT (k) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = excluded.v WHERE v < 10;
SELECT * FROM u;
INSERT INTO u VALUES (1, 2, 1, 5) ON CONFLICT (m) DO UPDATE SET v = 30 ON CONFLICT (j) DO UPDATE SET v = 10;
SELECT * FROM u;
INSERT INTO u VALUES (2, 7, 2, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = v + 100 RETURNING k, v;
INSERT INTO u VALUES (1, 8, 8, 5) ON CONFLICT (j) DO UPDATE SET v = 30 ON CONFLICT (m) DO UPDATE SET v = 10;
INSERT INTO u VALUES (5, 9, 1, 5) ON CONFLICT (j) DO NOTHING ON CONFLICT (j) DO UPDATE SET v = 0;
INSERT INTO u VALUES (1, 1, 6, 0) ON CONFLICT (j) DO UPDATE SET v = -1 ON CONFLICT DO UPDATE SET v = -2;
SELECT * FROM u;
INSERT INTO u VALUES (6, 6, 6, 6), (1, 6, 9, 0), (7, 1, 7, 0) ON CONFLICT (m) DO UPDATE SET v = v + 10 ON CONFLICT (j) DO UPDATE SET v = v + 100 ON CONFLICT DO NOTHING;
SELECT * FROM u;",
    );
}

#[test]
fn chained_upsert_syntax_and_target_errors() {
    same(
        "err",
        SETUP,
        "INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT DO NOTHING ON CONFLICT (j) DO NOTHING;
INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (v) DO NOTHING;
INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT (nope) DO NOTHING;
INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING ON CONFLICT DO NOTHING ON CONFLICT DO NOTHING;
INSERT INTO u VALUES (9, 9, 9, 9) ON CONFLICT (j) DO NOTHING RETURNING k ON CONFLICT (m) DO NOTHING;
SELECT count(*) FROM u;",
    );
}

#[test]
fn chained_upsert_plans_show_each_do_update() {
    same(
        "eqp",
        SETUP,
        "EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (j) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT (k) DO UPDATE SET v = (SELECT min(j) FROM u);
EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT (m) DO UPDATE SET v = (SELECT max(v) FROM u) ON CONFLICT DO UPDATE SET v = (SELECT min(k) FROM u);
EXPLAIN QUERY PLAN INSERT INTO u VALUES (1, 1, 1, 5) ON CONFLICT DO UPDATE SET v = (SELECT max(v) FROM u);
EXPLAIN QUERY PLAN INSERT INTO u(j, m, v) VALUES (1, 1, 5) ON CONFLICT DO UPDATE SET v = (SELECT max(v) FROM u);",
    );
}

#[test]
fn unistr_and_source_id_match_the_pin() {
    same(
        "fn",
        "CREATE TABLE s(x);",
        r"SELECT sqlite_source_id();
SELECT unistr('a\0041é\+01F600\U0001F600\\b'), unistr(NULL), unistr(12), typeof(unistr(x'41'));
SELECT hex(unistr('\0000z')), hex(unistr('\D800')), hex(unistr('\U7FFFFFFF'));
SELECT unistr('\q');
SELECT unistr('ab\');
SELECT unistr('\12');
SELECT unistr_quote('it''s'), unistr_quote(char(1, 92, 10)), unistr_quote(1.5), unistr_quote(x'00ff'), unistr_quote(NULL);
SELECT 'after';",
    );
}
