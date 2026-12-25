//! v0.17 differentials: the file itself, byte for byte.
//!
//! hipp and the pinned 3.54.1 oracle run the same statements on their
//! own fresh files, and the files must be equal: every cell on the same
//! page at the same offset, the same page numbers, the same freelist, and
//! the bytes no page uses too. (With a page cache too small for the
//! statement the pages on the freelist may hold other old bytes, which
//! `a_small_cache_changes_only_free_pages` pins, so the rest run with a
//! cache as large as the oracle's.)

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use std::fmt::Write as _;
use std::path::Path;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b)";
const IA: &str = "CREATE INDEX i ON t(a)";

/// `n` rows of assorted sizes for the three columns of `t`.
fn fill(n: u32, t: &str) -> String {
    fill_from(0, n, t)
}

fn fill_from(base: u32, n: u32, t: &str) -> String {
    let y = "y".repeat(300);
    format!(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<{n}) \
         INSERT INTO {t} SELECT x+{base}, (x*37)%1009||'k'||x, \
         substr('{y}', 1, (x*7)%40+1) FROM c"
    )
}

fn run_hipp(path: &Path, cache: usize, stmts: &[String]) {
    block_on(async {
        let fs = FileStorage::open(path).expect("fs");
        let mut db = Connection::open(fs, Config::default().cache_pages(cache))
            .await
            .expect("open");
        for s in stmts {
            let mut st = match db.prepare(s).await {
                Ok(st) => st,
                Err(e) => panic!("prepare {s}: {e:?}"),
            };
            loop {
                match st.step().await {
                    Ok(Step::Done) => break,
                    Ok(Step::Row) => {}
                    Err(e) => panic!("step {s}: {e:?}"),
                }
            }
        }
    });
}

/// The leaves of the freelist: pages whose bytes mean nothing.
fn free_leaves(d: &[u8], ps: usize) -> Vec<usize> {
    let at = |o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) as usize;
    let mut out = vec![];
    let mut trunk = at(32);
    while trunk != 0 {
        let o = (trunk - 1) * ps;
        for i in 0..at(o + 4) {
            out.push(at(o + 8 + 4 * i));
        }
        trunk = at(o);
    }
    out
}

/// The numbers of the pages that differ.
fn twins(tag: &str, page_size: u32, cache: usize, stmts: &[String]) -> (Vec<usize>, Vec<u8>) {
    let mut all = vec![format!("PRAGMA page_size={page_size}")];
    all.extend(stmts.iter().cloned());
    let o = common::temp_db(&format!("v17fl-{tag}-{page_size}-{cache}-o"));
    let h = common::temp_db(&format!("v17fl-{tag}-{page_size}-{cache}-h"));
    // Through stdin: a churn script is longer than an argument may be.
    let script = all.join(";\n") + ";\n";
    let sql = o.with_extension("sql");
    std::fs::write(&sql, &script).expect("script");
    common::cli(&o, &format!(".read '{}'", sql.display()));
    run_hipp(&h, cache, &all);
    let (o, h) = (std::fs::read(&o).unwrap(), std::fs::read(&h).unwrap());
    let ps = page_size as usize;
    assert_eq!(
        o.len() / ps,
        h.len() / ps,
        "{tag}, page size {page_size}: page count (oracle, hipp)"
    );
    let bad = o
        .chunks(ps)
        .zip(h.chunks(ps))
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i + 1)
        .collect();
    (bad, o)
}

fn same_file(tag: &str, stmts: &[String]) {
    for page_size in [512, 1024, 4096] {
        let (bad, _) = twins(tag, page_size, 4000, stmts);
        assert!(
            bad.is_empty(),
            "{tag}, page size {page_size}: pages {bad:?} differ"
        );
    }
}

fn all_same(cases: &[(&str, &[&str])]) {
    if !common::oracle_is_pinned() {
        eprintln!("skipped: the oracle is not the pin");
        return;
    }
    for (tag, stmts) in cases {
        let stmts: Vec<String> = stmts.iter().map(|s| (*s).to_string()).collect();
        same_file(tag, &stmts);
    }
}

/// A WITHOUT ROWID table is written in its key's turn among its indexes,
/// newest first. An INTEGER PRIMARY KEY counts as the newest, after every
/// UNIQUE set, wherever it is declared.
#[test]
fn without_rowid_keys_among_other_indexes() {
    let create = [
        ("wrkey1", "a INTEGER PRIMARY KEY, b UNIQUE, c"),
        ("wrkey2", "a INTEGER, b UNIQUE, c, PRIMARY KEY(a)"),
        (
            "wrkey3",
            "a INTEGER, b, c, PRIMARY KEY(a), UNIQUE(b), UNIQUE(c,b)",
        ),
        ("wrkey4", "a INTEGER PRIMARY KEY UNIQUE, b UNIQUE, c UNIQUE"),
        ("wrkey5", "a INT PRIMARY KEY, b UNIQUE, c"),
        ("wrkey6", "a INT, b UNIQUE, c, PRIMARY KEY(a)"),
        (
            "wrkey7",
            "a INT, b UNIQUE, c UNIQUE, PRIMARY KEY(a), UNIQUE(c,b)",
        ),
    ];
    for (tag, cols) in create {
        let sql = format!("CREATE TABLE t({cols}) WITHOUT ROWID");
        all_same(&[(
            tag,
            &[
                &sql,
                "INSERT INTO t VALUES (3,'x',1),(1,'y',2),(2,'z',3)",
                "WITH RECURSIVE n(i) AS (SELECT 4 UNION ALL SELECT i+1 FROM n WHERE i<400) \
                 INSERT INTO t SELECT i, 'k'||(i*37%401), i FROM n",
                "UPDATE t SET b=b||'longer' WHERE a%4=0",
                "UPDATE t SET a=a+1000, b=b||'moved' WHERE a%5=0",
                "REPLACE INTO t SELECT a, b||'q', c FROM t WHERE a%7=0",
                "INSERT INTO t SELECT a, b, c FROM t WHERE a%6=0 \
                 ON CONFLICT(a) DO UPDATE SET b=b||'again'",
                "CREATE INDEX i ON t(c, b)",
                "INSERT OR IGNORE INTO t SELECT a+5000, b||'n', c+5000 FROM t",
                "DELETE FROM t WHERE a%3=0",
            ],
        )]);
    }
}

#[test]
fn schema_statements() {
    let mut many = vec![T.to_string()];
    for i in 0..60 {
        many.push(format!("CREATE VIEW v{i} AS SELECT a, b, {i} FROM t"));
        many.push(format!(
            "CREATE TRIGGER g{i} AFTER INSERT ON t BEGIN SELECT {i}; END"
        ));
        many.push(format!(
            "CREATE TABLE a_table_{i}(a INTEGER PRIMARY KEY, b NOT NULL, c UNIQUE)"
        ));
    }
    if common::oracle_is_pinned() {
        same_file("many", &many);
    }
    let wide: Vec<String> = (0..600).map(|i| format!("column_{i}")).collect();
    let wide = format!("CREATE TABLE t({})", wide.join(","));
    let (f3, f5) = (fill(300, "t"), fill(500, "t"));
    all_same(&[
        ("empty", &["CREATE TABLE t(a)"]),
        ("wide", &[&wide]),
        (
            "uniq",
            &[
                "CREATE TABLE t(a UNIQUE, b UNIQUE, c)",
                "INSERT INTO t VALUES (1,2,3)",
            ],
        ),
        (
            "dropix",
            &[T, IA, &f5, "DROP INDEX i", "CREATE INDEX j ON t(b)"],
        ),
        (
            "drop",
            &[
                T,
                IA,
                "CREATE TABLE u(x)",
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END",
                &f5,
                "DROP TABLE t",
            ],
        ),
        (
            "rename",
            &[
                T,
                IA,
                "CREATE VIEW v AS SELECT a FROM t",
                &f3,
                "ALTER TABLE t RENAME COLUMN a TO a_longer_name",
                "ALTER TABLE t RENAME TO another_table",
            ],
        ),
        (
            "columns",
            &[
                T,
                &f3,
                "ALTER TABLE t ADD COLUMN d DEFAULT 5",
                "ALTER TABLE t DROP COLUMN b",
            ],
        ),
    ]);
}

#[test]
fn inserts_and_index_builds() {
    let (f, g) = (fill(1500, "t"), fill(700, "t"));
    all_same(&[
        ("rows", &[T, &f]),
        (
            "autoinc",
            &[
                "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a, b)",
                &g,
                "INSERT INTO t(a, b) VALUES (1, 2)",
            ],
        ),
        (
            "indexed",
            &[
                T,
                IA,
                "CREATE INDEX j ON t(b)",
                "CREATE INDEX k ON t(b, a)",
                &f,
            ],
        ),
        (
            "build",
            &[
                T,
                &g,
                "CREATE UNIQUE INDEX i ON t(a DESC)",
                "CREATE INDEX j ON t(b, a)",
                "CREATE INDEX k ON t(a) WHERE id > 300",
                "CREATE INDEX l ON t(a || b)",
            ],
        ),
        (
            "reindex",
            &[T, IA, "CREATE INDEX j ON t(b)", &g, "REINDEX", "REINDEX t"],
        ),
        ("ctas", &[T, &g, "CREATE TABLE u AS SELECT * FROM t"]),
        (
            "utf16",
            &[
                "PRAGMA encoding='UTF-16le'",
                T,
                IA,
                &g,
                "DELETE FROM t WHERE id%3=0",
            ],
        ),
    ]);
}

#[test]
fn copies_between_tables() {
    let f = fill(900, "t");
    all_same(&[
        (
            "copy",
            &[
                T,
                IA,
                &f,
                "CREATE TABLE u(id INTEGER PRIMARY KEY, a, b)",
                "CREATE INDEX ui ON u(a)",
                "INSERT INTO u SELECT * FROM t",
            ],
        ),
        (
            "copygaps",
            &[
                "CREATE TABLE t(a, b, c)",
                "CREATE INDEX i ON t(c)",
                &f,
                "DELETE FROM t WHERE a%3=0",
                "CREATE TABLE u(a, b, c)",
                "CREATE INDEX j ON u(c)",
                "INSERT INTO u SELECT * FROM t",
                "CREATE TABLE w(a, b, c)",
                "INSERT INTO w SELECT * FROM t",
            ],
        ),
        (
            "copywr",
            &[
                "CREATE TABLE t(a, b, c, PRIMARY KEY(b)) WITHOUT ROWID",
                "CREATE INDEX i ON t(c)",
                &f,
                "CREATE TABLE u(a, b, c, PRIMARY KEY(b)) WITHOUT ROWID",
                "CREATE INDEX j ON u(c)",
                "INSERT INTO u SELECT * FROM t",
            ],
        ),
    ]);
}

#[test]
fn deletes_and_updates() {
    let f = fill(1200, "t");
    let g = fill(700, "t");
    let j = "CREATE INDEX j ON t(b)";
    let k = "CREATE INDEX k ON t(b, a)";
    all_same(&[
        ("every", &[T, IA, &f, "DELETE FROM t", &g]),
        ("third", &[T, IA, &f, "DELETE FROM t WHERE id%3=0"]),
        (
            "range",
            &[T, IA, &f, "DELETE FROM t WHERE id BETWEEN 100 AND 1000"],
        ),
        // The loop walks an index, whose entries then go last.
        (
            "walk",
            &[T, IA, j, k, &f, "DELETE FROM t WHERE b<'yyyyyyy'"],
        ),
        (
            "update",
            &[
                T,
                IA,
                &f,
                "UPDATE t SET b=b||'more text'",
                "UPDATE t SET a=a||'zz' WHERE id%2",
                "UPDATE t SET id=id+5000 WHERE id%2",
            ],
        ),
        (
            "secure",
            &[
                "PRAGMA secure_delete=ON",
                T,
                IA,
                &g,
                "DELETE FROM t WHERE id%3=0",
                "UPDATE t SET b=b||'abc' WHERE id%2",
            ],
        ),
        (
            "savepoint",
            &[
                T,
                &g,
                "BEGIN",
                "SAVEPOINT a",
                "DELETE FROM t WHERE id<200",
                "ROLLBACK TO a",
                "DELETE FROM t WHERE id>200",
                "RELEASE a",
                "COMMIT",
            ],
        ),
        (
            "overflow",
            &[
                T,
                j,
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<150) \
                 INSERT INTO t SELECT x, x, (x*37)%151||printf('%.*c',(x*97)%7000,'x') FROM c",
                "DELETE FROM t WHERE id%3=0",
            ],
        ),
        (
            "keys",
            &[
                "PRAGMA foreign_keys=ON",
                "CREATE TABLE p(id INTEGER PRIMARY KEY, x)",
                "CREATE TABLE t(id INTEGER PRIMARY KEY, a REFERENCES p(id) \
                 ON DELETE CASCADE ON UPDATE CASCADE, b)",
                IA,
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<50) \
                 INSERT INTO p SELECT x, 'px' FROM c",
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<900) \
                 INSERT INTO t SELECT x, x%50+1, 'hello' FROM c",
                "DELETE FROM p WHERE id<20",
                "UPDATE p SET id=id+100",
            ],
        ),
    ]);
}

#[test]
fn conflicts() {
    let u = "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, b)";
    let w = "CREATE TABLE t(a, b, c, PRIMARY KEY(a)) WITHOUT ROWID";
    let f = fill(600, "t");
    all_same(&[
        (
            "replace",
            &[
                u,
                &f,
                "REPLACE INTO t SELECT id, a, b||'zzzz' FROM t WHERE id%3=0",
                "REPLACE INTO t VALUES (9000, (SELECT a FROM t WHERE id=7), 'q')",
                "UPDATE OR REPLACE t SET id=id+1 WHERE id%50=0",
            ],
        ),
        (
            "upsert",
            &[
                u,
                &f,
                "INSERT INTO t SELECT id, a, b FROM t WHERE id%3=0 \
                 ON CONFLICT(id) DO UPDATE SET b=b||'again'",
                "INSERT OR IGNORE INTO t SELECT id, a, b FROM t WHERE id%5=0",
            ],
        ),
        // The key is the only index: the new row overwrites the old.
        (
            "replacewr",
            &[
                w,
                &f,
                "REPLACE INTO t SELECT a, b, c||'q' FROM t WHERE a%4=1",
                "REPLACE INTO t SELECT a, b||'q', substr(c,2) FROM t WHERE a%4=2",
                "UPDATE OR REPLACE t SET a=a+1 WHERE a%5=0",
            ],
        ),
        (
            "replacewr2",
            &[
                w,
                "CREATE INDEX i ON t(c)",
                &f,
                "REPLACE INTO t SELECT a, b, c||'q' FROM t WHERE a%4=1",
            ],
        ),
    ]);
}

#[test]
fn without_rowid_tables() {
    let f = fill(900, "t");
    all_same(&[
        (
            "wr",
            &[
                "CREATE TABLE t(a, b, c, PRIMARY KEY(b, a)) WITHOUT ROWID",
                &f,
            ],
        ),
        (
            "wrindexed",
            &[
                "CREATE TABLE t(a, b UNIQUE, c, PRIMARY KEY(a)) WITHOUT ROWID",
                "CREATE INDEX i ON t(c)",
                &f,
                "UPDATE t SET c=c||'abc' WHERE a%2",
                "UPDATE t SET a=a+3000 WHERE a%5=0",
                "DELETE FROM t WHERE a%7=1",
            ],
        ),
        (
            "wrdrop",
            &[
                "CREATE TABLE t(a, b, c, PRIMARY KEY(a)) WITHOUT ROWID",
                &f,
                "ALTER TABLE t DROP COLUMN b",
            ],
        ),
    ]);
}

#[test]
fn maintenance() {
    let (f, g) = (fill(1000, "t"), fill(400, "q"));
    all_same(&[
        (
            "vacuum",
            &[
                "CREATE TABLE q(a, b, c)",
                &g,
                T,
                IA,
                "CREATE INDEX j ON t(b)",
                "CREATE VIEW v AS SELECT 1",
                &f,
                "DELETE FROM t WHERE id%3",
                "VACUUM",
            ],
        ),
        (
            "vacuumwr",
            &[
                "CREATE TABLE t(a, b, c, PRIMARY KEY(b)) WITHOUT ROWID",
                "CREATE INDEX i ON t(c)",
                &f,
                "VACUUM",
            ],
        ),
        (
            "analyze",
            &[T, IA, &f, "ANALYZE", "ANALYZE t", "ANALYZE i", "ANALYZE"],
        ),
    ]);
}

#[test]
fn auto_vacuum_files() {
    let f = fill(1000, "t");
    let more = fill_from(9000, 200, "t");
    for mode in ["FULL", "INCREMENTAL"] {
        let on = format!("PRAGMA auto_vacuum={mode}");
        let tag = |s: &str| format!("av{mode}{s}");
        all_same(&[
            (
                &tag("a"),
                &[&on, T, IA, &f, "DELETE FROM t WHERE id%3", &more],
            ),
            (
                &tag("b"),
                &[
                    &on,
                    T,
                    IA,
                    &f,
                    "CREATE TABLE u(x)",
                    "INSERT INTO u VALUES (1)",
                    "DROP TABLE t",
                ],
            ),
            (&tag("c"), &[&on, T, IA, &f, "DELETE FROM t"]),
            (
                &tag("d"),
                &[
                    &on,
                    T,
                    IA,
                    &f,
                    "DELETE FROM t WHERE id%3",
                    "PRAGMA incremental_vacuum(5)",
                    "PRAGMA incremental_vacuum",
                ],
            ),
            (
                &tag("e"),
                &[
                    &on,
                    T,
                    IA,
                    &f,
                    "UPDATE t SET b=printf('%.*c',9000,'x') WHERE id%20=0",
                    "DELETE FROM t WHERE id%30=0",
                ],
            ),
            // The automatic index takes its root before the table's
            // schema row is complete.
            (
                &tag("f"),
                &[
                    &on,
                    "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, b, UNIQUE(b, a))",
                    &more,
                ],
            ),
        ]);
    }
}

#[test]
fn rtree_and_fts5_tables() {
    let r = "CREATE VIRTUAL TABLE r USING rtree(id, a, b)";
    let x = "CREATE VIRTUAL TABLE r USING rtree(id, a, b, c, d, +n TEXT, +m)";
    let ins = |n: u32, cols: &str| {
        format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<{n}) \
             INSERT INTO r SELECT {cols} FROM c"
        )
    };
    let rnd = ins(500, "x, (x*37)%1009, (x*37)%1009+(x%7)");
    let null = ins(400, "NULL, (x*37)%1009, (x*37)%1009+1");
    let aux = ins(
        300,
        "x, (x*37)%1009, (x*37)%1009+(x%7), (x*91)%503, (x*91)%503+5, 'name'||x, x*x",
    );
    all_same(&[
        ("rtree", &[r, &rnd]),
        ("rtreenull", &[r, &null]),
        (
            "rtreeupd",
            &[
                r,
                &rnd,
                "UPDATE r SET a=a-50, b=b+3 WHERE id%5=0",
                "INSERT OR REPLACE INTO r SELECT id, a+1, b+9 FROM r WHERE id%4=0",
            ],
        ),
        (
            "rtreeaux",
            &[
                x,
                &aux,
                "UPDATE r SET n=n||'zz' WHERE id%2",
                "UPDATE r SET a=a-1 WHERE id%5=1",
            ],
        ),
        ("rtreedel", &[r, &rnd, "DELETE FROM r WHERE id%3"]),
        (
            "fts5",
            &[
                "CREATE VIRTUAL TABLE f USING fts5(x)",
                "INSERT INTO f VALUES ('hello world'), ('foo bar baz')",
            ],
        ),
    ]);
}

/// A small deterministic generator (xorshift64).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn text(&mut self, big: u64) -> String {
        let n = match self.below(100) {
            0..60 => 3 + self.below(27),
            60..93 => 30 + self.below(170),
            _ => 200 + self.below(big - 200),
        };
        let mut s = String::from("'");
        for _ in 0..n.min(8) {
            s.push((b'a' + self.below(16) as u8) as char);
        }
        for _ in 8..n {
            s.push('x');
        }
        s.push('\'');
        s
    }
}

/// Rows of random sizes in and out, in random, rising or falling order.
fn churn(seed: u64, big: u64) -> Vec<String> {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ (seed + 1).wrapping_mul(0x1234_5678_9abc_def1));
    let wr = seed % 3 == 2;
    let mut out = vec![if wr {
        "CREATE TABLE t(id INTEGER, a, b, PRIMARY KEY(id)) WITHOUT ROWID".to_string()
    } else {
        T.to_string()
    }];
    if !seed.is_multiple_of(3) {
        out.push("CREATE INDEX i ON t(a)".into());
        out.push("CREATE INDEX j ON t(b, a)".into());
    }
    let n = 60 + r.below(240);
    let mode = r.below(3);
    let one = r.below(2) == 0;
    if one {
        out.push("BEGIN".into());
    }
    let mut ids: Vec<u64> = vec![];
    for i in 0..n {
        let mut id = match mode {
            0 => i + 1,
            1 => n - i,
            _ => 1 + r.below(1_000_000),
        };
        if ids.contains(&id) {
            id = ids.iter().max().unwrap() + 1;
        }
        ids.push(id);
        let (a, b) = (r.text(big), r.text(big));
        out.push(format!("INSERT INTO t VALUES ({id}, {a}, {b})"));
        if i > 30 && r.below(10) < 4 {
            let at = r.below(ids.len() as u64) as usize;
            if r.below(10) < 6 {
                let id = ids.swap_remove(at);
                out.push(format!("DELETE FROM t WHERE id={id}"));
            } else {
                let id = ids[at];
                let (c, v) = (if r.below(2) == 0 { 'a' } else { 'b' }, r.text(big));
                out.push(format!("UPDATE t SET {c}={v} WHERE id={id}"));
            }
        }
    }
    if one {
        out.push("COMMIT".into());
    }
    while ids.len() as u64 > n / 10 {
        let id = ids.swap_remove(r.below(ids.len() as u64) as usize);
        out.push(format!("DELETE FROM t WHERE id={id}"));
    }
    out
}

#[test]
fn random_churn() {
    if !common::oracle_is_pinned() {
        return;
    }
    for seed in 0..36 {
        let (ps, big) = [(512, 900), (1024, 1800), (4096, 6000)][(seed / 3 % 3) as usize];
        let (bad, _) = twins(&format!("churn{seed}"), ps, 4000, &churn(seed, big));
        assert!(bad.is_empty(), "seed {seed}, page size {ps}: pages {bad:?}");
    }
}

/// With the default 16-page cache hipp writes some pages mid-statement
/// that the oracle never does. Only pages on the freelist, whose bytes
/// mean nothing, can show it.
#[test]
fn a_small_cache_changes_only_free_pages() {
    if !common::oracle_is_pinned() {
        return;
    }
    let stmts = [
        T,
        IA,
        &fill(1500, "t"),
        "DELETE FROM t WHERE id BETWEEN 100 AND 1200",
    ]
    .map(String::from);
    for page_size in [512, 1024, 4096] {
        let (bad, file) = twins("small", page_size, 16, &stmts);
        let free = free_leaves(&file, page_size as usize);
        assert!(
            bad.iter().all(|p| free.contains(p)),
            "page size {page_size}: {bad:?} differ, free are {free:?}"
        );
    }
}

/// A damaged page is an error or a different answer, never a panic.
#[test]
fn damaged_pages_never_panic() {
    let path = common::temp_db("v17fl-damaged");
    let mut stmts = vec!["PRAGMA page_size=512".to_string(), T.into(), IA.into()];
    stmts.push(fill(300, "t"));
    stmts.push("DELETE FROM t WHERE id%4=0".into());
    run_hipp(&path, 64, &stmts);
    let good = std::fs::read(&path).unwrap();
    let mut r = Rng(0xdead_beef_cafe_f00d);
    let mut failed = 0;
    for round in 0..400 {
        let mut d = good.clone();
        for _ in 0..1 + r.below(4) {
            // Mostly page headers and pointers, on any page but the first.
            let page = 1 + r.below(d.len() as u64 / 512 - 1);
            let span = if r.below(4) == 0 { 512 } else { 40 };
            let at = (page * 512 + r.below(span)) as usize;
            d[at] = r.next() as u8;
        }
        std::fs::write(&path, &d).unwrap();
        let mut sql = String::new();
        let _ = write!(
            sql,
            "UPDATE t SET b=b||'{}', a=id||a",
            "z".repeat(round % 90)
        );
        for s in [
            "DELETE FROM t WHERE id%3=1",
            &sql,
            "INSERT INTO t(a, b) SELECT a, b FROM t",
            "REINDEX",
            "DELETE FROM t",
            "DROP TABLE t",
        ] {
            let ok = block_on(async {
                let fs = FileStorage::open(&path).expect("fs");
                let mut db = Connection::open(fs, Config::default()).await.ok()?;
                let mut st = db.prepare(s).await.ok()?;
                while st.step().await.ok()? == Step::Row {}
                Some(())
            });
            failed += u32::from(ok.is_none());
        }
    }
    assert!(failed > 100, "the damage was noticed only {failed} times");
}

/// `INSERT INTO d SELECT * FROM s` keeps the rowids of `s` when `d` is
/// empty and has an index, and only then.
#[test]
fn a_whole_table_copy_keeps_rowids() {
    let path = common::temp_db("v17fl-rowids");
    let base = [
        "CREATE TABLE s(a, b)",
        "CREATE INDEX si ON s(b)",
        "INSERT INTO s VALUES (1,1),(2,2),(3,3),(4,4)",
        "DELETE FROM s WHERE a IN (1,3)",
        "CREATE TABLE d(a, b)",
        "CREATE INDEX di ON d(b)",
        "INSERT INTO d SELECT * FROM s",
        "CREATE TABLE p(a, b)",
        "INSERT INTO p SELECT * FROM s",
        "INSERT INTO d SELECT * FROM s",
    ]
    .map(String::from);
    run_hipp(&path, 64, &base);
    let got = common::cli(
        &path,
        "SELECT group_concat(rowid) FROM (SELECT rowid FROM d ORDER BY 1); \
         SELECT group_concat(rowid) FROM (SELECT rowid FROM p ORDER BY 1); \
         PRAGMA integrity_check;",
    );
    assert_eq!(got.lines().collect::<Vec<_>>(), ["2,4,5,6", "1,2", "ok"]);
}
