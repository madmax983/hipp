//! v0.17 FTS3 / FTS4 full-text search (leaf `fts4`, issue #62),
//! differentially vs the pinned oracle (SQLite 3.54.1,
//! `SQLITE_ENABLE_FTS4`):
//!
//! - CREATE VIRTUAL TABLE ... USING fts3(...) / fts4(...): columns,
//!   tokenize= (simple, porter, unicode61), prefix=, order=,
//!   matchinfo=, notindexed=, languageid=, content=, compress= /
//!   uncompress=; the shadow tables with the pin's text; the
//!   constructor's error messages; RENAME, DROP, VACUUM.
//! - The index byte for byte (%_segdir, %_segments, %_docsize,
//!   %_stat) after inserts, updates, deletes, savepoints, rollbacks
//!   and the special commands (optimize, rebuild, integrity-check,
//!   merge=, automerge=, flush).
//! - Queries: the enhanced syntax, NEAR, column filters, prefixes,
//!   docid ranges and order, language ids, OR of searches, joins;
//!   snippet(), offsets(), matchinfo(), optimize().
//! - fts4aux and fts3tokenize.
//! - Generated workloads compare every answer and the shadow tables,
//!   alone and with the file moving between the engines mid-way.

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use std::path::Path;

// ---------------- The harness ----------------

/// One row as the pin's shell prints it in list mode.
fn render(q: &hipp::Statement<'_, FileStorage>) -> String {
    let mut line = String::new();
    for i in 0..q.column_count() {
        if i > 0 {
            line.push('|');
        }
        match q.column_value(i) {
            Some(hipp::Value::Null) | None => {}
            Some(hipp::Value::Integer(v)) => line.push_str(&v.to_string()),
            Some(hipp::Value::Real(f)) => {
                let mut out = hipp::arena::AVec::new();
                hipp::record::render_real(f, &mut out);
                line.push_str(&String::from_utf8_lossy(out.as_slice()));
            }
            Some(hipp::Value::Text(b) | hipp::Value::Blob(b)) => {
                line.push_str(&String::from_utf8_lossy(b));
            }
        }
    }
    line
}

/// What a run printed: rows, and each failure as its statement's
/// number and message.
#[derive(Debug, Default, PartialEq, Eq)]
struct Output {
    lines: Vec<String>,
    errors: Vec<(usize, String)>,
}

/// hipp on `path`: every statement, continuing past errors as the
/// shell does without `-bail`.
fn hipp_run(path: &Path, stmts: &[String]) -> Output {
    block_on(async {
        let storage = FileStorage::open(path).expect("fs open");
        let mut db = Connection::open(storage, Config::default())
            .await
            .expect("open");
        let mut out = Output::default();
        for (i, stmt) in stmts.iter().enumerate() {
            let failed = match db.prepare(stmt).await {
                Err(_) => true,
                Ok(mut q) => loop {
                    match q.step().await {
                        Ok(Step::Row) => {
                            out.lines.extend(render(&q).split('\n').map(str::to_string));
                        }
                        Ok(Step::Done) => break false,
                        Err(_) => break true,
                    }
                },
            };
            if failed {
                out.errors.push((i, db.error_message()));
            }
        }
        out
    })
}

/// The pin's shell on `path`, a statement a line.
fn pin_run(path: &Path, stmts: &[String]) -> Output {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(common::oracle())
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("oracle runs");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut script = String::from("PRAGMA trusted_schema=1;\n");
    for s in stmts {
        script.push_str(s);
        script.push_str(";\n");
    }
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let out = child.wait_with_output().expect("oracle ends");
    writer.join().expect("writer").expect("stdin written");
    let errors = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("rror near line ")?;
            let (n, message) = rest.split_once(": ")?;
            Some((n.parse::<usize>().ok()? - 2, message.to_string()))
        })
        .collect();
    Output {
        lines: String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
        errors,
    }
}

/// `stmts` with a `#i` row before statement i, so that a difference
/// names its statement.
fn marked(stmts: &[String]) -> Vec<String> {
    stmts
        .iter()
        .enumerate()
        .flat_map(|(i, s)| [format!("SELECT '#{i}'"), s.clone()])
        .collect()
}

/// Panic at the first statement where the two outputs part.
fn assert_same(tag: &str, stmts: &[String], hipp: &Output, pin: &Output) {
    if hipp.lines == pin.lines {
        return;
    }
    let at = hipp
        .lines
        .iter()
        .zip(&pin.lines)
        .position(|(a, b)| a != b)
        .unwrap_or(hipp.lines.len().min(pin.lines.len()));
    let stmt = pin.lines[..at]
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix('#')?.parse::<usize>().ok())
        .and_then(|i| stmts.get(i));
    let from = |o: &Output| -> Vec<String> { o.lines.iter().skip(at).take(3).cloned().collect() };
    panic!(
        "{tag}: output differs at line {at} (statement {stmt:?})\npin : {:?}\nhipp: {:?}\nhipp errors: {:?}",
        from(pin),
        from(hipp),
        hipp.errors
    );
}

/// A script's statements, one a line.
fn lines(script: &str) -> Vec<String> {
    script
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// The script on fresh twin files: the same rows, and the same
/// statements failing with the same messages.
fn same(tag: &str, script: &str) {
    let stmts = lines(script);
    let run = marked(&stmts);
    let hipp = hipp_run(&common::temp_db(&format!("v17fts4-{tag}-h")), &run);
    let pin = pin_run(&common::temp_db(&format!("v17fts4-{tag}-o")), &run);
    assert_same(tag, &stmts, &hipp, &pin);
    let named = |o: &Output| -> Vec<(String, String)> {
        o.errors
            .iter()
            .map(|(i, m)| (run[*i].clone(), m.clone()))
            .collect()
    };
    assert_eq!(named(&hipp), named(&pin), "{tag}: errors differ");
}

// ---------------- Definitions ----------------

#[test]
fn create_rename_drop() {
    same(
        "create",
        r#"
        CREATE VIRTUAL TABLE f USING fts4(a, b, prefix="1,3", order=desc, tokenize=porter)
        CREATE VIRTUAL TABLE h USING fts3(x)
        CREATE VIRTUAL TABLE bare USING fts4
        CREATE VIRTUAL TABLE q USING fts4(a int primary key, 'b b' text, "c""c", [d d], languageid="l id", notindexed="b b")
        CREATE VIRTUAL TABLE r USING fts4(a, rowid)
        SELECT type, name, tbl_name, sql FROM sqlite_schema
        PRAGMA table_xinfo(f)
        PRAGMA table_xinfo(q)
        PRAGMA table_info(bare)
        PRAGMA table_info(q_content)
        INSERT INTO f VALUES('hello world', 'one two three')
        INSERT INTO q(a, "l id") VALUES('quoted', 3)
        SELECT *, "l id" FROM q
        INSERT INTO r VALUES(1, 2)
        SELECT rowid, docid, * FROM r WHERE rowid = 2
        ALTER TABLE f RENAME TO g
        SELECT type, name, tbl_name, sql FROM sqlite_schema
        SELECT docid FROM g WHERE g MATCH 'hell*'
        INSERT INTO g(g) VALUES('integrity-check')
        VACUUM
        SELECT docid FROM g WHERE g MATCH 'worlds'
        DROP TABLE g
        DROP TABLE h
        DROP TABLE bare
        SELECT name FROM sqlite_schema
        PRAGMA integrity_check
        CREATE VIRTUAL TABLE IF NOT EXISTS q USING fts4(z)
        CREATE TABLE t(a)
        DROP TABLE r_content_nosuch
        "#,
    );
}

#[test]
fn rename_and_drop_under_auto_vacuum() {
    // The regression: a dropped shadow table's root moves another
    // still to drop, its index's included.
    for module in ["fts3", "fts4"] {
        same(
            &format!("autovac-{module}"),
            &format!(
                "PRAGMA auto_vacuum=1
                 CREATE VIRTUAL TABLE f USING {module}(a, b)
                 INSERT INTO f VALUES('one two', 'three')
                 ALTER TABLE f RENAME TO g
                 INSERT INTO g VALUES('four', 'one')
                 DROP TABLE g
                 SELECT name FROM sqlite_schema
                 PRAGMA integrity_check"
            ),
        );
    }
}

#[test]
fn definition_errors() {
    same(
        "errors",
        r#"
        CREATE VIRTUAL TABLE e USING fts4(tokenize=foo)
        CREATE VIRTUAL TABLE e USING fts4(a, order=zip)
        CREATE VIRTUAL TABLE e USING fts4(a, prefix=x)
        CREATE VIRTUAL TABLE e USING fts4(a, foo=x)
        CREATE VIRTUAL TABLE e USING fts4(a, notindexed=x)
        CREATE VIRTUAL TABLE e USING fts4(a, compress=x)
        CREATE VIRTUAL TABLE e USING fts4(a, uncompress=x)
        CREATE VIRTUAL TABLE e USING fts4(a, matchinfo=fts4)
        CREATE VIRTUAL TABLE e USING fts4(a, A)
        CREATE VIRTUAL TABLE e USING fts4(a, E)
        CREATE VIRTUAL TABLE e USING fts4(a, docid)
        CREATE VIRTUAL TABLE e USING fts4(x, languageid=X)
        CREATE VIRTUAL TABLE e USING fts4(x, __langid)
        CREATE VIRTUAL TABLE e USING fts4(content=nosuch)
        CREATE VIRTUAL TABLE e USING fts4aux(a, b)
        CREATE VIRTUAL TABLE e USING fts4aux(z, f)
        CREATE VIRTUAL TABLE e USING fts3tokenize('nope')
        SELECT count(*) FROM sqlite_schema
        CREATE VIRTUAL TABLE ok USING fts3(a, foo=x, tokenize=porter)
        PRAGMA table_xinfo(ok)
        "#,
    );
}

// ---------------- Reads and writes ----------------

const INDEX: &str = "
        SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM f_segdir
        SELECT blockid, hex(block) FROM f_segments
        SELECT docid, hex(size) FROM f_docsize
        SELECT id, quote(value) FROM f_stat
        INSERT INTO f(f) VALUES('integrity-check')";

#[test]
fn writes_keep_the_pins_index() {
    same(
        "writes",
        &format!(
            "CREATE VIRTUAL TABLE f USING fts4(a, b)
        INSERT INTO f VALUES('hello world', 'one two three'), ('two', NULL), (5, x'616263')
        INSERT INTO f(docid, a) VALUES(50, 'quick brown fox jumps over the lazy dog')
        {INDEX}
        UPDATE f SET a = 'changed text' WHERE docid = 2
        UPDATE f SET docid = 7 WHERE docid = 50
        DELETE FROM f WHERE f MATCH 'hello'
        {INDEX}
        BEGIN
        INSERT INTO f(a) VALUES('inside')
        SELECT docid FROM f WHERE f MATCH 'inside'
        SAVEPOINT s
        INSERT INTO f(a) VALUES('nested')
        ROLLBACK TO s
        SELECT docid FROM f WHERE f MATCH 'nested OR inside'
        COMMIT
        {INDEX}
        BEGIN
        INSERT INTO f(a) VALUES('gone')
        INSERT INTO f(f) VALUES('optimize')
        ROLLBACK
        SELECT docid FROM f WHERE f MATCH 'gone'
        {INDEX}
        INSERT INTO f(f) VALUES('merge=5,2')
        INSERT INTO f(f) VALUES('automerge=4')
        {INDEX}
        INSERT INTO f(f) VALUES('optimize')
        {INDEX}
        INSERT INTO f(f) VALUES('rebuild')
        {INDEX}
        INSERT INTO f(docid, a) VALUES(7, 'taken')
        INSERT INTO f(docid, rowid, a) VALUES(8, 9, 'both')
        INSERT INTO f(docid, a) VALUES('x', 'text id')
        INSERT INTO f(docid, a) VALUES(5.5, 'real id')
        INSERT INTO f(docid, a) VALUES('12', 'numeric text id')
        INSERT INTO f(docid, a) VALUES(-3, 'negative')
        INSERT OR IGNORE INTO f(docid, a) VALUES(7, 'ignored')
        REPLACE INTO f(docid, a) VALUES(7, 'replaced')
        SELECT changes(), last_insert_rowid()
        SELECT docid, * FROM f
        INSERT INTO f(f) VALUES('nonsense')
        INSERT INTO f(f) VALUES('merge=')
        INSERT INTO f(f) VALUES('merge=1,1')
        DELETE FROM f
        SELECT count(*) FROM f_segdir
        {INDEX}
        INSERT INTO f VALUES('a', 'b')
        SELECT docid FROM f"
        ),
    );
}

/// Statements that change the schema flush the terms a transaction
/// has gathered (the pin's xSavepoint), so the segments are its own;
/// fts5 tables too.
#[test]
fn schema_changes_flush_pending_terms() {
    for (i, ddl) in [
        "CREATE TABLE t(a)",
        "CREATE INDEX ub ON u(b)",
        "CREATE VIEW v AS SELECT 1",
        "ALTER TABLE u ADD COLUMN c",
        "DROP TABLE u",
        "ANALYZE",
        "REINDEX",
        "CREATE TRIGGER ut AFTER INSERT ON u BEGIN SELECT 1; END",
    ]
    .iter()
    .enumerate()
    {
        same(
            &format!("ddl{i}"),
            &format!(
                "CREATE VIRTUAL TABLE f USING fts4(a)
                 CREATE VIRTUAL TABLE g USING fts5(a)
                 CREATE TABLE u(b UNIQUE)
                 BEGIN
                 INSERT INTO f VALUES('one two')
                 INSERT INTO g VALUES('one two')
                 {ddl}
                 INSERT INTO f VALUES('two three')
                 INSERT INTO g VALUES('two three')
                 COMMIT
                 SELECT level, idx, hex(root) FROM f_segdir
                 SELECT id, hex(block) FROM g_data
                 SELECT docid FROM f WHERE f MATCH 'two'
                 PRAGMA integrity_check"
            ),
        );
    }
}

/// An exhausted phrase `offsets()` meets has no rows afterwards, and
/// one it moves back has its positions from before NEAR: what the pin
/// answers when `offsets()` comes first.
#[test]
fn offsets_changes_what_follows() {
    same(
        "offsets-first",
        "CREATE VIRTUAL TABLE f USING fts4(a, b)
        INSERT INTO f(docid, a) VALUES(1, 'zz'), (2, 'quick bar'), (3, 'a baz one'), (4, 'w19 w8 three w4 quick w9 w5 w8 an ninety bar w16 a w8 x1')
        SELECT docid, offsets(f), hex(matchinfo(f)) FROM f WHERE f MATCH 'quick OR one a'
        SELECT docid, hex(matchinfo(f)), offsets(f) FROM f WHERE f MATCH 'quick OR one a'
        SELECT docid, offsets(f), snippet(f) FROM f WHERE a MATCH 'x1 ninety NEAR/2 quick OR w8'
        SELECT docid, snippet(f), offsets(f) FROM f WHERE a MATCH 'x1 ninety NEAR/2 quick OR w8'
        SELECT docid, offsets(f), hex(matchinfo(f, 'xs')), snippet(f), hex(matchinfo(f, 'y')) FROM f WHERE f MATCH 'ninety NEAR/2 quick OR w8'",
    );
}

#[test]
fn queries_and_functions() {
    same(
        "queries",
        r#"
        CREATE VIRTUAL TABLE f USING fts4(a, b, tokenize=porter)
        INSERT INTO f VALUES('running runs run', 'abc def'), ('jumped over', 'running abc'), ('xx', 'yy def'), ('one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen', 'x')
        SELECT a FROM f WHERE a MATCH 'run abc'
        SELECT a FROM f WHERE f MATCH 'a:run b:abc'
        SELECT a FROM f WHERE f MATCH '-run'
        SELECT a FROM f WHERE f MATCH 'def NOT run'
        SELECT a FROM f WHERE f MATCH '(run OR def) AND abc'
        SELECT a FROM f WHERE f MATCH 'ab* de*'
        SELECT a FROM f WHERE f MATCH '"abc def"'
        SELECT a FROM f WHERE f MATCH '^def'
        SELECT a FROM f WHERE f MATCH '^abc'
        SELECT a FROM f WHERE f MATCH 'run NEAR/3 abc NEAR yy'
        SELECT a FROM f WHERE f MATCH '"unterminated'
        SELECT a FROM f WHERE f MATCH 'run AND'
        SELECT a FROM f WHERE f MATCH '((((((((((((run))))))))))))'
        SELECT a FROM f WHERE f MATCH '1 AND 2 AND 3 AND 4 AND 5 AND 6 AND 7 AND 8 AND 9 AND 10 AND 11 AND 12 AND 13 AND 14'
        SELECT a FROM f WHERE f MATCH NULL
        SELECT docid FROM f WHERE f MATCH 'abc' ORDER BY docid DESC
        SELECT docid FROM f WHERE f MATCH 'abc OR def' AND docid > 1 AND docid <= 3
        SELECT docid FROM f WHERE docid = 3 OR docid = 2
        SELECT docid FROM f WHERE docid IN (3, 1, 9)
        SELECT docid FROM f WHERE docid = '2'
        SELECT docid FROM f WHERE f MATCH 'def' OR docid = 4 OR f MATCH 'over'
        SELECT docid, snippet(f), offsets(f), hex(matchinfo(f)), hex(matchinfo(f, 'pcnalsxyb')) FROM f WHERE f MATCH 'abc OR def'
        SELECT snippet(f, '<', '>', '~', 0, 5), snippet(f, '<', '>', '~', -1, -4) FROM f WHERE f MATCH 'three seventeen'
        SELECT snippet(f, NULL) FROM f WHERE f MATCH 'three'
        SELECT quote(matchinfo(f)), quote(offsets(f)), snippet(f) FROM f
        SELECT matchinfo(f, 'q') FROM f WHERE f MATCH 'abc'
        SELECT snippet(f, 'a', 'b', 'c', 1, 2, 3) FROM f WHERE f MATCH 'abc'
        SELECT offsets(a) FROM f WHERE f MATCH 'abc'
        SELECT offsets(1) FROM f
        SELECT optimize(f) FROM f LIMIT 1
        INSERT INTO f(a) VALUES('more')
        SELECT optimize(f) FROM f LIMIT 1
        SELECT x.docid, y.docid FROM f AS x LEFT JOIN f AS y ON y.docid = x.docid AND y MATCH 'abc'
        SELECT (SELECT snippet(f) FROM f WHERE f MATCH 'over')
        SELECT count(*) FROM f WHERE NOT docid IN (SELECT docid FROM f WHERE f MATCH 'abc')
        SELECT fts3_tokenizer('nosuch')
        SELECT fts3_tokenizer('simple', x'00')
        "#,
    );
}

/// The plans' lines, without the pin shell's tree drawing.
#[test]
fn query_plans() {
    let setup = "CREATE VIRTUAL TABLE f USING fts4(a, b); \
                 CREATE VIRTUAL TABLE fa USING fts4aux(f); \
                 CREATE VIRTUAL TABLE g USING fts5(a);";
    let base = common::temp_db("v17fts4-plans");
    common::cli(&base, setup);
    for q in [
        "SELECT * FROM f",
        "SELECT * FROM f WHERE f MATCH 'x' AND docid > 5 AND docid <= 9 ORDER BY rowid",
        "SELECT * FROM f WHERE b MATCH 'x' ORDER BY docid DESC",
        "SELECT * FROM f WHERE docid = 3",
        "SELECT * FROM f WHERE docid IN (1, 2)",
        "SELECT * FROM f WHERE docid = 1 OR docid = 3",
        "SELECT * FROM f WHERE f MATCH 'x' OR docid = 3",
        "SELECT * FROM f WHERE (f MATCH 'y' AND docid > 1) OR a MATCH 'z'",
        "SELECT * FROM f ORDER BY a",
        "SELECT * FROM f, fa WHERE f MATCH fa.term AND fa.col = 0",
        "SELECT * FROM fa WHERE term > 'run' AND languageid = 0 ORDER BY term",
        "SELECT * FROM fa WHERE term = 'run' COLLATE nocase",
        "SELECT * FROM g WHERE g MATCH 'x' OR rowid = 3",
    ] {
        let sql = format!("EXPLAIN QUERY PLAN {q}");
        let pin: Vec<String> = pin_run(&base, std::slice::from_ref(&sql))
            .lines
            .iter()
            .map(|l| l.trim_start_matches(['|', '`', '-', ' ']).to_string())
            .filter(|l| l != "QUERY PLAN")
            .collect();
        let hipp: Vec<String> = hipp_run(&base, &[sql])
            .lines
            .iter()
            .filter_map(|l| l.splitn(4, '|').nth(3).map(str::to_string))
            .collect();
        assert_eq!(hipp, pin, "{q}");
    }
}

#[test]
fn tokenizers() {
    same(
        "tokenizers",
        r#"
        CREATE VIRTUAL TABLE u USING fts4(a, tokenize=unicode61 "tokenchars=-" "separators=x")
        INSERT INTO u VALUES('foo-bar axb ÀÉ Straße ΑΒΓ Ночь')
        CREATE VIRTUAL TABLE ua USING fts4aux(u)
        SELECT term FROM ua
        SELECT a FROM u WHERE u MATCH 'ae'
        CREATE VIRTUAL TABLE n USING fts4(a, tokenize=unicode61 "remove_diacritics=0")
        INSERT INTO n VALUES('ÀÉ naïve')
        CREATE VIRTUAL TABLE na USING fts4aux(n)
        SELECT term FROM na
        CREATE VIRTUAL TABLE s USING fts4(a, tokenize=simple '' '$_')
        INSERT INTO s VALUES('aa$b_cc x')
        CREATE VIRTUAL TABLE sa USING fts4aux(s)
        SELECT term FROM sa
        CREATE VIRTUAL TABLE p USING fts3tokenize(porter)
        SELECT token, start, end, position FROM p WHERE input = 'running dogs quickly relational conditional happiness hopefulness electrical probate controlling flies x1y2z3 abcdefghijklmnopqrstuvwxyz'
        CREATE VIRTUAL TABLE tk USING fts3tokenize('simple', '', 'xyz')
        SELECT * FROM tk WHERE input = 'axbyc'
        SELECT * FROM tk
        SELECT * FROM fts3tokenize WHERE input = 'Hello, World ab'
        SELECT q.s, x.token FROM (SELECT 'a b' AS s UNION SELECT 'c d') q, fts3tokenize x WHERE x.input = q.s
        ALTER TABLE tk RENAME TO tkk
        DROP TABLE tkk
        "#,
    );
}

#[test]
fn aux_tables() {
    same(
        "aux",
        "CREATE VIRTUAL TABLE f USING fts4(a, b, prefix='2')
        INSERT INTO f VALUES('running runs run', 'abc def'), ('jumped over', 'run abc')
        CREATE VIRTUAL TABLE fa USING fts4aux(f)
        PRAGMA table_xinfo(fa)
        SELECT *, languageid FROM fa
        SELECT * FROM fa WHERE term = 'run'
        SELECT * FROM fa WHERE term > 'd' AND term < 'run'
        SELECT * FROM fa WHERE term BETWEEN 'd' AND 'run' AND col = '*'
        SELECT * FROM fa ORDER BY term DESC LIMIT 3
        SELECT * FROM fa WHERE term = 'RUN' COLLATE nocase
        SELECT * FROM fa WHERE term COLLATE nocase = 'RUN'
        SELECT * FROM fa WHERE term IN ('run', 'abc')
        SELECT term, docid FROM f, fa WHERE f MATCH fa.term AND fa.col = 0
        CREATE VIRTUAL TABLE lost USING fts4aux(nothere)
        SELECT * FROM lost
        ALTER TABLE fa RENAME TO fb
        SELECT count(*) FROM fb
        DROP TABLE fb
        SELECT name FROM sqlite_schema",
    );
}

#[test]
fn content_tables() {
    same(
        "content",
        "CREATE TABLE src(id INTEGER PRIMARY KEY, t, u, lang)
        INSERT INTO src VALUES(1, 'hello big world', 'x', 0), (2, 'other words here', 'y', 1), (3, 'hello again', 'z', 0)
        CREATE VIRTUAL TABLE c USING fts4(content=src)
        PRAGMA table_xinfo(c)
        INSERT INTO c(c) VALUES('rebuild')
        SELECT docid, * FROM c WHERE c MATCH 'hello'
        DELETE FROM src WHERE id = 3
        SELECT docid, * FROM c WHERE c MATCH 'hello'
        SELECT docid, snippet(c), offsets(c) FROM c WHERE c MATCH 'hello'
        INSERT INTO c(docid, t) VALUES(9, 'nine lives')
        INSERT INTO c(t) VALUES('nine lives')
        SELECT docid FROM c WHERE c MATCH 'nine'
        DELETE FROM c WHERE docid = 1
        SELECT docid FROM c WHERE c MATCH 'big'
        INSERT INTO c(c) VALUES('integrity-check')
        CREATE VIRTUAL TABLE d USING fts4(content='src', t, languageid=lang)
        INSERT INTO d(d) VALUES('rebuild')
        SELECT docid, lang, t FROM d WHERE d MATCH 'words' AND lang = 1
        SELECT docid, lang, t FROM d WHERE d MATCH 'words' AND lang IN (0, 1)
        SELECT docid, lang, t FROM d
        CREATE VIRTUAL TABLE n USING fts4(content='', a, b)
        INSERT INTO n(docid, a, b) VALUES(1, 'one two', 'three'), (2, 'two four', 'three')
        INSERT INTO n(a) VALUES('no docid')
        SELECT * FROM n
        SELECT docid FROM n WHERE n MATCH 'two'
        SELECT hex(matchinfo(n)) FROM n WHERE n MATCH 'three'
        SELECT offsets(n) FROM n WHERE n MATCH 'three'
        DELETE FROM n WHERE docid = 1
        INSERT INTO n(n) VALUES('rebuild')
        CREATE VIRTUAL TABLE z USING fts4(a, compress=hex, uncompress=unhex)
        INSERT INTO z VALUES('hello there'), (5), (NULL)
        SELECT *, typeof(a) FROM z
        SELECT * FROM z_content
        UPDATE z SET a = 'there again' WHERE docid = 2
        SELECT a, offsets(z) FROM z WHERE z MATCH 'there'
        INSERT INTO z(z) VALUES('integrity-check')
        DROP TABLE src
        DROP TABLE d
        SELECT name FROM sqlite_schema WHERE name GLOB '[cd]*'",
    );
}

#[test]
fn language_ids() {
    same(
        "langid",
        "CREATE VIRTUAL TABLE l USING fts4(a, languageid=lid, prefix='2')
        INSERT INTO l(a, lid) VALUES('one two', 0), ('one three', 1), ('one', 2)
        SELECT docid, a, lid FROM l WHERE l MATCH 'one'
        SELECT docid, a, lid FROM l WHERE l MATCH 'on*' AND lid = 1
        SELECT docid, a, lid FROM l WHERE l MATCH 'one' AND lid IN (2, 1)
        SELECT docid, a, lid FROM l WHERE lid = 1
        UPDATE l SET lid = 5 WHERE docid = 1
        SELECT docid, a, lid FROM l WHERE l MATCH 'two' AND lid = 5
        INSERT INTO l(a, lid) VALUES('minus', -1)
        CREATE VIRTUAL TABLE la USING fts4aux(l)
        SELECT *, languageid FROM la WHERE languageid = 5
        SELECT level, idx, hex(root) FROM l_segdir
        INSERT INTO l(l) VALUES('optimize')
        SELECT level, idx, hex(root) FROM l_segdir
        PRAGMA integrity_check",
    );
}

#[test]
fn triggers_and_views() {
    same(
        "triggers",
        "CREATE VIRTUAL TABLE f USING fts4(a)
        CREATE TABLE t(a)
        CREATE TABLE log(n)
        CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO f(a) VALUES(new.a); INSERT INTO log SELECT count(*) FROM f WHERE f MATCH new.a; END
        INSERT INTO t VALUES('zebra'), ('zebra'), ('yak')
        SELECT * FROM log
        SELECT last_insert_rowid(), changes()
        CREATE VIEW v AS SELECT docid, snippet(f) AS s FROM f WHERE f MATCH 'zebra'
        SELECT * FROM v
        INSERT INTO f SELECT a || ' again' FROM f
        SELECT docid, a FROM f WHERE f MATCH 'zebra again'",
    );
}

#[test]
fn damage_is_reported() {
    // Each engine reads its own copy of a file whose shadow tables
    // were changed behind the index's back.
    let stmts = lines(
        "CREATE VIRTUAL TABLE f USING fts4(a)
         INSERT INTO f VALUES('one two'), ('two three'), ('three four')",
    );
    let base = common::temp_db("v17fts4-damage-base");
    assert!(pin_run(&base, &stmts).errors.is_empty());
    for (i, d) in [
        "DELETE FROM f_segdir WHERE idx = 0",
        "DELETE FROM f_content WHERE docid = 2",
        "UPDATE f_content SET c0a = 'other' WHERE docid = 1",
        "UPDATE f_segdir SET root = x'00' WHERE idx = 0",
        "UPDATE f_segdir SET root = x'0003' WHERE idx = 0",
        "UPDATE f_segdir SET root = x'00036f6e6505010102' WHERE idx = 0",
        "UPDATE f_segdir SET root = zeroblob(40)",
        "UPDATE f_segdir SET start_block = 1, end_block = 5",
        "UPDATE f_docsize SET size = x'' WHERE docid = 1",
        "DELETE FROM f_stat",
    ]
    .iter()
    .enumerate()
    {
        let h = common::temp_db(&format!("v17fts4-damage-{i}-h"));
        let o = common::temp_db(&format!("v17fts4-damage-{i}-o"));
        std::fs::copy(&base, &h).expect("copy");
        // The damage is hipp's to write (`writable_schema` allows
        // it); both engines then read copies of the same file.
        let done = hipp_run(&h, &lines(&format!("PRAGMA writable_schema=1\n{d}")));
        assert!(done.errors.is_empty(), "{d}: {:?}", done.errors);
        std::fs::copy(&h, &o).expect("copy");
        let read = lines(
            "PRAGMA integrity_check
             INSERT INTO f(f) VALUES('integrity-check')
             SELECT docid, a FROM f WHERE f MATCH 'two'
             SELECT docid, hex(matchinfo(f, 'nal')) FROM f WHERE f MATCH 'three'
             SELECT docid, a FROM f WHERE f MATCH 'one OR four'
             INSERT INTO f(f) VALUES('rebuild')
             INSERT INTO f(f) VALUES('integrity-check')
             PRAGMA integrity_check",
        );
        let run = marked(&read);
        let (hipp, pin) = (hipp_run(&h, &run), pin_run(&o, &run));
        assert_same(d, &read, &hipp, &pin);
        assert_eq!(hipp.errors, pin.errors, "{d}");
    }
}

// ---------------- Generated workloads ----------------

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).expect("small")
    }

    fn pick<'x>(&mut self, xs: &[&'x str]) -> &'x str {
        xs[self.below(xs.len())]
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

const WORDS: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "running",
    "runs",
    "runner",
    "the",
    "a",
    "an",
    "quick",
    "quickly",
    "café",
    "Naïve",
    "x1",
    "foo",
    "foobar",
    "food",
    "bar",
    "baz",
    "zeta",
    "one",
    "two",
    "three",
    "abcdefghijklmnopqrstuvwxyz",
];

fn text(r: &mut Rng, big: bool) -> String {
    if r.one_in(30) {
        return "NULL".into();
    }
    let n = [1, 3, 8, if big { 400 } else { 20 }][r.below(4)];
    let words: Vec<String> = (0..n)
        .map(|_| {
            if r.one_in(2) {
                r.pick(WORDS).to_string()
            } else {
                format!("w{}", r.below(if big { 400 } else { 20 }))
            }
        })
        .collect();
    format!("'{}'", words.join(" "))
}

fn query(r: &mut Rng, lang: bool) -> String {
    let mut q = String::new();
    for i in 0..=r.below(4) {
        if i > 0 {
            q.push_str(r.pick(&[" ", " AND ", " OR ", " OR ", " NOT ", " NEAR ", " NEAR/2 "]));
        }
        let w = r.pick(WORDS);
        match r.below(8) {
            0 => {
                q.extend(w.chars().take(2));
                q.push('*');
            }
            1 => q.push_str(&format!("\"{w} {}\"", r.pick(WORDS))),
            2 => q.push_str(&format!("a:{w}")),
            3 => q.push_str(&format!("^{w}")),
            _ => q.push_str(w),
        }
    }
    let cols = r.pick(&[
        "docid, a",
        "docid, offsets(f), hex(matchinfo(f))",
        "docid, hex(matchinfo(f)), offsets(f)",
        "docid, snippet(f), hex(matchinfo(f, 'xy')), offsets(f), hex(matchinfo(f, 'xs'))",
        "docid, snippet(f)",
        "docid, snippet(f, '[', ']', '..', 1, 5)",
        "docid, hex(matchinfo(f, 'xyb'))",
    ]);
    let table = r.pick(&["f", "f", "f", "a", "b"]);
    let lid = if lang && r.one_in(2) {
        format!(" AND lid = {}", r.below(3))
    } else {
        String::new()
    };
    let rest = r.pick(&[
        "",
        "",
        " AND docid > 9",
        " AND docid <= 20 ORDER BY docid DESC",
    ]);
    format!("SELECT {cols} FROM f WHERE {table} MATCH '{q}'{lid}{rest}")
}

/// A table with random options and `n` statements over it.
fn workload(r: &mut Rng, n: usize, big: bool, txns: bool) -> Vec<String> {
    let four = !r.one_in(3);
    let mut opts = String::new();
    let mut lang = false;
    if r.one_in(3) {
        opts.push_str(r.pick(&[", tokenize=porter", ", tokenize=unicode61"]));
    }
    if four {
        for o in [
            ", prefix=\"1,3\"",
            ", order=desc",
            ", matchinfo=fts3",
            ", notindexed=b",
        ] {
            if r.one_in(4) {
                opts.push_str(o);
            }
        }
        lang = r.one_in(4);
        if lang {
            opts.push_str(", languageid=lid");
        }
    }
    let mut out = vec![
        format!("PRAGMA page_size={}", [512, 1024, 4096][r.below(3)]),
        format!(
            "CREATE VIRTUAL TABLE f USING {}(a, b{opts})",
            if four { "fts4" } else { "fts3" }
        ),
    ];
    let mut open = false;
    for _ in 0..n {
        let id = 1 + r.below(30);
        let (a, b) = (text(r, big), text(r, big));
        let (lc, lv) = if lang {
            (", lid", format!(", {}", r.below(3)))
        } else {
            ("", String::new())
        };
        out.push(match r.below(24) {
            0..=5 => format!("INSERT INTO f(a, b{lc}) VALUES({a}, {b}{lv})"),
            6..=8 => format!("INSERT INTO f(docid, a, b{lc}) VALUES({id}, {a}, {b}{lv})"),
            9 => format!("REPLACE INTO f(docid, a, b{lc}) VALUES({id}, {a}, {b}{lv})"),
            10..=11 => format!("DELETE FROM f WHERE docid = {id}"),
            12..=13 => format!("UPDATE f SET a = {a} WHERE docid = {id}"),
            14 => format!("UPDATE f SET b = {b} WHERE docid < {}", id / 3),
            15 => format!(
                "INSERT INTO f(f) VALUES('{}')",
                r.pick(&[
                    "optimize",
                    "rebuild",
                    "flush",
                    "integrity-check",
                    "merge=5,2",
                    "merge=100,4",
                    "merge=1,2",
                    "automerge=2",
                    "automerge=0",
                ])
            ),
            16 if txns => {
                open = !open;
                if open { "BEGIN" } else { "COMMIT" }.into()
            }
            17 if txns && open => "SAVEPOINT s".into(),
            18 if txns && open && four => {
                open = false;
                "ROLLBACK".into()
            }
            19 => "SELECT changes(), last_insert_rowid()".into(),
            _ => query(r, lang),
        });
    }
    if open {
        out.push("COMMIT".into());
    }
    out.extend(lines(
        "SELECT docid, * FROM f
         SELECT * FROM f_content
         SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM f_segdir
         SELECT blockid, hex(block) FROM f_segments
         SELECT docid, hex(size) FROM f_docsize
         SELECT id, quote(value) FROM f_stat
         CREATE VIRTUAL TABLE x USING fts4aux(f)
         SELECT *, languageid FROM x
         INSERT INTO f(f) VALUES('integrity-check')
         PRAGMA integrity_check",
    ));
    out
}

fn workloads(tag: &str, seeds: std::ops::Range<u64>, n: usize, big: bool) {
    for seed in seeds {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ (seed + 1));
        let stmts = workload(&mut r, n, big, true);
        let run = marked(&stmts);
        let tag = format!("v17fts4-{tag}{seed}");
        let hipp = hipp_run(&common::temp_db(&format!("{tag}-h")), &run);
        let pin = pin_run(&common::temp_db(&format!("{tag}-o")), &run);
        assert_same(&tag, &stmts, &hipp, &pin);
        assert_eq!(hipp.errors, pin.errors, "{tag}");
    }
}

#[test]
fn generated_small() {
    workloads("small", 0..40, 80, false);
}

#[test]
fn generated_big() {
    workloads("big", 100..108, 100, true);
}

/// One file, its statements run a chunk at a time by hipp and the
/// pin in turn: the same answers and index as the pin alone.
#[test]
fn a_file_moves_between_the_engines() {
    for seed in 200..216u64 {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ (seed + 1));
        let stmts: Vec<String> = workload(&mut r, 90, seed % 4 == 0, false)
            .into_iter()
            .filter(|s| !s.starts_with("SELECT changes"))
            .collect();
        let mixed = common::temp_db(&format!("v17fts4-swap{seed}-m"));
        let alone = common::temp_db(&format!("v17fts4-swap{seed}-o"));
        for (i, chunk) in stmts.chunks(10).enumerate() {
            let run = marked(chunk);
            let a = if i % 2 == 0 {
                hipp_run(&mixed, &run)
            } else {
                pin_run(&mixed, &run)
            };
            let b = pin_run(&alone, &run);
            assert_same(&format!("swap{seed} chunk {i}"), chunk, &a, &b);
            assert_eq!(a.errors, b.errors, "swap{seed} chunk {i}");
        }
    }
}
