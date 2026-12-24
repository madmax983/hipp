//! v0.17: SQL errors print as the pin shell prints them.
//!
//! The pin's `runOneSqlLine` writes one line per failed chunk:
//! `Parse error` (the statement failed to prepare) or `Error` (it
//! failed while stepping: the pin's result formatter reports the bare
//! message, with no code), where the SQL came from (`in 2nd command
//! line argument`, `near line 3`, `near line 3 of f.sql`), the
//! message, for a prepare error the primary result code when above 1,
//! and for one with an offset two context lines pointing at it. hipp
//! printed its own `Error: Schema { kind: UnknownTable }` before.
//!
//! The first tests check hipp's lines as the pin's 3.54.1 shell source
//! and messages give them (they run without the pin); the last
//! compares stderr with the live pin byte for byte, object names
//! included (`no such table: nope`; v0.17, #54).

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17err-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// `bin` with `args` in `dir`, `input` on stdin.
fn run_in(bin: &Path, dir: &Path, args: &[&str], input: &str) -> Output {
    use std::io::Write;
    let mut child = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cli spawns");
    let _ = child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes());
    child.wait_with_output().expect("cli finishes")
}

/// One run: the arguments, standard input and a `.read` file
/// (`f.sql`) when not empty.
struct Case {
    args: &'static [&'static str],
    stdin: &'static str,
    file: &'static str,
    /// hipp's stderr, the pin's byte for byte.
    hipp: &'static str,
}

const CASES: &[Case] = &[
    Case {
        args: &[":memory:", "SELEC 1;"],
        stdin: "",
        file: "",
        hipp: "Parse error in 2nd command line argument: near \"SELEC\": syntax error\n  SELEC 1;\n  ^--- error here\n",
    },
    Case {
        args: &[":memory:", "SELECT 1 FROM;"],
        stdin: "",
        file: "",
        hipp: "Parse error in 2nd command line argument: near \";\": syntax error\n  SELECT 1 FROM;\n               ^--- error here\n",
    },
    Case {
        args: &[":memory:", "SELECT 1", "SELECT (1"],
        stdin: "",
        file: "",
        hipp: "Parse error in 3rd command line argument: incomplete input\n",
    },
    Case {
        args: &[":memory:", "SELECT 'abc"],
        stdin: "",
        file: "",
        hipp: "Parse error in 2nd command line argument: unrecognized token: \"'abc\"\n  SELECT 'abc\n         ^--- error here\n",
    },
    Case {
        args: &["-cmd", "SELEC 1", ":memory:", "SELECT 2;"],
        stdin: "",
        file: "",
        hipp: "Parse error in 2nd command line argument: near \"SELEC\": syntax error\n  SELEC 1\n  ^--- error here\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "SELECT 1;\n\nSELECT abs(-9223372036854775808);\n",
        file: "",
        hipp: "Error near line 3: integer overflow\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "CREATE TABLE t(a);\nCREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT RAISE(ABORT, 'boom'); END;\nINSERT INTO t\n  VALUES(1);\n",
        file: "",
        hipp: "Error near line 3: boom\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "SELECT 1 FROM sqlite_schema WHERE name = 'a' AND type = 'b' AND sql = 'c' ORDER BY;\n",
        file: "",
        hipp: "Parse error near line 1: near \";\": syntax error\n  E name = 'a' AND type = 'b' AND sql = 'c' ORDER BY;\n                                      error here ---^\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "BEGIN;\nBEGIN;\n",
        file: "",
        hipp: "Error near line 2: cannot start a transaction within a transaction\n",
    },
    Case {
        args: &[":memory:", "SELECT * FROM nope;"],
        stdin: "",
        file: "",
        hipp: "Parse error in 2nd command line argument: no such table: nope\n",
    },
    Case {
        args: &[
            ":memory:",
            "CREATE TABLE t(a UNIQUE); INSERT INTO t VALUES(1); INSERT INTO t VALUES(1);",
        ],
        stdin: "",
        file: "",
        hipp: "Error in 2nd command line argument: UNIQUE constraint failed: t.a\n",
    },
    Case {
        args: &[":memory:"],
        stdin: ".read f.sql\n",
        file: "SELECT 1;\nSELECT nosuch(1);\n",
        hipp: "Parse error near line 2 of f.sql: no such function: nosuch\n  SELECT nosuch(1);\n         ^--- error here\n",
    },
    Case {
        args: &[":memory:", ".read f.sql"],
        stdin: "",
        file: "\nSELECT * FROM nope;\n",
        hipp: "Parse error near line 2 of f.sql: no such table: nope\n",
    },
    // (`error_text`: named, and placed in the text the user typed even
    // when the statement runs on an attached database.)
    Case {
        args: &[":memory:"],
        stdin: "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1);\n",
        file: "",
        hipp: "Parse error near line 2: table t has 2 columns but 1 values were supplied\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "ATTACH ':memory:' AS x;\nCREATE TABLE x.t(a);\nSELECT a FROM x.t WHERE zz = 1;\n",
        file: "",
        hipp: "Parse error near line 3: no such column: zz\n  SELECT a FROM x.t WHERE zz = 1;\n                          ^--- error here\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "CREATE TABLE t(a);\nCREATE TABLE t(a);\n",
        file: "",
        hipp: "Parse error near line 2: table t already exists\n  CREATE TABLE t(a);\n               ^--- error here\n",
    },
    Case {
        args: &[":memory:"],
        stdin: "CREATE TABLE t(a INT) STRICT;\nINSERT INTO t VALUES('x');\n",
        file: "",
        hipp: "Error near line 2: cannot store TEXT value in INT column t.a\n",
    },
];

fn run(bin: &Path, tag: &str, c: &Case) -> String {
    let dir = temp_dir(tag);
    if !c.file.is_empty() {
        std::fs::write(dir.join("f.sql"), c.file).expect("write f.sql");
    }
    let out = run_in(bin, &dir, c.args, c.stdin);
    String::from_utf8(out.stderr).expect("utf8 stderr")
}

/// hipp's lines, as the pin's shell source words them.
#[test]
fn error_lines_take_the_pins_shape() {
    for (i, c) in CASES.iter().enumerate() {
        let got = run(&hipp_bin(), &format!("h{i}"), c);
        assert_eq!(got, c.hipp, "{:?} {:?}", c.args, c.stdin);
    }
}

/// The live pin: the same lines, object names included (v0.17, #54).
#[test]
fn error_lines_match_the_pin() {
    for (i, c) in CASES.iter().enumerate() {
        let h = run(&hipp_bin(), &format!("dh{i}"), c);
        let o = run(&oracle(), &format!("do{i}"), c);
        assert_eq!(h, o, "{:?} {:?}", c.args, c.stdin);
    }
}

#[test]
fn ordinals_are_sqlites() {
    let dir = temp_dir("ord");
    let mut args = vec![":memory:"];
    args.extend(std::iter::repeat_n("SELECT 1;", 9));
    args.push("SELEC");
    let out = run_in(&hipp_bin(), &dir, &args, "");
    let err = String::from_utf8(out.stderr).expect("utf8");
    assert!(
        err.starts_with("Parse error in 11th command line argument:"),
        "{err}"
    );
}
