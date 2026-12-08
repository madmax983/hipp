//! hipp-cli v0.17 parity, #65 (shell modes): the output modes the
//! shell used to refuse (`html`, `tcl`, `c`, `jatom`, `jobject`,
//! `qbox`, `psql`, `count`, `off`), the formatter's output before a
//! statement fails while stepping, `.eqp on|off`, `.version` and the
//! `-psql` / `-html` options, compared byte for byte with the live pin's
//! shell (SQLite 3.54.1): stdout, stderr (an SQL error's text aside)
//! and the exit status.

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

/// A fresh, empty directory for one run.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17md-{tag}"));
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

/// How strictly stderr is compared.
#[derive(Clone, Copy, PartialEq)]
enum Err {
    /// Byte for byte (the program name read as such).
    Exact,
    /// Only whether there is any: the run holds an SQL error, whose
    /// text is hipp's own.
    Sql,
}

/// One command line on both shells: the same exit status, stdout and
/// stderr.
fn check(tag: &str, args: &[&str], input: &str, err: Err) {
    let (hd, od) = (temp_dir(&format!("{tag}-h")), temp_dir(&format!("{tag}-o")));
    let h = run_in(&hipp_bin(), &hd, args, input);
    let o = run_in(&oracle(), &od, args, input);
    let who = |b: &Path, out: &[u8]| {
        String::from_utf8_lossy(out).replace(b.to_string_lossy().as_ref(), "SHELL")
    };
    let ctx = format!("{tag}: {args:?} {input:?}");
    assert_eq!(h.status.code(), o.status.code(), "{ctx}: exit status");
    assert_eq!(
        String::from_utf8_lossy(&h.stdout),
        String::from_utf8_lossy(&o.stdout),
        "{ctx}: stdout"
    );
    match err {
        Err::Exact => assert_eq!(
            who(&hipp_bin(), &h.stderr),
            who(&oracle(), &o.stderr),
            "{ctx}: stderr"
        ),
        Err::Sql => assert_eq!(
            h.stderr.is_empty(),
            o.stderr.is_empty(),
            "{ctx}: stderr {:?} / {:?}",
            String::from_utf8_lossy(&h.stderr),
            String::from_utf8_lossy(&o.stderr)
        ),
    }
}

fn same(tag: &str, args: &[&str]) {
    check(tag, args, "", Err::Exact);
}

fn same_stdin(tag: &str, input: &str, err: Err) {
    check(tag, &[":memory:"], input, err);
}

/// A deterministic xorshift generator (as `tests/fuzz_smoke.rs`).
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
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.next() % 100 < pct
    }
}

/// The modes this unit adds.
const NEW_MODES: [&str; 9] = [
    "html", "tcl", "c", "jatom", "jobject", "qbox", "psql", "count", "off",
];

/// Every mode the shell renders.
const ALL_MODES: [&str; 21] = [
    "ascii", "box", "c", "column", "count", "csv", "html", "insert", "jatom", "jobject", "json",
    "line", "list", "markdown", "off", "psql", "qbox", "quote", "table", "tabs", "tcl",
];

/// A table of every value kind: integers, reals, text with quotes,
/// separators, html's special characters, a newline, a tab and
/// non-ASCII, blobs, NULL.
const TABLE: &str = "CREATE TABLE t(a INTEGER, b TEXT, c REAL, d BLOB, e); INSERT INTO t \
    VALUES(1,'hello',2.5,x'0102',NULL),(-20,'a|b\"c''d<&>',1e100,x'',3),\
    (NULL,'line1'||char(10)||'line2',0.0,NULL,'tab'||char(9)||'x'),\
    (123456789,'ünï',-0.5,x'41ff00',1.0);";

/// Every new mode under every `.headers`, separator and NULL text,
/// over rows and over no row, and `.mode`'s and `.show`'s description
/// of the result.
#[test]
fn new_modes_render_like_the_pin() {
    let mut n = 0;
    for m in NEW_MODES {
        for h in [None, Some("on"), Some("off"), Some("always")] {
            for sep in [None, Some(".separator , X")] {
                for nv in [None, Some(".nullvalue NIL")] {
                    let mode = format!(".mode {m}");
                    let mut args = vec![":memory:", TABLE];
                    let hs = h.map(|h| format!(".headers {h}"));
                    if let Some(h) = &hs {
                        args.push(h);
                    }
                    args.push(&mode);
                    if let Some(s) = sep {
                        args.push(s);
                    }
                    if let Some(v) = nv {
                        args.push(v);
                    }
                    args.extend([
                        "SELECT * FROM t",
                        "SELECT * FROM t WHERE 0",
                        "SELECT a FROM t WHERE a = 1",
                        ".mode",
                        ".show",
                    ]);
                    n += 1;
                    same(&format!("modes{n}"), &args);
                }
            }
        }
    }
}

/// Reals, texts and blobs each new mode writes its own way.
#[test]
fn new_modes_write_values_like_the_pin() {
    for m in NEW_MODES {
        let mode = format!(".mode {m}");
        same(
            "reals",
            &[
                ":memory:",
                &mode,
                "SELECT 0.1, 1.0/3, 1e-5, 123456789012345678.0, -0.0, 1e15, 1e16, 9e999, \
                 -9e999, 1.5e300, 100.0, 5e-324, 1.7976931348623157e308",
            ],
        );
        same(
            "texts",
            &[
                ":memory:",
                ".headers on",
                &mode,
                "SELECT '' AS e, 'a,b' AS c, 'a b' AS s, ' lead' AS l, 'a''b' AS q, \
                 'a\"b' AS dq, char(13) AS cr, char(127) AS del, 'ü' AS u, char(1) AS c1, \
                 'a\\b' AS bs, 'x'||char(0)||'y' AS nul, x'00ff80' AS bl, 'a|b' AS p, \
                 char(8)||char(12)||char(31) AS ctl, '<&>''\"' AS h, \
                 'a'||char(10)||'b' AS nl, 'a'||char(9)||'b' AS tab, \
                 'r'||char(13)||char(10)||'n' AS crlf, x'' AS eb, 'NULL' AS tn",
            ],
        );
        same(
            "names",
            &[
                ":memory:",
                ".headers on",
                &mode,
                "SELECT 1 AS \"<a>\", 2 AS \"x\"\"y\", 3 AS \"t\tab\", 4 AS 日本, 5 AS \"\"",
            ],
        );
    }
}

/// `count` and `off` over statements without a result (DDL, DML,
/// PRAGMA writes, transactions) and with one, and the switch back.
#[test]
fn count_and_off_cover_every_statement() {
    for m in ["count", "off"] {
        same_stdin(
            m,
            &format!(
                ".mode {m}\nCREATE TABLE t(x);\nINSERT INTO t VALUES(1),(2),(3);\n\
                 SELECT * FROM t;\nSELECT * FROM t WHERE 0;\nBEGIN;\nUPDATE t SET x = x + 1;\n\
                 COMMIT;\nINSERT INTO t VALUES(4) RETURNING x;\nPRAGMA user_version = 3;\n\
                 PRAGMA user_version;\nSELECT 1; SELECT 2 UNION ALL SELECT 3;\n.mode\n.show\n\
                 .mode list\nSELECT count(*) FROM t;\n.show\n"
            ),
            Err::Exact,
        );
    }
}

/// The formatter's output when a statement fails while stepping: the
/// rows before the error (a columnar mode's table of them), a json
/// mode's closing bracket, the count, titles over no row; nothing for
/// a columnar mode with no row.
#[test]
fn output_before_a_step_error_matches_pin() {
    for m in ALL_MODES {
        for h in ["on", "always", "off"] {
            same_stdin(
                "steperr",
                &format!(
                    "CREATE TABLE t(x);\nINSERT INTO t VALUES(1),(2),(-9223372036854775808),(4);\n\
                     .headers {h}\n.mode {m}\nSELECT abs(x) AS v FROM t;\n\
                     SELECT abs(x) AS v FROM t WHERE x < 0;\nSELECT 'after';\n"
                ),
                Err::Sql,
            );
        }
    }
}

/// `.eqp on|off`: each statement's plan before it runs (none for a
/// statement without one), in every mode, and `.show`'s line.
#[test]
fn eqp_matches_pin() {
    same_stdin(
        "eqp",
        ".eqp on\n.show\nCREATE TABLE t(a INTEGER PRIMARY KEY, b, c);\n\
         CREATE INDEX tb ON t(b);\nINSERT INTO t VALUES(1, 2, 3), (2, 3, 4);\n\
         SELECT * FROM t WHERE b = 2;\nSELECT * FROM t WHERE a = 1;\n\
         SELECT * FROM t, t AS u WHERE t.b = u.c ORDER BY 1;\n\
         SELECT b, count(*) FROM t GROUP BY b;\nUPDATE t SET c = 5 WHERE b = 3;\n\
         DELETE FROM t WHERE c = 9;\nSELECT (SELECT max(a) FROM t) + 1;\n\
         EXPLAIN QUERY PLAN SELECT * FROM t;\n.mode box\nSELECT a FROM t WHERE b > 0;\n\
         .eqp off\nSELECT a FROM t WHERE b = 2;\n.show\n",
        Err::Exact,
    );
    same_stdin(
        "eqp-usage",
        ".eqp\n.eqp on off\n.eqp yes\n.show\n.eqp 0\n.show\n.eq on\n.show\n",
        Err::Exact,
    );
}

/// The `-html` and `-psql` options set those modes; the new modes
/// without an option of their own stay unknown options.
#[test]
fn mode_options_match_pin() {
    for o in ["-html", "-psql", "--html", "--psql"] {
        same(o, &[o, ":memory:", "SELECT 1 AS a, 'x<y' AS b, NULL AS c"]);
    }
    for o in [
        "-tcl", "-count", "-off", "-qbox", "-jatom", "-jobject", "-c",
    ] {
        same(o, &[o, ":memory:", "SELECT 1"]);
    }
}

/// `.mode` with a word after the mode: the insert table's name, also
/// after another mode (the pin takes it there too).
#[test]
fn mode_table_word_matches_pin() {
    same(
        "tblword",
        &[
            ":memory:",
            ".mode list tbl",
            ".mode insert",
            ".mode",
            "SELECT 1 AS a",
            ".mode html x",
            ".mode",
        ],
    );
}

/// `.version`: the pin's two lines, `SQLite VERSION SOURCE-ID` and the
/// compiler's (hipp's name in the source id, as `-version`).
#[test]
fn version_command_has_the_pins_layout() {
    let h = run_in(
        &hipp_bin(),
        &temp_dir("dver-h"),
        &[":memory:", ".version"],
        "",
    );
    let o = run_in(
        &oracle(),
        &temp_dir("dver-o"),
        &[":memory:", ".version"],
        "",
    );
    let (h, o) = (
        String::from_utf8_lossy(&h.stdout).into_owned(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    );
    let hl: Vec<&str> = h.lines().collect();
    let ol: Vec<&str> = o.lines().collect();
    assert_eq!(hl.len(), ol.len(), "{h:?} / {o:?}");
    let hw: Vec<&str> = hl[0].split_whitespace().collect();
    let ow: Vec<&str> = ol[0].split_whitespace().collect();
    assert_eq!(hw.len(), ow.len(), "{h:?} / {o:?}");
    assert_eq!(hw[..4], ow[..4]);
    assert_eq!(hw[4], concat!("hipp-", env!("CARGO_PKG_VERSION")));
    assert!(hl[1].ends_with("-bit)") && ol[1].ends_with("-bit)"));
    for p in [".v", ".ve", ".vers"] {
        let h = run_in(&hipp_bin(), &temp_dir("dverp-h"), &[":memory:", p], "");
        assert_eq!(String::from_utf8_lossy(&h.stdout), h_text(&hl));
    }
}

fn h_text(lines: &[&str]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// A generated corpus over the new modes: random columns and rows of
/// every value kind, titles, separators and NULL texts.
#[test]
fn generated_new_modes_match_pin() {
    const VALS: &[&str] = &[
        "NULL",
        "0",
        "-1",
        "42",
        "9223372036854775807",
        "-9223372036854775808",
        "0.5",
        "1e100",
        "-0.0",
        "9e999",
        "''",
        "'hello world'",
        "'a,b'",
        "'tab'||char(9)||'x'",
        "'l1'||char(10)||'l2'",
        "'x'||char(13)",
        "'q''s'",
        "'d\"q'",
        "'ünï'",
        "'日本語'",
        "'😀'",
        "' lead'",
        "'trail '",
        "'\\'",
        "char(1)||'z'",
        "'x'||char(0)||'y'",
        "x''",
        "x'00'",
        "x'ff0a41'",
        "'<&>'",
        "'NULL'",
        "'12'",
    ];
    const NAMES: &[&str] = &["a", "\"c d\"", "日", "longer_name", "\"a\"\"b\"", "\"<t>\""];
    const SEPS: &[&str] = &[",", "XX", "' '", "\"\\t\" \"\\n\"", "\"\\x01\""];
    const NULLS: &[&str] = &["NIL", "''", "\"\\n\""];
    let mut rng = Rng(0x5eed_0065_0d35);
    for it in 0..160 {
        let nc = 1 + rng.below(3);
        let nr = rng.below(4);
        let cols: Vec<&str> = (0..nc).map(|_| *rng.pick(NAMES)).collect();
        let q = if nr == 0 {
            let items: Vec<String> = cols.iter().map(|c| format!("1 AS {c}")).collect();
            format!("SELECT {} WHERE 0", items.join(", "))
        } else {
            let mut cores = Vec::new();
            for i in 0..nr {
                let vals: Vec<&str> = (0..nc).map(|_| *rng.pick(VALS)).collect();
                if i == 0 {
                    let items: Vec<String> = vals
                        .iter()
                        .zip(&cols)
                        .map(|(v, c)| format!("{v} AS {c}"))
                        .collect();
                    cores.push(format!("SELECT {}", items.join(", ")));
                } else {
                    cores.push(format!("SELECT {}", vals.join(", ")));
                }
            }
            cores.join(" UNION ALL ")
        };
        let mut args: Vec<String> = vec![":memory:".into()];
        if rng.chance(60) {
            let h = *rng.pick(&["on", "off", "always"]);
            args.push(format!(".headers {h}"));
        }
        // (A mode before the new one: the settings it leaves.)
        if rng.chance(30) {
            args.push(format!(".mode {}", rng.pick(&ALL_MODES)));
        }
        args.push(format!(".mode {}", rng.pick(&NEW_MODES)));
        if rng.chance(30) {
            args.push(format!(".separator {}", rng.pick(SEPS)));
        }
        if rng.chance(30) {
            args.push(format!(".nullvalue {}", rng.pick(NULLS)));
        }
        if rng.chance(20) {
            let ws: Vec<String> = (0..1 + rng.below(nc))
                .map(|_| rng.pick(&[0, 1, 3, 8, -3]).to_string())
                .collect();
            args.push(format!(".width {}", ws.join(" ")));
        }
        args.push(q);
        args.push(".mode".into());
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        same(&format!("gen{it}"), &a);
    }
}
