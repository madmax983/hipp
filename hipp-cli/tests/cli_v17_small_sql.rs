//! hipp-cli v0.17 small SQL gaps: the statements of
//! `tests/fixtures/small_sql_v17.txt` through the shell with `-header`,
//! so the column names of parenthesised joins (`*` of a join in
//! parentheses, `id:1`) and of a FROM subquery with a column named TRUE
//! are the pinned oracle's too. A line starting with `~` is left to
//! `tests/small_sql_v17.rs`, which compares rows alone.

use std::path::{Path, PathBuf};
use std::process::Command;

const CORPUS: &str = include_str!("../../tests/fixtures/small_sql_v17.txt");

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

/// stdout, and whether the script ran to its end.
fn run(bin: &Path, script: &str) -> (String, bool) {
    let out = Command::new(bin)
        .args(["-header", ":memory:", script])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("cli runs");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

#[test]
fn column_names_match_the_pin() {
    let hipp = PathBuf::from(env!("CARGO_BIN_EXE_hipp"));
    let mut bad = String::new();
    let (mut setup, mut n) = ("", 0);
    for l in CORPUS.lines() {
        if let Some(s) = l.strip_prefix('=') {
            setup = s.trim();
        } else if !l.is_empty() && !l.starts_with(['#', '[', '~']) {
            let script = format!("{setup}{l}");
            let (o, h) = (run(&oracle(), &script), run(&hipp, &script));
            if o != h {
                bad.push_str(&format!("{script}\n  pin : {o:?}\n  hipp: {h:?}\n"));
            }
            n += 1;
        }
    }
    assert!(bad.is_empty(), "{bad}");
    assert!(n > 250, "the corpus shrank: {n}");
}
