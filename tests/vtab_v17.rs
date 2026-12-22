//! v0.17: the rest of the virtual-table gaps, differentially vs the
//! pinned oracle (SQLite 3.54.1):
//!
//! - R*Tree, fts5, fts3 / fts4 and dbstat tables in the TEMP database
//!   and in attached ones (leaf `vtab_db`), their pending terms and
//!   counters across databases.
//! - fts5's `locale`, `tokendata` and `contentless_unindexed` options
//!   and its `fts5_locale` / `fts5_get_locale` / `fts5_insttoken`
//!   functions (leaf `fts5_options`).
//! - Renaming a virtual table that views, triggers and foreign keys
//!   name (leaf `vtab_alter`).
//! - R*Tree `RETURNING` and `UPDATE ... FROM`; RETURNING subqueries
//!   over the written table.
//! - `PRAGMA integrity_check` of R*Tree and fts5 tables.
//! - `total_changes()`, `changes()` and `last_insert_rowid()` after
//!   fts5 writes, over generated scripts.
//! - Writes refused while a shadow table has an index the pin made.
//!
//! The scripts are in `tests/fixtures/vtab_v17/`.

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use std::fmt::Write as _;
use std::path::Path;

/// One row as the pin's shell prints it in list mode.
fn render(q: &hipp::Statement<'_, FileStorage>) -> String {
    let mut line = String::new();
    for i in 0..q.column_count() {
        if i > 0 {
            line.push('|');
        }
        match q.column_value(i) {
            Some(hipp::Value::Null) | None => {}
            Some(hipp::Value::Integer(v)) => {
                let _ = write!(line, "{v}");
            }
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

/// What each statement gave: its rows, and `ERROR` when it failed (the
/// messages are other tests').
type Answers = Vec<Vec<String>>;

fn hipp_run(path: &Path, stmts: &[String]) -> Answers {
    block_on(async {
        let storage = FileStorage::open(path).expect("fs open");
        let mut db = Connection::open(storage, Config::default())
            .await
            .expect("open");
        let mut out = Vec::new();
        for stmt in stmts {
            let mut rows = Vec::new();
            let failed = match db.prepare(stmt).await {
                Err(_) => true,
                Ok(mut q) => loop {
                    match q.step().await {
                        Ok(Step::Row) => rows.extend(render(&q).split('\n').map(str::to_string)),
                        Ok(Step::Done) => break false,
                        Err(_) => break true,
                    }
                },
            };
            if failed {
                rows.push("ERROR".into());
            }
            out.push(rows);
        }
        out
    })
}

/// The pin's shell on `path`: a statement a line, a `#` row between
/// (`defensive`: as the shell starts; off, shadow tables can be
/// damaged).
fn pin_run(path: &Path, stmts: &[String], defensive: bool) -> Answers {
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
    let mut script = String::new();
    if !defensive {
        script.push_str(".dbconfig defensive off\n");
    }
    script.push_str("PRAGMA trusted_schema=1;\n");
    let head = script.lines().count();
    for s in stmts {
        let _ = writeln!(script, "SELECT '#next';\n{s};");
    }
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let out = child.wait_with_output().expect("oracle ends");
    writer.join().expect("writer").expect("stdin written");
    let mut answers: Answers = String::from_utf8_lossy(&out.stdout)
        .split("#next\n")
        .skip(1)
        .map(|a| a.lines().map(str::to_string).collect())
        .collect();
    for l in String::from_utf8_lossy(&out.stderr).lines() {
        if let Some((_, rest)) = l.split_once("rror near line ")
            && let Some((n, _)) = rest.split_once(':')
            && let Ok(n) = n.parse::<usize>()
        {
            answers[(n - head) / 2 - 1].push("ERROR".into());
        }
    }
    answers
}

fn compare(tag: &str, stmts: &[String], defensive: bool) {
    let hipp = hipp_run(&common::temp_db(&format!("v17vtab-{tag}-h")), stmts);
    let pin = pin_run(
        &common::temp_db(&format!("v17vtab-{tag}-o")),
        stmts,
        defensive,
    );
    assert_eq!(pin.len(), stmts.len(), "{tag}: the pin ran every statement");
    // (The pin's shell draws a plan as a tree.)
    let plan = |i: usize, rows: &[String]| -> Vec<String> {
        if !stmts[i].to_lowercase().starts_with("explain query plan") {
            return rows.to_vec();
        }
        rows.iter()
            .filter(|l| *l != "QUERY PLAN")
            .map(|l| l.rsplit('|').next().unwrap_or(l))
            .map(|l| l.trim_start_matches(['`', '-', ' ']).to_string())
            .collect()
    };
    for (i, (h, p)) in hipp.iter().zip(&pin).enumerate() {
        let (h, p) = (plan(i, h), plan(i, p));
        assert_eq!(
            h,
            p,
            "{tag}: statement {i} differs (left hipp, right pin)\n{}",
            stmts[..=i].join(";\n")
        );
    }
}

/// Run every case of a fixture on fresh twin files.
fn corpus(tag: &str, text: &str, defensive: bool) {
    let mut n = 0;
    // (The first part is the file's comment.)
    for case in text.split("\n--\n").skip(1) {
        let stmts: Vec<String> = case
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        compare(&format!("{tag}{n}"), &stmts, defensive);
        n += 1;
    }
    assert!(n > 2, "{tag}: the fixture has cases");
}

macro_rules! fixture {
    ($name:ident, $defensive:expr) => {
        #[test]
        fn $name() {
            corpus(
                stringify!($name),
                include_str!(concat!("fixtures/vtab_v17/", stringify!($name), ".sql")),
                $defensive,
            );
        }
    };
}

fixture!(temp_attached, true);
fixture!(options, true);
fixture!(alter_rtree, true);
fixture!(returning, true);
fixture!(flush, true);
fixture!(counters, true);
fixture!(temp_texts, true);
fixture!(integrity, false);

// ---------------- Generated scripts ----------------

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

    /// A quoted text of up to eight short words.
    fn text(&mut self) -> String {
        let n = self.below(9);
        let words: Vec<_> = (0..n)
            .map(|_| self.pick(&["aa", "ab", "b", "cde", "dqa", "dqc", "é", "ba"]))
            .collect();
        format!("'{}'", words.join(" "))
    }
}

/// A write of fts5 table `f`, or a statement that flushes it.
fn write(g: &mut Rng) -> String {
    let (a, b, r) = (g.text(), g.text(), g.below(8) + 1);
    match g.below(25) {
        0 | 1 => format!("INSERT INTO f(rowid, a, b) VALUES({r}, {a}, {b})"),
        2 | 3 => format!("INSERT INTO f(a, b) VALUES({a}, {b}), ({b}, 1)"),
        4 => format!("REPLACE INTO f(rowid, a, b) VALUES({r}, {a}, {b})"),
        5 => format!("INSERT OR IGNORE INTO f(rowid, a, b) VALUES({r}, {a}, 'z')"),
        6 => format!("DELETE FROM f WHERE rowid = {r}"),
        7 => "DELETE FROM f".into(),
        8 => format!("UPDATE f SET a = {a} WHERE rowid = {r}"),
        9 => format!("UPDATE f SET a = {a}, b = 2"),
        10 => format!("UPDATE f SET b = {b} WHERE rowid < {r}"),
        11 => format!("UPDATE f SET rowid = rowid + {} WHERE rowid = {r}", r + 7),
        12 => format!(
            "UPDATE OR REPLACE f SET rowid = {r} WHERE rowid = {}",
            r + 1
        ),
        13 => format!("INSERT INTO f(f, rowid, a, b) VALUES('delete', {r}, 'aa b', '2')"),
        14 => g
            .pick(&[
                "INSERT INTO f(f) VALUES('optimize')",
                "INSERT INTO f(f) VALUES('rebuild')",
                "INSERT INTO f(f) VALUES('delete-all')",
                "INSERT INTO f(f, rank) VALUES('merge', -4)",
                "INSERT INTO f(f, rank) VALUES('merge', 4)",
            ])
            .into(),
        15 => g
            .pick(&[
                "INSERT INTO f(f, rank) VALUES('automerge', 2)",
                "INSERT INTO f(f, rank) VALUES('crisismerge', 2)",
                "INSERT INTO f(f, rank) VALUES('secure-delete', 1)",
                "INSERT INTO f(f, rank) VALUES('pgsz', 40)",
            ])
            .into(),
        16..=18 => "BEGIN".into(),
        19 => "COMMIT".into(),
        20 => "ROLLBACK".into(),
        21 => "SAVEPOINT q".into(),
        22 => "RELEASE q".into(),
        23 => format!("CREATE TABLE IF NOT EXISTS k{r}(a UNIQUE)"),
        _ => "INSERT INTO u VALUES(1), (2), (3)".into(),
    }
}

/// Every write's counters, the answers and the shadow tables.
#[test]
fn generated_counters() {
    const OPTIONS: &[&str] = &[
        "",
        ", columnsize=0",
        ", detail=none",
        ", content=''",
        ", content='', contentless_delete=1",
        ", content='', contentless_delete=1, contentless_unindexed=1",
    ];
    for seed in 1..=60u64 {
        let mut g = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let db = g.pick(&["main", "temp", "aux"]);
        let options = OPTIONS[usize::try_from(seed).expect("small") % OPTIONS.len()];
        let count = "SELECT total_changes(), changes(), last_insert_rowid()";
        let mut s: Vec<String> = [
            "ATTACH ':memory:' AS aux".to_string(),
            if db == "main" {
                "CREATE TEMP TABLE u(a CHECK(a > 0))".into()
            } else {
                "CREATE TABLE main.u(a CHECK(a > 0))".into()
            },
            format!("CREATE VIRTUAL TABLE {db}.f USING fts5(a, b UNINDEXED{options})"),
            count.into(),
        ]
        .into();
        for _ in 0..18 {
            let w = write(&mut g);
            // ('delete' of values that were not indexed is misuse the
            // pin half undoes: STATUS.md.)
            // (And its secure-delete can damage a detail=none index,
            // whose reading hipp then refuses.)
            if options.contains("content=") && w.contains("'delete',")
                || options.contains("detail=none") && w.contains("secure-delete")
            {
                continue;
            }
            s.push(w);
            s.push(count.into());
        }
        s.push("SELECT rowid FROM f('aa OR b')".into());
        // (The structure record starts with the config cookie, which a
        // rebuild after a rolled-back setting takes from the pin's
        // cache: STATUS.md.)
        s.push("SELECT id, hex(substr(block, iif(id = 10, 5, 1))) FROM f_data".into());
        s.push("SELECT integrity_check = 'ok' FROM pragma_integrity_check".into());
        compare(&format!("gen{seed}"), &s, true);
    }
}

// ---------------- Refusals ----------------

/// An index the pin made on a shadow table: a write, which would leave
/// it stale, is refused; a rename and a drop take it along.
#[test]
fn an_indexed_shadow_table_is_not_written() {
    for (i, (def, index, row)) in [
        ("fts5(a)", "f_content(c0)", "1"),
        ("fts5(a)", "f_idx(pgno)", "1"),
        ("fts4(a)", "f_content(c0a)", "1"),
        ("rtree(a, b, c)", "f_node(data)", "1, 2, 3"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = common::temp_db(&format!("v17vtab-ix{i}"));
        common::cli(
            &path,
            &format!(
                "CREATE VIRTUAL TABLE f USING {def}; CREATE INDEX i ON {index}; \
                 INSERT INTO f VALUES({row});"
            ),
        );
        let run = |s: &str| hipp_run(&path, &[s.to_string()]).remove(0);
        for s in [
            format!("INSERT INTO f VALUES({})", row.replace('1', "7")),
            "DELETE FROM f".into(),
            "UPDATE f SET a = 9".into(),
        ] {
            assert_eq!(run(&s), ["ERROR"], "{def}: {s}");
        }
        assert_eq!(run("SELECT count(*) FROM f"), ["1"]);
        assert_eq!(run("ALTER TABLE f RENAME TO g"), [""; 0], "{def}");
        let index = index.replacen('f', "g", 1);
        let table = index.split('(').next().expect("a table");
        assert_eq!(
            common::cli(
                &path,
                "SELECT tbl_name FROM sqlite_schema WHERE name = 'i'; PRAGMA integrity_check;"
            )
            .trim(),
            format!("{table}\nok")
        );
        assert_eq!(run("DROP TABLE g"), [""; 0], "{def}");
        assert_eq!(
            common::cli(
                &path,
                "SELECT count(*) FROM sqlite_schema; PRAGMA integrity_check;"
            )
            .trim(),
            "0\nok"
        );
    }
}
