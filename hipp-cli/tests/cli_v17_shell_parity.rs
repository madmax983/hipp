//! hipp-cli v0.17 parity, #65 (the rest of the shell): the dot-commands,
//! options and input the shell used to refuse or read its own way
//! (`.import`, `.backup`, `.restore`, `.clone`, `.connection`, `.open`'s
//! options, `.limit`, every `.mode` option, `.output`'s, `.testcase` and
//! `.check`, `.trace`, `.sha3sum`, `.selftest`, `.prompt`,
//! command prefixes, input that is not UTF-8, the command line's
//! options), compared byte for byte with the live pin's shell (SQLite
//! 3.54.1): stdout, stderr, the exit status and the files made. A test
//! runs all its cases and reports every one that differs.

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

/// The name every case's directory has, on both sides: messages show it.
const DIR: &str = "w";

/// A fresh directory for one run.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hipp-cli-v17pa-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    let dir = dir.join(DIR);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run_in(bin: &Path, dir: &Path, args: &[&str], input: &[u8]) -> Output {
    use std::io::Write;
    let mut child = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .env("XDG_CONFIG_HOME", dir)
        .env("NO_COLOR", "1")
        .env_remove("SQLITE_PS1")
        .env_remove("SQLITE_PS2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cli spawns");
    let _ = child.stdin.as_mut().expect("stdin").write_all(input);
    child.wait_with_output().expect("cli finishes")
}

/// The files of a run: names, sizes, and the bytes of those that are not
/// databases.
fn files(dir: &Path) -> Vec<(String, u64, String)> {
    let mut v: Vec<(String, u64, String)> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| {
            let e = e.expect("entry");
            let name = e.file_name().to_string_lossy().into_owned();
            let bytes = std::fs::read(e.path()).unwrap_or_default();
            let text = if name.ends_with(".db") {
                String::new()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            (name, bytes.len() as u64, text)
        })
        .collect();
    v.sort();
    v
}

/// The files every case starts with.
fn setup(dir: &Path) {
    for (name, text) in [
        ("a.csv", &b"a,b\n1,\"x \"\"q\"\" y\"\n2,z\n"[..]),
        ("dup.csv", b"x,X,,y\n1,2,3,4\n"),
        ("crlf.csv", b"a,b\r\n1,\"two\r\nlines\"\r\n3,\r\n"),
        ("odd.csv", b"1,2\n3\n4,5,6\n\"open"),
        ("bom.csv", b"\xef\xbb\xbfp,q\n1,2\n"),
        ("empty.csv", b""),
        ("a.tsv", b"1\t\"2\"\n3\t4\n"),
        ("esc.csv", b"a\\,b,c\n\"d\\\"e\",f\n"),
        ("us.txt", b"p\x1fq\x1er\x1fs\x1e"),
        ("one.sql", b"SELECT 1;\n.exit\nSELECT 2;\n"),
        ("bad.sql", b"SELECT 1;\nSELECT bad;\nSELECT 2;\n"),
        ("say.txt", b"SELECT 'from a .txt';\n"),
        (
            "notdb.db",
            b"this is not a database, but it is long enough to be read as one: \
            0123456789012345678901234567890123456789012345678901234567890123456789",
        ),
    ] {
        std::fs::write(dir.join(name), text).expect("setup");
    }
}

/// One case: its arguments and standard input.
type Case<'a> = (&'a [&'a str], &'a [u8]);

/// Run the cases on both shells and report each that differs.
fn same(tag: &str, cases: &[Case<'_>]) {
    let mut wrong = String::new();
    let mut count = 0;
    for (i, (args, input)) in cases.iter().enumerate() {
        let run = |bin: &Path, side: &str| {
            let dir = temp_dir(&format!("{tag}-{i}-{side}"));
            setup(&dir);
            let o = run_in(bin, &dir, args, input);
            let top = dir.parent().unwrap_or(&dir).to_string_lossy().into_owned();
            let text = |b: &[u8]| {
                String::from_utf8_lossy(b)
                    .replace(bin.to_string_lossy().as_ref(), "SHELL")
                    .replace(&top, "TOP")
            };
            let mut out = format!("status {:?}\n", o.status.code());
            for (name, b) in [("stdout", &o.stdout), ("stderr", &o.stderr)] {
                for l in text(b).lines() {
                    out.push_str(&format!("{name}| {l}\n"));
                }
                if !b.is_empty() && !b.ends_with(b"\n") {
                    out.push_str(&format!("{name} has no last newline\n"));
                }
            }
            for f in files(&dir) {
                out.push_str(&format!("file {f:?}\n"));
            }
            let _ = std::fs::remove_dir_all(&top);
            out
        };
        let (h, o) = (run(&hipp_bin(), "h"), run(&oracle(), "o"));
        if h != o {
            count += 1;
            wrong.push_str(&format!(
                "\n==== {tag} {i}: {args:?}\n{}\n",
                String::from_utf8_lossy(input)
            ));
            // The lines that differ, after what they share.
            let (h, o): (Vec<&str>, Vec<&str>) = (h.lines().collect(), o.lines().collect());
            let start = h.iter().zip(&o).take_while(|(a, b)| a == b).count();
            let end = h[start..]
                .iter()
                .rev()
                .zip(o[start..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            for (side, l) in [("hipp", &h), ("pin", &o)] {
                for l in l[start..l.len() - end].iter().take(40) {
                    let l: String = l.chars().take(400).collect();
                    wrong.push_str(&format!("  {side}: {l}\n"));
                }
            }
        }
    }
    assert!(
        count == 0,
        "{count} of {} cases differ from the pin:\n{wrong}",
        cases.len()
    );
}

/// Each script on standard input, over a database in memory.
fn same_scripts(tag: &str, scripts: &[&str]) {
    let cases: Vec<Case<'_>> = scripts
        .iter()
        .map(|s| (&[":memory:"][..], s.as_bytes()))
        .collect();
    same(tag, &cases);
}

/// `.timeout MS`: the number it reads, and the wait for a lock another
/// process holds.
#[test]
fn timeout_matches_the_pin() {
    let scripts: Vec<String> = [
        ".timeout 50",
        ".timeout",
        ".timeout abc",
        ".timeout 1 2",
        ".timeout -4",
        ".timeout 0x10",
        ".timeout 2147483647",
        ".timeout 4294967301",
        ".timeout 50\n.timeout",
        ".timeout 50\n.open other.db",
        "PRAGMA busy_timeout = 9;\n.timeout 8",
    ]
    .iter()
    .map(|s| format!("{s}\nPRAGMA busy_timeout;\n"))
    .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("timeout", &scripts);

    let dir = temp_dir("timeout-wait");
    let write = |ms: &str| {
        let text = format!(".timeout {ms}\nINSERT INTO t VALUES(1);\n");
        run_in(&hipp_bin(), &dir, &["w.db"], text.as_bytes())
    };
    run_in(&oracle(), &dir, &["w.db"], b"CREATE TABLE t(a);\n");
    let mut holder = Command::new(oracle())
        .current_dir(&dir)
        .arg("w.db")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("holder");
    {
        use std::io::{BufRead, BufReader, Write};
        let w = holder.stdin.as_mut().expect("stdin");
        w.write_all(b"BEGIN IMMEDIATE;\n.print held\n")
            .expect("lock");
        w.flush().expect("flush");
        let mut l = String::new();
        BufReader::new(holder.stdout.as_mut().expect("stdout"))
            .read_line(&mut l)
            .expect("held");
        assert_eq!(l, "held\n");
    }
    let o = write("0");
    assert!(String::from_utf8_lossy(&o.stderr).contains("database is locked"));
    let done = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(holder.stdin.take());
        holder.wait().expect("holder ends")
    });
    let o = write("30000");
    assert_eq!(String::from_utf8_lossy(&o.stderr), "");
    assert_eq!(o.status.code(), Some(0));
    done.join().expect("holder");
}

/// `.import`: CSV and separated text, a table made from the first row or
/// already there, rows of the wrong width, every option and message.
#[test]
fn import_matches_the_pin() {
    let shown = ".mode quote\nSELECT * FROM t;\n.schema\n";
    let after = |s: &str| format!("{s}\n{shown}");
    let scripts: Vec<String> = [
        ".import --csv a.csv t",
        ".import -csv a.csv t\n.import -csv -skip 1 a.csv t",
        ".mode csv\n.import a.csv t",
        ".import a.csv t",
        ".separator ,\n.import a.csv t",
        ".import -v --csv a.csv t",
        ".import -v -v --csv a.csv t",
        ".import --csv dup.csv t",
        ".import --csv crlf.csv t",
        "CREATE TABLE t(p, q);\n.import --csv odd.csv t",
        "CREATE TABLE t(p, q);\n.import -v --csv odd.csv t",
        "CREATE TABLE t(p UNIQUE, q);\nINSERT INTO t VALUES('1','kept');\n.import --csv odd.csv t",
        "CREATE TABLE t(p UNIQUE, q);\nINSERT INTO t VALUES('1','kept');\n.bail on\n.import --csv odd.csv t",
        "CREATE TABLE t(p INTEGER PRIMARY KEY, q REAL, r TEXT, s);\n.import --csv odd.csv t",
        "CREATE TABLE t(p, q, r AS (p||q), s);\n.import --csv a.csv t",
        ".import --csv bom.csv t",
        ".import --csv empty.csv t",
        ".mode tabs\n.import a.tsv t",
        ".mode ascii\n.import us.txt t",
        ".import --ascii us.txt t",
        ".import --ascii --colsep , --rowsep \"\\n\" a.csv t",
        ".import --csv --esc \\ esc.csv t",
        ".import --csv --qesc \\ esc.csv t",
        ".import --csv --esc \\ --qesc \\ esc.csv t",
        ".import --csv --schema temp a.csv t",
        ".import --csv nofile.csv t",
        ".import",
        ".import a.csv",
        ".import a.csv t x",
        ".import --zork a.csv t",
        ".import --csv --skip",
        ".import --colsep é a.csv t",
        ".import --csv \"|cat a.csv\" t",
        ".import --csv <<END t\n1,2\n\"3\n4\",5\nEND",
        ".import --csv <<END t\n1,2\n",
        "CREATE TABLE t(x CHECK(x>1), y);\n.import --csv <<X t\n1,2\n2,3\nX",
        "BEGIN;\n.import --csv a.csv t\nROLLBACK",
        ".imp --csv a.csv t",
    ]
    .iter()
    .map(|s| after(s))
    .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("import", &scripts);
}

/// `.backup`, `.save`, `.restore`, `.clone`, `.open` and its options,
/// `.connection`, `.databases`.
#[test]
fn files_match_the_pin() {
    const MAKE: &str = "CREATE TABLE t(a PRIMARY KEY, b);\nINSERT INTO t VALUES(1,'x'),(2,x'00ff'),\
        (3,1.5);\nCREATE INDEX ti ON t(b);\nCREATE VIEW v AS SELECT a FROM t;\n";
    let cases: Vec<String> = [
        ".backup b.db\n.open b.db\n.dump",
        ".save b.db\n.open b.db\n.tables",
        ".backup main b.db\n.open b.db\n.tables",
        ".backup --async b.db\n.open b.db\n.tables",
        ".backup nope b.db",
        ".backup",
        ".backup a b c",
        ".backup --zork b.db",
        ".backup /nodir/b.db",
        ".backup b.db\nDELETE FROM t;\n.restore b.db\nSELECT count(*) FROM t;",
        ".backup b.db\nDELETE FROM t;\n.restore main b.db\nSELECT count(*) FROM t;",
        ".restore",
        ".restore a b c",
        ".restore /nodir/x.db",
        ".restore notdb.db\n.tables",
        ".clone c.db\n.open c.db\n.dump",
        ".clone",
        ".clone a.csv",
        ".open new.db\n.tables\nCREATE TABLE n(a);\n.databases\n.open new.db\n.tables",
        ".open new.db\nCREATE TABLE n(a);\n.open --new new.db\n.tables",
        ".open new.db\nCREATE TABLE n(a);\n.open --readonly new.db\n.tables\nINSERT INTO n VALUES(1);\n\
         .databases\nCREATE TEMP TABLE x(a);\nINSERT INTO x VALUES(5);\nSELECT * FROM x;",
        ".open --readonly nofile.db\n.tables",
        ".open --ifexists nofile.db\n.tables",
        ".open --ifexists new.db\n.databases",
        ".open --nofollow new.db\nCREATE TABLE n(a);\n.tables",
        ".open --deserialize a.csv\nSELECT 1;",
        ".open --zork x.db",
        ".open x.db y",
        ".open /nodir/x.db\n.tables\nSELECT 5;",
        ".open .\n.tables",
        ".open notdb.db\nSELECT * FROM t;\n.tables",
        ".open",
        ".open :memory:\n.tables",
        ".open --hexdb\n| size 4096 pagesize 4096 filename x\n| end x\n.databases",
        ".open --hexdb\nnot a dump\n| end x\nSELECT 1;",
        ".connection\n.connection 1\n.tables\nCREATE TABLE z(q);\n.tables\n.connection\n.connection 0\n\
         .tables\n.connection close 0\n.connection close 1\n.connection",
        ".connection 9\n.connection x\n.connection close\n.connection close 7\n.connection 1 2 3",
        ".conn 2\n.open new.db\n.conn\n.conn 0\n.conn",
        ".databases\nBEGIN;\n.databases\nINSERT INTO t VALUES(9,9);\n.databases\nROLLBACK;\n.databases",
        "ATTACH 'aux.db' AS aux;\nCREATE TABLE aux.q(a);\n.databases\n.tables\n.backup aux b.db\n\
         .open b.db\n.tables",
    ]
    .iter()
    .map(|s| format!("{MAKE}{s}\n"))
    .collect();
    let cases: Vec<&str> = cases.iter().map(String::as_str).collect();
    same_scripts("files", &cases);
}

const ROWS: &str = "CREATE TABLE t(a, b, \"long title\");\nINSERT INTO t VALUES(1, 'one', NULL),\
    (-2.5, 'two words here', x'0a1b'),(3, 'a\tb'||char(10)||'c', 'it''s'),\
    (NULL, 'ünï <b>&\"q\"', 1e20);\n";

/// Every `.mode` option and message, `.width`, `.separator`,
/// `.headers`, `.nullvalue`, `.show`.
#[test]
fn mode_options_match_the_pin() {
    let mut scripts: Vec<String> = Vec::new();
    for o in [
        "--wrap 5",
        "--wrap 5 --wordwrap on",
        "--ww --wrap 8",
        "--align LRC",
        "--align rl",
        "--align xq",
        "--border off",
        "--border on",
        "--blob-quote hex",
        "--blob-quote sql",
        "--blob-quote size",
        "--blob-quote tcl",
        "--blob-quote json",
        "--blob-quote text",
        "--blob-quote zork",
        "--quote",
        "--quote on",
        "--quote sql",
        "--quote relaxed",
        "--quote csv",
        "--quote html",
        "--quote tcl",
        "--quote json",
        "--quote off",
        "--quote zork",
        "--title off",
        "--title on",
        "--title always",
        "--title sql",
        "--title csv",
        "--title json",
        "--title zork",
        "--titlelimit 4",
        "--charlimit 4",
        "--linelimit 1",
        "--limits on",
        "--limits off",
        "--limits 1,5",
        "--limits 1,5,4",
        "--limits zork",
        "--null NIL",
        "--null \"\"",
        "--colsep X",
        "--rowsep \"Y\\n\"",
        "--escape off",
        "--escape symbol",
        "--escape ascii",
        "--escape auto",
        "--escape zork",
        "--fpfmt %.3f",
        "--fpfmt %d",
        "--ifmt %05d",
        "--ifmt %s",
        "--rowcount on",
        "--screenwidth 20",
        "--sw 12",
        "--sw auto",
        "--widths 3,-6,4",
        "--widths \"3 6\"",
        "--multiinsert 200",
        "--tablename tt",
        "--textjsonb on",
        "--once",
        "--reset",
        "-v",
        "--list",
        "--zork",
        "--wrap",
        "--align",
    ] {
        for m in ["list", "box", "column", "insert"] {
            scripts.push(format!(
                "{ROWS}.mode {m} {o}\nSELECT * FROM t;\n.mode\nSELECT a FROM t WHERE 0;\n.show\n"
            ));
        }
    }
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("modes", &scripts);
}

/// The modes themselves with a tag, batch and tty, a mode for one
/// statement, and every other way `.mode` is written.
#[test]
fn mode_names_match_the_pin() {
    let scripts: Vec<String> = [
        ".mode split\nSELECT b FROM t;\nSELECT a, b FROM t;",
        ".mode tty\nSELECT * FROM t;\n.mode -v",
        ".mode batch\nSELECT * FROM t;\n.mode -v",
        ".mode box --tag mine\n.mode list\n.mode mine\nSELECT a FROM t;\n.mode --list",
        ".mode box --null N --tag mine\n.mode mine --tag two\n.mode two\nSELECT * FROM t;\n.mode",
        ".mode --tag box",
        ".mode --tag",
        ".mode --once box\nSELECT 1;\nSELECT 2;\n.mode",
        ".mode --once --null X\nSELECT NULL;\nSELECT NULL;",
        ".mode zork",
        ".mode list box",
        ".mode insert\nSELECT * FROM t;",
        ".mode insert \"a b\"\nSELECT * FROM t;",
        ".mode insert select\n.headers on\nSELECT * FROM t;",
        ".mode insert --multiinsert 60 tt\nSELECT * FROM t;\nSELECT a FROM t;",
        ".mode qbox\n.headers off\nSELECT * FROM t;",
        ".mode psql\nSELECT * FROM t;\nSELECT 1 WHERE 0;",
        ".mode line --linelimit 1 --charlimit 6\nSELECT * FROM t;",
        ".mode markdown --align CR\nSELECT * FROM t;",
        ".mode table --border off\nSELECT * FROM t;",
        ".mode json --null X\nSELECT * FROM t;",
        ".mode column\n.width 4 -8\nSELECT * FROM t;\n.width\n.show",
        ".mode column\n.width x 5\nSELECT * FROM t;",
        ".explain\n.explain off\nSELECT a FROM t;\n.explain on\n\
         EXPLAIN QUERY PLAN SELECT * FROM t;\n.explain auto\n.show",
        ".head on\n.nullv N\n.sep : ;\nSELECT * FROM t;\n.sh",
    ]
    .iter()
    .map(|s| format!("{ROWS}{s}\n"))
    .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("names", &scripts);
}

/// `.output` and `.once`: files, pipes, memory, their options.
#[test]
fn output_matches_the_pin() {
    let scripts: Vec<&str> = vec![
        ".output o.txt\nSELECT 1;\n.output\nSELECT 2;\n",
        ".once o.txt\nSELECT 1;\nSELECT 2;\n",
        ".once o.txt\n.print hi\n.print there\n",
        ".output --bom o.txt\nSELECT 1;\n",
        ".once --bom o.txt\nSELECT 1;\n",
        ".output \"|cat\"\nSELECT 1;\n.output\nSELECT 2;\n",
        ".once |cat -n\nSELECT 1;\nSELECT 2;\n",
        ".output off\nSELECT 1;\n.output\nSELECT 2;\n",
        ".output memory\nSELECT 1;\n.output --show\nSELECT 2;\n.output\nSELECT 3;\n",
        ".output memory\nSELECT 1;\n.output --show --keep\nSELECT 2;\n.output --show\nSELECT 3;\n",
        ".output --keep\n.output --zork\n.output a b\n.output /nodir/x\nSELECT 1;\n",
        ".output stdout\nSELECT 1;\n.output stderr\nSELECT 2;\n.show\n",
        ".output --error-prefix E:\n.output --zork\n.bogus\n.mode zork\nSELECT bad;\n\
         .output --error-prefix \"\"\n.mode zork\n",
        ".output --error-prefix\n.once --error-prefix x o.txt\nSELECT 1;\n",
        ".once\n.once a b\n.once --show\n.once --keep x\nSELECT 1;\n",
        ".out o.txt\nSELECT bad;\nSELECT 1;\n.show\n",
    ];
    same_scripts("output", &scripts);
}

/// `.testcase` and `.check`.
#[test]
fn testcases_match_the_pin() {
    same_scripts(
        "testcase",
        &[
            ".testcase one\nSELECT 1,2;\n.check 1|2\n",
            ".testcase one\nSELECT 1,2;\n.check 1|3\n.testcase two\nSELECT 5;\n.check 5\n",
            ".testcase\nSELECT 'abc';\n.check --glob a*c\n",
            ".testcase\nSELECT 'abc';\n.check --glob b*\n",
            ".testcase\nSELECT 'abc';\n.check --notglob b*\n",
            ".testcase\nSELECT 'abc';\n.check --exact \"abc\\n\"\n",
            ".testcase\nSELECT 'abc';\n.check --exact abc\n",
            ".testcase\nSELECT 'a b'; SELECT 3;\n.check <<END\na b\n3\nEND\n",
            ".testcase\nSELECT 'a b'; SELECT 3;\n.check --exact <<END\na b\n3\nEND\n",
            ".testcase\nSELECT 'a b'; SELECT 3;\n.check <<END\na b\n4\nEND\nSELECT 'on';\n",
            ".testcase\nSELECT 1;\n.check --keep 1\nSELECT 2;\n.check 2\n",
            ".testcase\nSELECT 1;\n.check --show 1\n",
            ".testcase bad\nSELECT bad;\n.check --glob *no?such*\n",
            ".testcase x\n.mode zork\n.check --glob *unknown*\n",
            ".check 1\n.check\n.testcase a b\n.testcase --zork a\n",
            ".testcase a\n.check --zork\n.check --glob\n.check 1 2\n",
            ".testcase n\nSELECT 12, 'x-7';\n.check --glob #|x*\n",
            ".testcase --error-prefix P: a\n.mode zork\n.check x\n",
        ],
    );
}

/// `.trace`, `.sha3sum`, `.selftest`, `.prompt --show`,
/// `.limit`, `.parameter` and the names hipp binds unasked.
#[test]
fn tools_match_the_pin() {
    const MAKE: &str = "CREATE TABLE t(a, b);\nINSERT INTO t VALUES(1,'x'),(2.5,x'00ff'),(NULL,'é');\n\
        CREATE TABLE \"u v\"(c INTEGER PRIMARY KEY AUTOINCREMENT);\nINSERT INTO \"u v\" VALUES(7);\n";
    let scripts: Vec<String> = [
        ".trace stdout\nSELECT 1, :a;\nSELECT 2; SELECT 3;",
        ".parameter set :a 'x''y'\n.trace --expanded stdout\nSELECT 1, :a, ?;\nSELECT a FROM t;",
        ".trace --row stdout\nSELECT a FROM t;",
        ".trace --stmt --row f.txt\nSELECT a FROM t;\n.trace off\nSELECT 1;",
        ".trace --close stdout\nSELECT 1;",
        ".trace --plain stderr\nSELECT 1;\n.trace\nSELECT 2;",
        ".trace --zork",
        ".trace /nodir/x\nSELECT 1;",
        ".sha3sum",
        ".sha3sum --schema",
        ".sha3sum --sha3-256\n.sha3sum --sha3-384\n.sha3sum --sha3-512",
        ".sha3sum t\n.sha3sum %\n.sha3sum sqlite%\n.sha3sum nope",
        ".sha3sum --debug\n.sha3sum --debug --schema --sha3-256 t",
        ".sha3sum --zork",
        ".sha3sum a b",
        "ANALYZE;\n.sha3sum --schema",
        ".selftest",
        ".selftest --init\n.selftest\nSELECT tno, op, cmd, ans FROM selftest;",
        ".selftest -v",
        ".selftest --zork",
        "CREATE TABLE selftest(tno INTEGER PRIMARY KEY, op, cmd, ans);\nINSERT INTO selftest VALUES\
         (1,'memo','hi',''),(2,'run','SELECT 1','1'),(3,'run','SELECT 2, 3','2'),\
         (4,'run','SELECT nope','x'),(5,'zork','','');\n.selftest\n.selftest -v",
        ".prompt --show\n.prompt \"a> \" \"b> \"\n.prompt --show\n.prompt --reset --show",
        ".prompt foo\n.prompt --zork\n.prompt \"a\" \"b\" \"c\"",
        ".limit expr_depth 5\nSELECT 1+1+1+1+1+1+1;\n.limit expr\n.limit expr_depth 99999\n.limit expr",
        ".limit worker 100\n.limit worker\n.limit\n.limit zork\n.limit s\n.limit a b c",
        ".limits trigger_depth 3\n.limits trigger_d\n.limits expr_depth -1\n.limits expr_depth",
        ".parameter init\n.parameter list\n.parameter set @a 5\n.parameter set $b 'text'\n\
         .parameter set :c 1+1\n.parameter list\nSELECT @a, $b, :c;\n.parameter unset $b\n\
         .parameter list\n.parameter clear\n.parameter list\n.parameter\n.parameter zork",
        "SELECT $int_12, $int_-3, $int_4x, $text_abc, @inf, @INF, @nan, typeof($TIMER), $zork;",
        ".indexes --sys\n.indexes --all\n.indexes --expr\n.indexes u\n.indexes --all u --sys",
        ".indexes --debug\n.indexes --debug --expr --sys x'y",
        ".schema --debug\n.schema --debug --nosys --indent t*\n.schema --debug main.t",
        "CREATE INDEX tx ON t(a+1);\nCREATE INDEX ta ON t(a);\n.indexes --expr\n.indexes t",
    ]
    .iter()
    .map(|s| format!("{MAKE}{s}\n"))
    .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("tools", &scripts);
}

/// Every other dot-command's arguments and messages, and the prefixes
/// that name one.
#[test]
fn small_commands_match_the_pin() {
    same_scripts(
        "small",
        &[
            ".cd /nodir\n.cd\n.cd a b\n.cd /\n.shell pwd\n",
            ".shell echo hi 'a b'\n.system exit 3\n.shell\n.sy echo x\n",
            ".crlf\n.crlf on\n.crnl off\n.binary on\n",
            ".log off\n.log\n.timeout 5\n.timeout\n.scanstats on\n.scanstats est\n.scanstats\n",
            ".breakpoint\n.selecttrace\n.wheretrace\n.treetrace\nSELECT 1;\n",
            ".bail\n.echo\n.changes\n.eqp\n.timer\n.headers\n.nullvalue\n.separator\n.read\n.show x\n",
            ".recover\n.dbinfo\n.archive\n.session\n.iotrace\n.unmodule x\n.zork\n.c\n",
            ".stats off\n.stats zork\n.nonce\n",
            ".nonce x\nSELECT 1;\n",
            ".pri a\n.par list\n.ti off\n.tim 1\n.lim\n.limi expr\n.ind\n.i\n.s\n.sc\n.se : ;\n.ex 0\n",
            ".tables %x\n.ta\n.sel\n.o\n.on\n.op\n.di\n.d\n.da\n.db\n.q\n",
            ".read one.sql\nSELECT 3;\n.read bad.sql\nSELECT 4;\n.read nofile\n.read \"|echo 'SELECT 7;'\"\n",
            ".bail on\n.read bad.sql\nSELECT 4;\n",
            ".exit\nSELECT 1;\n",
            ".exit 7\nSELECT 1;\n",
        ],
    );
}

/// Input that is not UTF-8, holds NUL bytes or CR LF line ends.
#[test]
fn raw_input_matches_the_pin() {
    let one: &[&str] = &[":memory:"];
    same(
        "raw",
        &[
            (
                one,
                b"SELECT hex('\xff\xfe'), length('a\xffb'), typeof('\xe9');\n",
            ),
            (
                one,
                b"CREATE TABLE t(a TEXT, b);\nINSERT INTO t VALUES('\xe9''\xff', '\x80');\n\
                  SELECT hex(a), hex(b), typeof(b) FROM t;\nSELECT a FROM t;\n\
                  SELECT count(*) FROM t WHERE a = '\xe9''\xff';\n",
            ),
            (one, b"SELECT 1; -- caf\xe9\n/* \xff */ SELECT 2;\n"),
            (one, b".print caf\xe9 \xff\n.nullvalue \xff\nSELECT NULL;\n"),
            (one, b".mode box\nSELECT '\xff' AS a;\n.print \"\\xff\"\n"),
            (one, b"SELECT 1;\r\n.print x\r\nSELECT\r\n 2;\r\n"),
            (one, b"SELECT 1;\0junk\nSELECT 2;\n"),
            (one, b".print a\0b\nSELECT 3;\n"),
        ],
    );
}

/// The command line's options, scripts named on it, and the start-up
/// file.
#[test]
fn command_line_matches_the_pin() {
    let none: &[u8] = b"";
    let args: &[&[&str]] = &[
        &["-readonly", "nofile.db", "SELECT 1"],
        &["-ifexists", "nofile.db", "SELECT 1"],
        &["-nofollow", "nofile.db", "SELECT 1"],
        &[
            "x.db",
            "CREATE TABLE t(a)",
            ".open --readonly x.db",
            "INSERT INTO t VALUES(1)",
        ],
        &["-deserialize", "notdb.db", "SELECT 1"],
        &[".", "SELECT 1"],
        &["-test-argv", "a", "b"],
        &["-screenwidth", "1"],
        &[
            "-screenwidth",
            "20",
            "-box",
            ":memory:",
            "SELECT 'some rather long text here' AS a",
        ],
        &["-escape", "zork"],
        &["-escape", "symbol", ":memory:", "SELECT char(1)"],
        &["-zork"],
        &["x.db", "-separator"],
        &["-cmd"],
        &["-heap", "1000", "-mmap", "0", ":memory:", "SELECT 1"],
        &["-pagecache", "0", "0", ":memory:", "SELECT 1"],
        &["-lookaside", "0", "0", ":memory:", "SELECT 1"],
        &["-threadsafe", "0", "-list", ":memory:", "SELECT 1"],
        &[
            "-utf8",
            "-no-utf8",
            "-no-rowid-in-view",
            "-unsafe-testing",
            ":memory:",
            "SELECT 1",
        ],
        &["-maxsize", "100", ":memory:", "SELECT 1"],
        &["-eqp", ":memory:", "SELECT 1"],
        &["-backslash", ":memory:", "SELECT 'a\\nb'"],
        &[":memory:", "one.sql", "SELECT 3"],
        &[":memory:", "bad.sql", "SELECT 3"],
        &["one.sql"],
        &["say.txt", "SELECT 5"],
        &["-echo", ":memory:", "say.txt", ".print x", "SELECT 5"],
        &["-init", "one.sql", ":memory:", "SELECT 4"],
        &["-init", "nofile", ":memory:", "SELECT 4"],
        &["-init", "bad.sql", ":memory:", "SELECT 4"],
        &["-bail", "-init", "bad.sql", ":memory:", "SELECT 4"],
        &["-bail", "-init", "nofile", ":memory:", "SELECT 4"],
        &[
            "-cmd",
            ".mode box",
            "-cmd",
            "SELECT bad",
            ":memory:",
            "SELECT 1 AS a",
        ],
        &["-cmd", "SELECT bad", ":memory:", "say.txt"],
        &["-bail", "-cmd", "SELECT 7", ":memory:", "SELECT 1"],
        &["-bail", "-cmd", ".mode zork", ":memory:", "SELECT 1"],
        &["-cmd", ".mode zork", ":memory:", "SELECT 1"],
        &["-cmd", ".quit", ":memory:", "SELECT 1"],
        &["-cmd", ".once o.txt", ":memory:", "SELECT 1", "SELECT 2"],
        &[
            "-csv",
            "-header",
            ":memory:",
            "SELECT 1 a, 'x,y' b",
            "SELECT 1 a WHERE 0",
        ],
        &[
            "-header",
            "-list",
            ":memory:",
            "SELECT 1 a",
            ".headers on",
            "SELECT 1 a WHERE 0",
        ],
        &[":memory:", ".mode --once box", "SELECT 1", "SELECT 2"],
        &[":memory:", ".once o.txt", "SELECT 1", "SELECT 2"],
        &[":memory:", ".mode zork", "SELECT 2"],
        &[":memory:", ".read nofile", "SELECT 2"],
        &[":memory:", ".testcase a", "SELECT 1", ".check 2"],
        &[":memory:", ".testcase a", "SELECT 1", ".check 1"],
        &[":memory:", "--", "-list", "SELECT 2"],
        &["--", "x.db", "SELECT 2"],
        &["file:x.db?mode=ro", "SELECT 1"],
        &["file:x.db?mode=memory", "CREATE TABLE t(a)", ".tables"],
        &["file:x%2edb", "CREATE TABLE t(a)", ".tables"],
        &["file:x.db?mode=zork", "SELECT 1"],
        &["", "CREATE TABLE t(a)", ".tables", ".databases"],
    ];
    let mut cases: Vec<Case<'_>> = args.iter().map(|a| (*a, none)).collect();
    cases.push((&["-batch"], b"SELECT 1;\nSELECT\n2;\n"));
    cases.push((&["-bail"], b"SELECT bad;\nSELECT 2;\n"));
    cases.push((&["-init", "say.txt"], b".show\n"));
    same("args", &cases);
}

/// The start-up file is read before the options, `-noinit` skips it.
#[test]
fn the_start_up_file_is_read() {
    let go = |bin: &Path, side: &str, args: &[&str]| {
        let dir = temp_dir(&format!("rc-{side}"));
        std::fs::create_dir_all(dir.join("sqlite3")).expect("config dir");
        std::fs::write(
            dir.join("sqlite3/sqliterc"),
            ".mode box\nSELECT 'started';\n.nullvalue N\n",
        )
        .expect("config");
        let o = run_in(bin, &dir, args, b"SELECT NULL AS a;\n");
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    for args in [&[][..], &["-list"], &["-noinit"], &["-batch", "-csv"]] {
        assert_eq!(
            go(&hipp_bin(), "h", args),
            go(&oracle(), "o", args),
            "{args:?}"
        );
    }
}

/// An interactive session's prompts, with ones set by the user: the
/// banner and the default prompts name the program.
#[test]
fn prompts_match_the_pin() {
    let input = b".prompt \"/f/xT/;/:N/;> \" \"/B/C> \"\nSELECT\n (1,\n '2')\n = 3;\nBEGIN;\nSELECT 1;\n\
        CREATE TABLE t(a);\nCOMMIT;\n.prompt \"/F//101/x!/:?/;/m[m]/;/q \"\nSELECT 2;\nCREATE TRIGGER x\n\
        AFTER INSERT ON t BEGIN\nSELECT 1;\nEND;\n.quit\n";
    for file in [":memory:", "p.db"] {
        let go = |bin: &Path, side: &str| {
            let dir = temp_dir(&format!("prompt-{side}"));
            let o = run_in(bin, &dir, &["-interactive", file], input);
            let top = dir.to_string_lossy().into_owned();
            let out = String::from_utf8_lossy(&o.stdout).replace(&top, "DIR");
            // What follows the first line typed.
            let from = out.find("-> ").map_or(0, |i| i + 3);
            (o.status.code(), out[from..].to_string())
        };
        assert_eq!(go(&hipp_bin(), "h"), go(&oracle(), "o"), "{file}");
    }
}

/// `.schema`, `.fullschema`, `.tables`, `.indexes` and `.dump` follow the
/// mode in effect where the pin's do: its escapes, limits, row count,
/// headers and multi-row INSERTs.
#[test]
fn listings_follow_the_mode() {
    let tables = "CREATE TABLE \"a\u{1f}b\nc\"(x, y);\nCREATE INDEX \"i\u{1f}\" ON \"a\u{1f}b\nc\"(x);\n\
        INSERT INTO \"a\u{1f}b\nc\" VALUES(1, 2.5), (NULL, 'q'||char(1)||'r');\n\
        CREATE TABLE a_longer_name(a);\nCREATE VIEW v AS SELECT 1 AS x;\n\
        CREATE VIRTUAL TABLE f USING fts5(a);\nCREATE TEMP TABLE tt(z);\n\
        ATTACH ':memory:' AS aux;\nCREATE TABLE aux.t(a);\n";
    let lists = ".schema\n.schema --indent v\n.fullschema\n.tables\n.tables a%\n.indexes\n.dump\n\
        .dump --preserve-rowids a%\n";
    let scripts: Vec<String> = [
        "",
        ".mode box --escape symbol",
        ".mode list --escape off",
        ".mode --charlimit 5",
        ".mode --linelimit 1",
        ".mode line --rowcount on",
        ".mode psql",
        ".mode --align R",
        ".mode tty --border off",
        ".headers on",
        ".headers always",
        ".mode --multiinsert 200 --null X",
        ".mode --sw 30",
        ".mode insert t2",
    ]
    .iter()
    .map(|m| format!("{tables}{m}\n{lists}"))
    .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    same_scripts("lists", &scripts);
}

/// A database in memory and a file attach each other, and `ATTACH` reads
/// URIs.
#[test]
fn attach_matches_the_pin() {
    let args: &[&[&str]] = &[
        &[
            ":memory:",
            "ATTACH 'aux.db' AS aux; CREATE TABLE aux.q(a); INSERT INTO aux.q VALUES(5)",
            "ATTACH ':memory:' AS m; CREATE TABLE m.z(b); ATTACH '' AS t; CREATE TABLE t.zz(b)",
            ".databases",
            "SELECT * FROM q",
            ".backup aux b.db",
            ".open b.db",
            "SELECT * FROM q",
        ],
        &[
            "x.db",
            "CREATE TABLE q(a)",
            "ATTACH ':memory:' AS m; CREATE TABLE m.y(a); INSERT INTO m.y VALUES(6)",
            "SELECT * FROM m.y",
            "PRAGMA m.journal_mode",
        ],
        &[
            ":memory:",
            "ATTACH 'x.db' AS x; CREATE TABLE x.q(a); DETACH x",
            "ATTACH 'file:x.db?mode=ro' AS r",
            ".databases",
            "INSERT INTO r.q VALUES(1)",
        ],
        &[":memory:", "ATTACH 'file:no.db?mode=rw' AS n"],
        &[":memory:", "ATTACH '/nodir/x' AS n"],
        &["-readonly", ":memory:", "ATTACH 'no.db' AS n"],
        &[
            "-readonly",
            ":memory:",
            "CREATE TEMP TABLE z(a)",
            ".databases",
            "CREATE TABLE t(a)",
        ],
        &[
            "-readonly",
            "",
            "SELECT 1",
            ".databases",
            "CREATE TABLE t(a)",
        ],
        &["-readonly", "x.db", "SELECT 1"],
        &[
            ":memory:",
            ".open --readonly :memory:",
            "ATTACH '' AS m; ATTACH ':memory:' AS n",
            ".databases",
            "CREATE TABLE m.t(a)",
        ],
    ];
    let cases: Vec<Case<'_>> = args.iter().map(|a| (*a, &b""[..])).collect();
    same("attach", &cases);
}

/// `.dbtotxt` works in hipp (the pinned build has no `sqlite_dbpage` for
/// it), and `.open --hexdb` reads what it writes.
#[test]
fn a_hex_dump_reads_back() {
    let dir = temp_dir("hex");
    let dump = run_in(
        &hipp_bin(),
        &dir,
        &[
            ":memory:",
            "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, x'00ff'), ('two', NULL)",
            ".dbtotxt",
        ],
        b"",
    );
    assert!(dump.status.success());
    std::fs::write(dir.join("dump.txt"), &dump.stdout).expect("write");
    let o = run_in(
        &hipp_bin(),
        &dir,
        &[],
        b".open --hexdb dump.txt\n.mode quote\nSELECT * FROM t;\nPRAGMA integrity_check;\n",
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "1,x'00ff'\n'two',NULL\n'ok'\n"
    );
}

/// What hipp refuses it refuses by name, in one line, and goes on.
#[test]
fn refusals_are_named() {
    for c in [
        ".auth on",
        ".dbconfig",
        ".diskused",
        ".eqp full",
        ".eqp trigger",
        ".expert",
        ".filectrl",
        ".imposter a b",
        ".intck",
        ".lint fkey-indexes",
        ".load x",
        ".log stderr",
        ".progress 5",
        ".stats",
        ".stats on",
        ".testctrl",
        ".vfsinfo",
        ".vfslist",
        ".vfsname",
        ".open --append x.db",
        ".backup --append x.db",
        ".limit length 5",
    ] {
        let dir = temp_dir("refused");
        let o = run_in(
            &hipp_bin(),
            &dir,
            &[],
            format!("{c}\nSELECT 'on';\n").as_bytes(),
        );
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(err.lines().count(), 1, "{c}: {err}");
        assert!(
            err.contains("not supported by hipp") || err.contains("cannot be changed in hipp"),
            "{c}: {err}"
        );
        assert_eq!(o.stdout, b"on\n", "{c}");
        assert_eq!(o.status.code(), Some(1), "{c}");
        assert!(files(&dir).is_empty(), "{c}");
    }
    for o in [
        "-append",
        "-safe",
        "-memtrace",
        "-vfstrace",
        "-stats",
        "-eqpfull",
    ] {
        let dir = temp_dir("refused");
        let r = run_in(&hipp_bin(), &dir, &[o, "x.db", "SELECT 1"], b"");
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.contains("option not supported by hipp"), "{o}: {err}");
        assert_eq!(r.status.code(), Some(1), "{o}");
        assert!(files(&dir).is_empty(), "{o}");
    }
}

/// SQL whose bytes hipp cannot keep is refused, not changed.
#[test]
fn text_that_cannot_be_kept_is_refused() {
    let dir = temp_dir("bytes");
    let o = run_in(
        &hipp_bin(),
        &dir,
        &[],
        b"CREATE TABLE t(a DEFAULT '\xff');\nSELECT 1 AS \"\xff\";\nSELECT count(*) FROM sqlite_schema;\n",
    );
    assert_eq!(o.stdout, b"0\n");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(err.matches("not UTF-8").count(), 2, "{err}");
}
