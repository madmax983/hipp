//! hipp-cli v0.17 (issue #55): the last pragmas and the `pragma_*`
//! table-valued functions (leaves `pragma_settings` and
//! `pragma_tables`).
//!
//! Each probe is a script given as the shell's argument, the pin's
//! stdout, and the pin's error message (`?`: it fails with a message
//! hipp words otherwise). hipp must print the same and fail with the
//! same message. With the pinned oracle at hand the recorded answers
//! are checked against it too.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A script, the pin's stdout, its error message (empty: none).
type Probe = (&'static str, &'static str, &'static str);

fn oracle() -> Option<PathBuf> {
    let p = match std::env::var("HIPP_ORACLE") {
        Ok(p) => PathBuf::from(p),
        Err(_) => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hipp-design/oracle/sqlite3"),
    };
    let v = Command::new(&p).arg("--version").output().ok()?;
    v.stdout.starts_with(b"3.54.1").then_some(p)
}

fn run(bin: &Path, args: &[&str]) -> (String, String) {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the shell runs");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn check(flags: &[&str], probes: &[Probe]) {
    let hipp = PathBuf::from(env!("CARGO_BIN_EXE_hipp"));
    let mut bins = vec![("hipp", hipp)];
    bins.extend(oracle().map(|o| ("the pin", o)));
    let mut bad = Vec::new();
    for (who, bin) in &bins {
        for (sql, rows, err) in probes {
            let mut args = flags.to_vec();
            args.extend([":memory:", *sql]);
            let (o, e) = run(bin, &args);
            let failed = match *err {
                "" => e.is_empty(),
                "?" => !e.is_empty(),
                m => e.contains(m),
            };
            if o != *rows || !failed {
                bad.push(format!(
                    "{who}: {sql}\n  got  {o:?} {e:?}\n  want {rows:?} {err:?}"
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The `pragma_*` table-valued functions as table sources: joined to
/// other tables, their hidden `arg` / `schema` columns constrained.
const TABLE_FUNCTIONS: &[Probe] = &[
    (
        "CREATE TABLE t(a,b);CREATE TABLE u(c);SELECT m.name,p.name FROM sqlite_master m JOIN pragma_table_info(m.name) p",
        "t|a\nt|b\nu|c\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE INDEX i ON t(b);SELECT m.name,l.name,x.name FROM sqlite_master m, pragma_index_list(m.name) l, pragma_index_info(l.name) x",
        "t|i|b\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info WHERE arg='t'",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info WHERE 't'=arg",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info('t') WHERE schema='main'",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name,arg,schema,rowid FROM pragma_table_info WHERE arg='t' and schema='main'",
        "a|t|main|1\nb|t|main|2\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info WHERE schema='main'",
        "",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info",
        "",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE u(c);SELECT name,arg FROM pragma_table_info WHERE arg IN ('u','t')",
        "a|t\nb|t\nc|u\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE u(c);SELECT name,arg FROM pragma_table_info WHERE arg IN (SELECT name FROM sqlite_master)",
        "a|t\nb|t\nc|u\n",
        "",
    ),
    (
        "CREATE TABLE p(a PRIMARY KEY);CREATE TABLE c(b REFERENCES p);INSERT INTO c VALUES(1);SELECT * FROM pragma_foreign_key_check",
        "c|1|p|0\n",
        "",
    ),
    (
        "CREATE TABLE p(a PRIMARY KEY);CREATE TABLE c(b REFERENCES p);INSERT INTO c VALUES(1);SELECT *,arg,schema FROM pragma_foreign_key_check('c')",
        "c|1|p|0|c|\n",
        "",
    ),
    (
        "CREATE TABLE p(a PRIMARY KEY);CREATE TABLE c(b REFERENCES p);INSERT INTO c VALUES(1);SELECT m.name,f.* FROM sqlite_master m JOIN pragma_foreign_key_check(m.name) f WHERE m.type='table'",
        "c|c|1|p|0\n",
        "",
    ),
    ("SELECT * FROM pragma_foreign_key_check('zz')", "", "?"),
    ("SELECT * FROM pragma_foreign_key_check(NULL,'zz')", "", "?"),
    (
        "CREATE TEMP TABLE x(a);SELECT name FROM temp.pragma_table_info('x')",
        "a\n",
        "",
    ),
    (
        "CREATE TABLE x(a,b);SELECT name FROM temp.pragma_table_info('x')",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE x(a,b);SELECT name FROM zzz.pragma_table_info('x')",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);CREATE TABLE x(b,c);SELECT name FROM pragma_table_info('x','temp')",
        "a\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);CREATE TABLE x(b,c);SELECT name FROM pragma_table_info('x','main')",
        "b\nc\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);CREATE TABLE x(b,c);SELECT name FROM pragma_table_info('x')",
        "a\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);INSERT INTO x VALUES('x');SELECT x.a,p.name FROM x, pragma_table_info(x.a) p",
        "x|a\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);INSERT INTO x VALUES('x');SELECT x.a,p.name FROM x, pragma_table_info('x') p",
        "x|a\n",
        "",
    ),
    (
        "CREATE TEMP TABLE x(a);SELECT name FROM pragma_table_info WHERE arg='x'",
        "a\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS aux;CREATE TABLE aux.o(p,q);SELECT name FROM pragma_table_info('o')",
        "p\nq\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS aux;CREATE TABLE aux.o(p,q);SELECT name FROM pragma_table_info('o','aux')",
        "p\nq\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS aux;CREATE TABLE aux.o(p,q);SELECT m.name,p.name FROM aux.sqlite_master m, pragma_table_info(m.name,'aux') p",
        "o|p\no|q\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS aux;CREATE TABLE aux.o(p,q);SELECT d.name,p.page_count FROM pragma_database_list d, pragma_page_count(d.name) p",
        "main|0\naux|2\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS aux;CREATE TABLE aux.o(p,q);SELECT name FROM pragma_table_info('o','zz')",
        "",
        "?",
    ),
    ("SELECT schema,* FROM pragma_page_count('main')", "|0\n", ""),
    (
        "SELECT * FROM pragma_page_count WHERE schema='main'",
        "0\n",
        "",
    ),
    ("SELECT schema,* FROM pragma_page_count", "|0\n", ""),
    ("SELECT * FROM pragma_page_count('temp')", "0\n", ""),
    (
        "CREATE TABLE t(a,b);CREATE INDEX i ON t(a);INSERT INTO t VALUES(1,2);SELECT * FROM pragma_optimize(-1)",
        "ANALYZE \"main\".\"t\"\n",
        "",
    ),
    ("SELECT * FROM pragma_optimize", "", ""),
    (
        "CREATE TABLE t(a,b);SELECT * FROM pragma_optimize(16)",
        "",
        "",
    ),
    ("SELECT * FROM pragma_table_info(1.5)", "", ""),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info(x'74')",
        "a\nb\n",
        "",
    ),
    ("SELECT * FROM pragma_table_info(NULL)", "", ""),
    (
        "SELECT * FROM pragma_nosuch",
        "",
        "no such table: pragma_nosuch",
    ),
    (
        "SELECT * FROM pragma_wal_checkpoint",
        "",
        "no such table: pragma_wal_checkpoint",
    ),
    ("SELECT * FROM pragma_table_info('t','main',3)", "", "?"),
    ("SELECT * FROM pragma_user_version(1)", "", "?"),
    (
        "CREATE TABLE t(a,b);EXPLAIN QUERY PLAN SELECT m.name,p.name FROM sqlite_master m JOIN pragma_table_info(m.name) p",
        "QUERY PLAN\n|--SCAN m\n`--SCAN p VIRTUAL TABLE INDEX 0:\n",
        "",
    ),
    (
        "EXPLAIN QUERY PLAN SELECT * FROM pragma_table_info('t')",
        "QUERY PLAN\n`--SCAN pragma_table_info VIRTUAL TABLE INDEX 0:\n",
        "",
    ),
    (
        "EXPLAIN QUERY PLAN SELECT * FROM pragma_table_info('t') ORDER BY name",
        "QUERY PLAN\n|--SCAN pragma_table_info VIRTUAL TABLE INDEX 0:\n`--USE TEMP B-TREE FOR ORDER BY\n",
        "",
    ),
    (
        "EXPLAIN QUERY PLAN SELECT * FROM pragma_user_version",
        "QUERY PLAN\n`--SCAN pragma_user_version VIRTUAL TABLE INDEX 0:\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE VIEW v AS SELECT a FROM t;SELECT l.name,i.name FROM pragma_table_list l JOIN pragma_table_xinfo(l.name) i WHERE l.schema='main' ORDER BY 1,2",
        "sqlite_schema|name\nsqlite_schema|rootpage\nsqlite_schema|sql\nsqlite_schema|tbl_name\nsqlite_schema|type\nt|a\nt|b\nv|a\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT m.name,p.name FROM sqlite_master m LEFT JOIN pragma_index_list(m.name) p",
        "t|\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE u(a);SELECT name FROM sqlite_master m WHERE EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='b')",
        "t\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE u(a);SELECT name,(SELECT group_concat(name) FROM pragma_table_info(m.name)) FROM sqlite_master m",
        "t|a,b\nu|a\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TEMP VIEW v AS SELECT m.name n,p.name FROM sqlite_master m, pragma_table_info(m.name) p;SELECT * FROM v",
        "t|a\nt|b\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TEMP VIEW v AS SELECT name FROM pragma_table_info('t');SELECT * FROM v",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);WITH c AS (SELECT 't' n) SELECT p.name FROM c, pragma_table_info(c.n) p",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE z(q);INSERT INTO z SELECT p.name FROM sqlite_master m, pragma_table_info(m.name) p;SELECT * FROM z",
        "a\nb\nq\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TEMP TABLE z(q);INSERT INTO z SELECT p.name FROM sqlite_master m, pragma_table_info(m.name) p;SELECT * FROM z",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TEMP TABLE z(q);INSERT INTO z SELECT name FROM pragma_table_info('z');SELECT * FROM z",
        "q\n",
        "",
    ),
    (
        "CREATE TEMP TABLE z(q);INSERT INTO z SELECT name FROM pragma_table_info WHERE arg='z';SELECT * FROM z",
        "q\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE z AS SELECT p.* FROM sqlite_master m, pragma_table_info(m.name) p;SELECT * FROM z;SELECT sql FROM sqlite_master",
        "0|a||0||0\n1|b||0||0\nCREATE TABLE t(a,b)\nCREATE TABLE z(\n  cid,\n  name,\n  type,\n  \"notnull\",\n  dflt_value,\n  pk\n)\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TEMP TABLE z AS SELECT p.name FROM sqlite_master m, pragma_table_info(m.name) p;SELECT * FROM z",
        "a\nb\n",
        "",
    ),
    (
        "PRAGMA table_xinfo(pragma_table_info)",
        "0|cid||0||0|0\n1|name||0||0|0\n2|type||0||0|0\n3|notnull||0||0|0\n4|dflt_value||0||0|0\n5|pk||0||0|0\n6|arg||0||0|1\n7|schema||0||0|1\n",
        "",
    ),
    (
        "PRAGMA table_xinfo(pragma_page_count)",
        "0|page_count||0||0|0\n1|schema||0||0|1\n",
        "",
    ),
    (
        "CREATE TABLE p(a PRIMARY KEY);CREATE TABLE c(b REFERENCES p);SELECT m.name, f.\"table\", f.\"from\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f",
        "c|p|b\n",
        "",
    ),
    ("SELECT * FROM pragma_journal_mode", "memory\n", ""),
    ("SELECT * FROM pragma_defer_foreign_keys", "0\n", ""),
    (
        "CREATE TABLE t(a,b);SELECT name FROM pragma_table_info('t') WHERE arg LIKE 't'",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE \"12\"(a,b);SELECT name,typeof(arg) FROM pragma_table_info(12)",
        "a|text\nb|text\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT arg FROM pragma_table_info('t')",
        "t\nt\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT pragma_table_info.name FROM pragma_table_info('t')",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT main.pragma_table_info.name FROM pragma_table_info('t')",
        "a\nb\n",
        "",
    ),
    (
        "SELECT name FROM pragma_function_list WHERE name='abs'",
        "abs\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT m.name,c.* FROM sqlite_master m, pragma_integrity_check(m.name) c",
        "t|ok\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);BEGIN;SELECT count(*) FROM pragma_table_info('t');DROP TABLE t;COMMIT;SELECT count(*) FROM pragma_table_info('t')",
        "2\n0\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);CREATE TABLE l(x);CREATE TEMP TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO l SELECT name FROM pragma_table_info('t'); END;INSERT INTO t VALUES(1,2);SELECT * FROM l",
        "a\nb\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT m.name,p.name FROM pragma_table_info('t') p RIGHT JOIN sqlite_master m ON p.name=m.name",
        "t|\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b);SELECT m.name,p.name FROM sqlite_master m RIGHT JOIN pragma_table_info('t') p",
        "t|a\nt|b\n",
        "",
    ),
    (
        "CREATE TABLE t(a);INSERT INTO t VALUES(3);SELECT * FROM json_each(t.a), t",
        "|3|integer|3|0||$|$|3\n",
        "",
    ),
    (
        "CREATE TABLE t(a);INSERT INTO t VALUES('t');SELECT c.integrity_check FROM pragma_integrity_check(t.a) c, t",
        "ok\n",
        "",
    ),
    (
        "CREATE TABLE t(a);INSERT INTO t VALUES('t');SELECT p.name FROM t, pragma_table_info(t.a) p",
        "a\n",
        "",
    ),
    (
        "CREATE TABLE t(a);INSERT INTO t VALUES('t');SELECT p.name FROM pragma_table_info p, t WHERE p.arg=t.a",
        "a\n",
        "",
    ),
];

#[test]
fn table_functions_match_the_pin() {
    check(&[], TABLE_FUNCTIONS);
}

/// The settings read, written and reported.
const SETTINGS: &[Probe] = &[
    (
        "PRAGMA automatic_index; PRAGMA count_changes; PRAGMA empty_result_callbacks; PRAGMA full_column_names; PRAGMA short_column_names; PRAGMA fullfsync; PRAGMA checkpoint_fullfsync; PRAGMA legacy_alter_table; PRAGMA read_uncommitted; PRAGMA reverse_unordered_selects;",
        "1\n0\n0\n0\n1\n0\n0\n0\n0\n0\n",
        "",
    ),
    (
        "PRAGMA automatic_index=0; PRAGMA automatic_index; PRAGMA fullfsync=yes; PRAGMA fullfsync; PRAGMA temp.fullfsync=0; PRAGMA fullfsync; PRAGMA read_uncommitted(on); PRAGMA main.read_uncommitted; PRAGMA fullfsync=256; PRAGMA fullfsync; PRAGMA fullfsync=bogus; PRAGMA fullfsync;",
        "0\n1\n0\n1\n1\n0\n",
        "",
    ),
    ("PRAGMA zz.fullfsync;", "", "?"),
    (
        "SELECT * FROM pragma_automatic_index; SELECT * FROM pragma_threads; SELECT * FROM pragma_cache_spill; SELECT * FROM pragma_default_cache_size; SELECT * FROM pragma_soft_heap_limit; SELECT cache_size FROM pragma_default_cache_size('main');",
        "1\n0\n483\n-2000\n0\n-2000\n",
        "",
    ),
    (
        "SELECT * FROM pragma_shrink_memory;",
        "",
        "no such table: pragma_shrink_memory",
    ),
    (
        "SELECT * FROM pragma_temp_store_directory;",
        "",
        "no such table: pragma_temp_store_directory",
    ),
    (
        "PRAGMA cache_spill; PRAGMA cache_spill=100; PRAGMA cache_spill; PRAGMA cache_spill=1000; PRAGMA cache_spill; PRAGMA cache_spill=off; PRAGMA cache_spill; PRAGMA cache_spill=on; PRAGMA cache_spill; PRAGMA cache_spill=-5; PRAGMA cache_spill; PRAGMA cache_spill=-90000; PRAGMA cache_spill;",
        "483\n483\n1000\n0\n1000\n483\n21776\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS x; PRAGMA x.cache_spill=2000; PRAGMA x.cache_spill; PRAGMA cache_spill; PRAGMA x.cache_spill=off; PRAGMA cache_spill;",
        "2000\n483\n0\n",
        "",
    ),
    (
        "PRAGMA default_cache_size; PRAGMA default_cache_size=-77; PRAGMA default_cache_size; PRAGMA cache_size; PRAGMA default_cache_size=abc; PRAGMA default_cache_size; PRAGMA cache_size;",
        "-2000\n77\n77\n-2000\n0\n",
        "",
    ),
    (
        "CREATE TABLE t(a); BEGIN; PRAGMA default_cache_size=300; ROLLBACK; PRAGMA default_cache_size; PRAGMA cache_size;",
        "-2000\n300\n",
        "",
    ),
    (
        "PRAGMA temp.default_cache_size; PRAGMA temp.default_cache_size=5; PRAGMA temp.default_cache_size; PRAGMA default_cache_size;",
        "-2000\n5\n-2000\n",
        "",
    ),
    (
        "PRAGMA soft_heap_limit; PRAGMA soft_heap_limit=1000; PRAGMA soft_heap_limit; PRAGMA soft_heap_limit=-1; PRAGMA soft_heap_limit=0; PRAGMA soft_heap_limit='0x10';",
        "0\n1000\n1000\n1000\n0\n16\n",
        "",
    ),
    (
        "PRAGMA hard_heap_limit; PRAGMA hard_heap_limit=90000000; PRAGMA soft_heap_limit; PRAGMA soft_heap_limit=0; PRAGMA soft_heap_limit=99000000; PRAGMA hard_heap_limit=0; PRAGMA hard_heap_limit=95000000; PRAGMA hard_heap_limit=80000000; PRAGMA soft_heap_limit;",
        "0\n90000000\n90000000\n90000000\n90000000\n90000000\n90000000\n80000000\n80000000\n",
        "",
    ),
    (
        "PRAGMA threads; PRAGMA threads=4; PRAGMA threads;",
        "0\n0\n0\n",
        "",
    ),
    (
        "PRAGMA shrink_memory; PRAGMA shrink_memory=1; PRAGMA main.shrink_memory;",
        "",
        "",
    ),
    (
        "PRAGMA temp_store_directory='/nonexistent/x';",
        "",
        "not a writable directory",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a UNIQUE,b); INSERT INTO t VALUES(1,2),(3,4); INSERT INTO t VALUES(1,9) ON CONFLICT(a) DO UPDATE SET b=excluded.b; INSERT OR IGNORE INTO t VALUES(1,1),(7,7); INSERT OR REPLACE INTO t VALUES(1,1); UPDATE t SET b=0; UPDATE t SET b=0 WHERE a=99; DELETE FROM t WHERE a>2; DELETE FROM t; SELECT changes();",
        "2\n0\n1\n1\n3\n0\n2\n1\n1\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); CREATE TABLE u(a); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u VALUES(new.a),(2); UPDATE u SET a=1; END; INSERT INTO t VALUES(1,2),(3,4); INSERT INTO t SELECT a,b FROM t; SELECT count(*) FROM u;",
        "2\n2\n8\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,2),(3,4); CREATE TRIGGER tr BEFORE DELETE ON t WHEN old.a=1 BEGIN SELECT RAISE(IGNORE); END; DELETE FROM t; SELECT * FROM t;",
        "2\n2\n1|2\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); CREATE VIEW v AS SELECT * FROM t; CREATE TRIGGER ti INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES(new.a,new.b); END; CREATE TRIGGER tu INSTEAD OF UPDATE ON v BEGIN UPDATE t SET b=new.b WHERE a=old.a; END; CREATE TRIGGER td INSTEAD OF DELETE ON v BEGIN DELETE FROM t WHERE a=old.a; END; INSERT INTO v VALUES(1,2),(3,4); UPDATE v SET b=9; DELETE FROM v WHERE a=1; SELECT * FROM t;",
        "2\n2\n1\n3|9\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,2) RETURNING a; UPDATE t SET b=1 RETURNING b; DELETE FROM t RETURNING *;",
        "1\n1\n1|1\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TEMP TABLE t(a,b); INSERT INTO t VALUES(1,2),(2,3); ATTACH ':memory:' AS x; CREATE TABLE x.y(a); INSERT INTO x.y SELECT a FROM t; UPDATE x.y SET a=2; DELETE FROM x.y; CREATE TABLE m(a); INSERT INTO m SELECT a FROM t; INSERT INTO t SELECT a,a FROM m; INSERT INTO x.y SELECT a FROM m;",
        "2\n2\n2\n2\n2\n2\n2\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE p(a PRIMARY KEY); CREATE TABLE c(a REFERENCES p ON DELETE CASCADE); PRAGMA foreign_keys=1; INSERT INTO p VALUES(1),(2); INSERT INTO c VALUES(1),(1); DELETE FROM p WHERE a=1; SELECT count(*) FROM c;",
        "2\n2\n1\n0\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); WITH q AS (SELECT 1 x UNION SELECT 2) INSERT INTO t SELECT x,x FROM q; CREATE TABLE z AS SELECT * FROM t; UPDATE t SET a=q.b FROM z q WHERE q.a=t.a; EXPLAIN QUERY PLAN DELETE FROM t WHERE a=1;",
        "2\n2\nQUERY PLAN\n`--SCAN t\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a PRIMARY KEY,b) WITHOUT ROWID; INSERT INTO t VALUES(1,2),(3,4); UPDATE t SET b=1; REPLACE INTO t VALUES(1,3); DELETE FROM t;",
        "2\n2\n1\n2\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE VIRTUAL TABLE r USING rtree(i,a,b); INSERT INTO r VALUES(1,2,3),(2,3,4); UPDATE r SET a=1; DELETE FROM r; CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a'),('b'); UPDATE f SET x='c'; DELETE FROM f WHERE x MATCH 'c';",
        "2\n2\n2\n2\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a UNIQUE); INSERT INTO t VALUES(1); INSERT INTO t VALUES(1);",
        "1\n",
        "UNIQUE constraint failed: t.a",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); CREATE TRIGGER tr AFTER DELETE ON t BEGIN DELETE FROM t WHERE a=old.a+1; END; DELETE FROM t; DROP TABLE t; ANALYZE;",
        "3\n3\n",
        "",
    ),
    (
        "PRAGMA count_changes=1; CREATE TABLE t(a); CREATE TEMP TABLE l(x); CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO l VALUES(new.a); UPDATE l SET x=x+1; END; INSERT INTO t VALUES(1),(2); SELECT * FROM l; CREATE TEMP TABLE k AS SELECT * FROM t; INSERT INTO k SELECT * FROM t; INSERT INTO k SELECT * FROM t WHERE 0;",
        "2\n3\n3\n2\n0\n",
        "",
    ),
];

#[test]
fn settings_match_the_pin() {
    check(&[], SETTINGS);
}

/// `reverse_unordered_selects`: every loop without an order to deliver
/// runs backwards.
const REVERSE_UNORDERED: &[Probe] = &[
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); SELECT * FROM t; SELECT a FROM t WHERE a>1; SELECT rowid FROM t LIMIT 1; SELECT (SELECT a FROM t); SELECT group_concat(a) FROM t; SELECT DISTINCT a FROM t; SELECT max(a),b FROM t; SELECT a FROM t ORDER BY a; SELECT a,count(*) FROM t GROUP BY a; SELECT DISTINCT rowid FROM t;",
        "3|3\n2|2\n1|1\n3\n2\n3\n3\n3,2,1\n1\n2\n3\n3|3\n1\n2\n3\n1|1\n2|1\n3|1\n3\n2\n1\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); CREATE INDEX i ON t(a); INSERT INTO t VALUES(3,1),(2,2),(1,3),(2,4); SELECT a FROM t; SELECT * FROM t WHERE a=2; SELECT * FROM t WHERE a>=2; SELECT * FROM t WHERE a IN (1,2); SELECT * FROM t WHERE a=1 OR a=2; SELECT * FROM t WHERE rowid IN (1,3); SELECT min(a) FROM t; SELECT a FROM t WHERE rowid>2; SELECT count(*) FROM t;",
        "3\n2\n2\n1\n2|4\n2|2\n3|1\n2|4\n2|2\n2|4\n2|2\n1|3\n2|4\n2|2\n1|3\n1|3\n3|1\n1\n2\n1\n4\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); CREATE TABLE u(c,d); INSERT INTO t VALUES(1,1),(2,2),(3,3); INSERT INTO u VALUES(1,'x'),(2,'y'),(2,'z'); SELECT * FROM t,u; SELECT * FROM t JOIN u ON a=c; SELECT * FROM t LEFT JOIN u ON a=c; SELECT * FROM t LEFT JOIN u ON a=c ORDER BY b; SELECT * FROM t FULL JOIN u ON a=c+1; SELECT * FROM t RIGHT JOIN u ON a=c+1;",
        "3|3|2|z\n3|3|2|y\n3|3|1|x\n2|2|2|z\n2|2|2|y\n2|2|1|x\n1|1|2|z\n1|1|2|y\n1|1|1|x\n2|2|2|z\n2|2|2|y\n1|1|1|x\n3|3||\n2|2|2|z\n2|2|2|y\n1|1|1|x\n1|1|1|x\n2|2|2|y\n2|2|2|z\n3|3||\n3|3|2|z\n3|3|2|y\n2|2|1|x\n1|1||\n3|3|2|z\n3|3|2|y\n2|2|1|x\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a PRIMARY KEY,b) WITHOUT ROWID; INSERT INTO t VALUES(1,1),(2,2),(3,3); SELECT * FROM t; SELECT * FROM t WHERE a<3; SELECT b FROM t WHERE b>1;",
        "3|3\n2|2\n1|1\n2|2\n1|1\n3\n2\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); SELECT * FROM (SELECT a FROM t); SELECT * FROM (SELECT a FROM t LIMIT 2); SELECT * FROM (SELECT a FROM t ORDER BY a LIMIT 2); SELECT * FROM t, (SELECT a x FROM t LIMIT 2); SELECT * FROM t, (SELECT a x FROM t ORDER BY 1 LIMIT 2); WITH q AS MATERIALIZED (SELECT a FROM t ORDER BY a) SELECT * FROM q; WITH q AS MATERIALIZED (SELECT a FROM t) SELECT * FROM q; WITH q AS (SELECT a FROM t LIMIT 2) SELECT * FROM q x, q y;",
        "3\n2\n1\n3\n2\n1\n2\n3|3|3\n2|2|3\n1|1|3\n3|3|2\n2|2|2\n1|1|2\n3|3|1\n2|2|1\n1|1|1\n3|3|2\n2|2|2\n1|1|2\n1\n2\n3\n1\n2\n3\n2|2\n2|3\n3|2\n3|3\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); SELECT a FROM t UNION ALL SELECT b*10 FROM t; SELECT a FROM t UNION SELECT b*10 FROM t; SELECT a FROM t EXCEPT SELECT 2; VALUES(1),(2); SELECT * FROM (VALUES(1),(2)); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<4) SELECT * FROM c;",
        "3\n2\n1\n30\n20\n10\n1\n2\n3\n10\n20\n30\n1\n3\n1\n2\n1\n2\n1\n2\n3\n4\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); CREATE TABLE l(x); CREATE TRIGGER tr AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(old.a); END; CREATE TRIGGER tr2 AFTER DELETE ON t BEGIN INSERT INTO l VALUES(old.a*10); END; UPDATE t SET b=5; DELETE FROM t; SELECT * FROM l ORDER BY rowid; SELECT * FROM l;",
        "1\n2\n3\n10\n20\n30\n30\n20\n10\n3\n2\n1\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); UPDATE t SET b=0 RETURNING a; DELETE FROM t RETURNING a;",
        "1\n2\n3\n1\n2\n3\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TEMP TABLE t(a,b); INSERT INTO t VALUES(1,1),(2,2),(3,3); SELECT * FROM t; CREATE TABLE u(c); INSERT INTO u VALUES(1),(2); SELECT * FROM t,u; SELECT * FROM u,t; ATTACH ':memory:' AS x; CREATE TABLE x.y(a); INSERT INTO x.y VALUES(1),(2); SELECT * FROM x.y; SELECT * FROM x.y, u;",
        "3|3\n2|2\n1|1\n3|3|2\n3|3|1\n2|2|2\n2|2|1\n1|1|2\n1|1|1\n2|3|3\n2|2|2\n2|1|1\n1|3|3\n1|2|2\n1|1|1\n2\n1\n2|2\n2|1\n1|2\n1|1\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; SELECT value FROM json_each('[1,2,3]'); CREATE TABLE t(a); INSERT INTO t VALUES('[1,2]'),('[3,4]'); SELECT value FROM t, json_each(t.a); SELECT name FROM sqlite_master; CREATE VIEW v AS SELECT a FROM t; SELECT * FROM v; SELECT row_number() OVER (), a FROM t; SELECT row_number() OVER (ORDER BY a), a FROM t; SELECT EXISTS(SELECT 1 FROM t);",
        "1\n2\n3\n3\n4\n1\n2\nt\n[3,4]\n[1,2]\n1|[3,4]\n2|[1,2]\n1|[1,2]\n2|[3,4]\n1\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE t(a,b); CREATE INDEX i ON t(b); INSERT INTO t VALUES(1,1),(2,1),(3,2); CREATE TABLE l(x); CREATE TRIGGER tr AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(old.a); END; UPDATE t SET a=a+10 WHERE b=1; SELECT * FROM l ORDER BY rowid; UPDATE t SET b=b+1; SELECT * FROM l ORDER BY rowid; SELECT * FROM sqlite_schema;",
        "1\n2\n1\n2\n11\n12\n3\ntrigger|tr|t|0|CREATE TRIGGER tr AFTER UPDATE ON t BEGIN INSERT INTO l VALUES(old.a); END\ntable|l|l|4|CREATE TABLE l(x)\nindex|i|t|3|CREATE INDEX i ON t(b)\ntable|t|t|2|CREATE TABLE t(a,b)\n",
        "",
    ),
    (
        "PRAGMA reverse_unordered_selects=1; CREATE TABLE a(x,y); CREATE TABLE b(x,z); INSERT INTO a VALUES(1,1),(1,2),(2,3); INSERT INTO b VALUES(1,1),(1,2),(2,3),(2,4); CREATE INDEX bx ON b(x); SELECT * FROM a,b WHERE a.x=b.x; SELECT * FROM a,b WHERE a.x=b.x AND z IN (1,2,4); SELECT count(*), group_concat(z) FROM a,b WHERE a.x=b.x; SELECT DISTINCT a.x FROM a,b; SELECT max(z) FROM a,b;",
        "2|3|2|4\n2|3|2|3\n1|2|1|2\n1|2|1|1\n1|1|1|2\n1|1|1|1\n2|3|2|4\n1|2|1|2\n1|2|1|1\n1|1|1|2\n1|1|1|1\n6|4,3,2,1,2,1\n1\n2\n4\n",
        "",
    ),
    (
        "PRAGMA automatic_index=0; CREATE TABLE a(x,y); CREATE TABLE b(x,z); EXPLAIN QUERY PLAN SELECT * FROM a,b WHERE a.x=b.x; EXPLAIN QUERY PLAN SELECT * FROM a LEFT JOIN b ON a.x=b.x; EXPLAIN QUERY PLAN SELECT * FROM a, (SELECT x FROM b LIMIT 3) q WHERE a.x=q.x; INSERT INTO a VALUES(1,1),(2,2); INSERT INTO b VALUES(2,1),(1,2); SELECT * FROM a,b WHERE a.x=b.x; PRAGMA automatic_index=1; EXPLAIN QUERY PLAN SELECT * FROM a,b WHERE a.x=b.x;",
        "QUERY PLAN\n|--SCAN a\n`--SCAN b\nQUERY PLAN\n|--SCAN a\n`--SCAN b LEFT-JOIN\nQUERY PLAN\n|--CO-ROUTINE q\n|  `--SCAN b\n|--SCAN q\n`--SCAN a\n1|1|1|2\n2|2|2|1\nQUERY PLAN\n|--SCAN a\n|--BLOOM FILTER ON b (x=?)\n`--SEARCH b USING AUTOMATIC COVERING INDEX (x=?)\n",
        "",
    ),
];

#[test]
fn reverse_unordered_match_the_pin() {
    check(&[], REVERSE_UNORDERED);
}

/// `legacy_alter_table`: what a rename leaves alone.
const LEGACY_ALTER: &[Probe] = &[
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a CHECK(t.a>0), b REFERENCES t(a)); CREATE INDEX i ON t(a) WHERE t.b>1; CREATE VIEW v AS SELECT a FROM t; CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u SELECT * FROM t; END; CREATE TABLE c(x REFERENCES t); ALTER TABLE t RENAME TO n; SELECT type,name,tbl_name,sql FROM sqlite_schema;",
        "",
        "?",
    ),
    (
        "PRAGMA legacy_alter_table=1; PRAGMA foreign_keys=1; CREATE TABLE t(a, b REFERENCES t(a)); CREATE TABLE c(x REFERENCES t); ALTER TABLE t RENAME TO n; SELECT sql FROM sqlite_schema;",
        "CREATE TABLE \"n\"(a, b REFERENCES \"n\"(a))\nCREATE TABLE c(x REFERENCES \"n\")\n",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM nope; ALTER TABLE t RENAME TO n;",
        "",
        "?",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM nope; ALTER TABLE t RENAME TO n; SELECT sql FROM sqlite_schema; ALTER TABLE n RENAME COLUMN a TO b; SELECT sql FROM sqlite_schema;",
        "CREATE TABLE \"n\"(a)\nCREATE VIEW v AS SELECT a FROM nope\n",
        "?",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a,z); CREATE VIEW v AS SELECT a FROM t; ALTER TABLE t RENAME COLUMN a TO b; SELECT sql FROM sqlite_schema; ALTER TABLE t DROP COLUMN b; SELECT sql FROM sqlite_schema;",
        "CREATE TABLE t(b,z)\nCREATE VIEW v AS SELECT b FROM t\nCREATE TABLE t(z)\nCREATE VIEW v AS SELECT b FROM t\n",
        "",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a); CREATE TEMP VIEW v AS SELECT a FROM t; ALTER TABLE t RENAME TO n; SELECT sql FROM sqlite_temp_schema; SELECT * FROM v;",
        "CREATE VIEW v AS SELECT a FROM t\n",
        "no such table: t",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TEMP TABLE t(a); CREATE TEMP VIEW v AS SELECT a FROM t; ALTER TABLE t RENAME TO n; SELECT sql FROM sqlite_temp_schema;",
        "CREATE TABLE \"n\"(a)\nCREATE VIEW v AS SELECT a FROM t\n",
        "",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a CHECK(a>0), b REFERENCES t(a)); CREATE INDEX i ON t(a) WHERE b>1; CREATE VIEW v AS SELECT a FROM t; CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u SELECT * FROM t; END; CREATE TABLE c(x REFERENCES t); ALTER TABLE t RENAME TO n; SELECT type,name,tbl_name,sql FROM sqlite_schema;",
        "table|n|n|CREATE TABLE \"n\"(a CHECK(a>0), b REFERENCES t(a))\nindex|i|n|CREATE INDEX i ON \"n\"(a) WHERE b>1\nview|v|v|CREATE VIEW v AS SELECT a FROM t\ntrigger|tr|n|CREATE TRIGGER tr AFTER INSERT ON \"n\" BEGIN INSERT INTO u SELECT * FROM t; END\ntable|c|c|CREATE TABLE c(x REFERENCES t)\n",
        "",
    ),
    (
        "PRAGMA legacy_alter_table=1; CREATE TABLE t(a,b); CREATE INDEX i ON t(a) WHERE t.b>1; ALTER TABLE t RENAME TO n;",
        "",
        "?",
    ),
];

#[test]
fn legacy_alter_match_the_pin() {
    check(&[], LEGACY_ALTER);
}

/// `trusted_schema`, off in the shell: what views, triggers, CHECKs and
/// DEFAULTs may not use, and what no non-TEMP one may.
const TRUSTED_SCHEMA: &[Probe] = &[
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM pragma_table_info('t'); SELECT 1; SELECT * FROM v;",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); PRAGMA trusted_schema=1; SELECT * FROM v; PRAGMA trusted_schema=0; SELECT * FROM v;",
        "a\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE TEMP VIEW v AS SELECT name FROM pragma_table_info('t'); SELECT * FROM v;",
        "a\n",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE TABLE l(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO l SELECT name FROM pragma_table_info('t'); END; SELECT 5; INSERT INTO t VALUES(1);",
        "5\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE TABLE l(x); CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO l SELECT name FROM pragma_table_info('t'); END; INSERT INTO t VALUES(1); SELECT * FROM l;",
        "a\n",
        "",
    ),
    (
        "CREATE VIEW v AS SELECT * FROM dbstat; PRAGMA trusted_schema=1; SELECT 1; SELECT * FROM v;",
        "1\n",
        "unsafe use of virtual table \"dbstat\"",
    ),
    (
        "CREATE TEMP VIEW v AS SELECT name FROM dbstat; SELECT * FROM v;",
        "",
        "",
    ),
    (
        "CREATE VIEW v AS SELECT value FROM json_each('[1,2]'); SELECT * FROM v;",
        "1\n2\n",
        "",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW v AS SELECT x FROM f; SELECT * FROM v; CREATE VIEW w AS SELECT x FROM f WHERE f MATCH 'a'; SELECT * FROM w;",
        "a b\n",
        "unsafe use of MATCH()",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW w AS SELECT x FROM f WHERE f MATCH 'a' ORDER BY rank; SELECT * FROM w; CREATE VIEW w2 AS SELECT x FROM f('a'); SELECT * FROM w2;",
        "",
        "unsafe use of MATCH()",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW w AS SELECT highlight(f,0,'[',']') FROM f WHERE f MATCH 'a'; SELECT 1; SELECT * FROM w;",
        "1\n",
        "unsafe use of highlight()",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW w AS SELECT bm25(f) FROM f; SELECT 1; SELECT * FROM w;",
        "1\n",
        "unsafe use of bm25()",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIRTUAL TABLE fv USING fts5vocab(f,row); CREATE VIEW w AS SELECT term FROM fv; SELECT * FROM w;",
        "",
        "unsafe use of virtual table \"fv\"",
    ),
    (
        "CREATE VIRTUAL TABLE r USING rtree(i,a,b); INSERT INTO r VALUES(1,2,3); CREATE VIEW v AS SELECT * FROM r; SELECT * FROM v; CREATE VIEW w AS SELECT rtreecheck('r'); SELECT 7; SELECT * FROM w;",
        "1|2.0|3.0\n7\n",
        "unsafe use of rtreecheck()",
    ),
    (
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(5); CREATE VIEW v AS SELECT median(a) FROM t; SELECT 7; SELECT * FROM v;",
        "7\n",
        "unsafe use of median()",
    ),
    (
        "CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(5); CREATE VIEW v AS SELECT MEDIAN(a) m FROM t; PRAGMA trusted_schema=1; SELECT * FROM v; SELECT median(a) FROM t; SELECT * FROM t WHERE a<(SELECT m FROM v);",
        "2.0\n2.0\n1\n",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE TABLE l(x); CREATE TRIGGER tr AFTER INSERT ON t WHEN (SELECT count(*) FROM pragma_table_info('t'))>0 BEGIN INSERT INTO l VALUES(1); END; SELECT 5; INSERT INTO t VALUES(1);",
        "5\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); SELECT 1; PRAGMA table_info(v);",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); SELECT name,ncol FROM pragma_table_list WHERE name='v';",
        "v|0\n",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); CREATE VIEW w AS SELECT * FROM v; SELECT 1; SELECT * FROM w;",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); ALTER TABLE t RENAME TO u; SELECT sql FROM sqlite_schema;",
        "",
        "?",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1 IN pragma_table_list; SELECT 3; SELECT * FROM v;",
        "3\n",
        "unsafe use of virtual table \"pragma_table_list\"",
    ),
    (
        "ATTACH ':memory:' AS x; CREATE TABLE x.t(a); CREATE VIEW x.v AS SELECT name FROM pragma_table_info('t'); SELECT 1; SELECT * FROM x.v;",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM pragma_table_info('t'); SELECT 1; EXPLAIN QUERY PLAN SELECT * FROM v;",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE TABLE t(a); INSERT INTO t VALUES(1); CREATE VIEW v AS SELECT a FROM t WHERE 0 AND a=(SELECT median(a) FROM t); SELECT 1; SELECT * FROM v;",
        "1\n",
        "",
    ),
    (
        "CREATE TABLE t(a); INSERT INTO t VALUES(1); CREATE TRIGGER tr AFTER UPDATE ON t BEGIN UPDATE t SET a=(SELECT percentile(a,50) FROM t); END; SELECT 4; UPDATE t SET a=2;",
        "4\n",
        "unsafe use of percentile()",
    ),
    (
        "CREATE TABLE t(a, b DEFAULT (rtreecheck('x'))); SELECT 1; INSERT INTO t(a) VALUES(1);",
        "1\n",
        "unsafe use of rtreecheck()",
    ),
    (
        "CREATE TABLE t(a CHECK(rtreecheck('x')='ok')); SELECT 1; INSERT INTO t(a) VALUES(1);",
        "",
        "unsafe use of rtreecheck()",
    ),
    (
        "CREATE TABLE t(a, b AS (rtreenode(2,a))); SELECT 1;",
        "",
        "?",
    ),
    (
        "CREATE TABLE t(a); CREATE INDEX i ON t(rtreedepth(a)); SELECT 1;",
        "",
        "?",
    ),
    (
        "CREATE TABLE t(a); SELECT median(a) FROM t; SELECT name FROM pragma_table_info('t'); SELECT count(*)>0 FROM dbstat; WITH q AS (SELECT name FROM pragma_table_info('t')) SELECT * FROM q; SELECT * FROM (SELECT median(a) FROM t);",
        "\na\n1\na\n\n",
        "",
    ),
    (
        "CREATE TABLE t(a, b AS (rtreenode(2,a))); INSERT INTO t(a) VALUES(x'00'); SELECT 1;",
        "",
        "?",
    ),
    (
        "PRAGMA trusted_schema=1; CREATE TABLE t(a, b AS (rtreenode(2,a))); INSERT INTO t(a) VALUES(x'00000000'); SELECT quote(b) FROM t; PRAGMA trusted_schema=0; SELECT a FROM t; SELECT 1; INSERT INTO t(a) VALUES(1);",
        "",
        "non-deterministic functions prohibited in generated columns",
    ),
    (
        "PRAGMA trusted_schema=1; CREATE TABLE t(a, b AS (rtreenode(2,a))); INSERT INTO t(a) VALUES(x'00000000'); PRAGMA trusted_schema=0; SELECT b FROM t;",
        "",
        "non-deterministic functions prohibited in generated columns",
    ),
    (
        "PRAGMA trusted_schema=1; CREATE TABLE t(a CHECK(rtreenode(2,a) is not 1)); INSERT INTO t(a) VALUES(x'00000000'); PRAGMA trusted_schema=0; SELECT hex(a) FROM t; INSERT INTO t VALUES(2);",
        "00000000\n",
        "unsafe use of rtreenode()",
    ),
    (
        "PRAGMA trusted_schema=1; CREATE TABLE t(a); CREATE INDEX i ON t(rtreenode(2,a)); INSERT INTO t(a) VALUES(x'00000000'); PRAGMA trusted_schema=0; SELECT hex(a) FROM t; INSERT INTO t VALUES(2);",
        "",
        "?",
    ),
    (
        "PRAGMA trusted_schema=1; CREATE TABLE t(a); CREATE INDEX i ON t(a) WHERE rtreenode(2,a) is null; INSERT INTO t(a) VALUES(x'00000000'); PRAGMA trusted_schema=0; SELECT hex(a) FROM t; INSERT INTO t VALUES(2);",
        "",
        "?",
    ),
    (
        "CREATE TABLE t(a); CREATE INDEX i ON t(a) WHERE rtreenode(2,a) is null;",
        "",
        "?",
    ),
    (
        "CREATE TEMP TABLE t(a, b AS (rtreenode(2,a))); SELECT 1;",
        "",
        "non-deterministic functions prohibited in generated columns",
    ),
    (
        "CREATE TEMP TABLE t(a CHECK(rtreenode(2,a) is null), c DEFAULT (rtreenode(2,1))); INSERT INTO t(a) VALUES(1); SELECT 1;",
        "1\n",
        "",
    ),
    (
        "CREATE TEMP TABLE t(a); CREATE INDEX temp.i ON t(rtreenode(2,a)); SELECT 1;",
        "",
        "?",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT name FROM pragma_table_info('t'); CREATE TEMP VIEW w AS SELECT * FROM v; SELECT 1; SELECT * FROM w;",
        "1\n",
        "unsafe use of virtual table \"pragma_table_info\"",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE VIEW w AS SELECT x FROM f WHERE f match 'a'; SELECT 1; SELECT * FROM w;",
        "1\n",
        "unsafe use of match()",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW w AS SELECT x FROM f('a'); SELECT * FROM w;",
        "a b\n",
        "",
    ),
    (
        "CREATE VIRTUAL TABLE f USING fts5(x); INSERT INTO f VALUES('a b'); CREATE VIEW w AS SELECT x FROM f WHERE f='a' ORDER BY rank; SELECT * FROM w;",
        "a b\n",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE VIRTUAL TABLE f USING fts5(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO f VALUES(new.a); DELETE FROM f WHERE x='q'; UPDATE f SET x='z'; END; INSERT INTO t VALUES('q'); SELECT * FROM f;",
        "",
        "",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM t; CREATE TRIGGER tr INSTEAD OF INSERT ON v BEGIN INSERT INTO t SELECT count(*) FROM pragma_table_list; END; SELECT 1; INSERT INTO v VALUES(1);",
        "1\n",
        "unsafe use of virtual table \"pragma_table_list\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS WITH pragma_x AS (SELECT 1), dbstat AS (SELECT 2 z) SELECT * FROM dbstat; SELECT * FROM v;",
        "2\n",
        "",
    ),
    (
        "CREATE TABLE dbstat(a); INSERT INTO dbstat VALUES(4); CREATE VIEW v AS SELECT * FROM dbstat; SELECT * FROM v;",
        "4\n",
        "",
    ),
    (
        "CREATE VIRTUAL TABLE d USING dbstat; CREATE VIEW v AS SELECT name FROM d; PRAGMA trusted_schema=1; SELECT 1; SELECT * FROM v;",
        "1\n",
        "unsafe use of virtual table \"d\"",
    ),
    (
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT * FROM t WHERE 1 IN (SELECT cid FROM pragma_table_info('t')); PRAGMA trusted_schema=1; SELECT 1; PRAGMA trusted_schema=0; CREATE VIEW q AS SELECT 1; SELECT 3; DELETE FROM v;",
        "1\n3\n",
        "?",
    ),
    (
        "CREATE TABLE t(a); CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT * FROM dbstat; END; PRAGMA trusted_schema=1; SELECT 1; INSERT INTO t VALUES(1);",
        "1\n",
        "unsafe use of virtual table \"dbstat\"",
    ),
];

#[test]
fn trusted_schema_match_the_pin() {
    check(&[], TRUSTED_SCHEMA);
}

/// `table_info` of TEMP views, `index_xinfo`'s collation names,
/// `REINDEX EXPRESSIONS`.
const DESCRIBE: &[Probe] = &[
    (
        "CREATE TABLE t(a);CREATE INDEX i ON t(a COLLATE nocase, a collate BINARY, a+1);PRAGMA index_xinfo(i)",
        "0|0|a|0|nocase|1\n1|0|a|0|BINARY|1\n2|-2||0|BINARY|1\n3|-1||0|BINARY|0\n",
        "",
    ),
    (
        "CREATE TABLE t(a COLLATE NoCase, b collate \"rtrim\");CREATE INDEX i ON t(a,b);PRAGMA index_xinfo(i); PRAGMA table_info(t); SELECT coll FROM pragma_index_xinfo('i')",
        "0|0|a|0|NoCase|1\n1|1|b|0|rtrim|1\n2|-1||0|BINARY|0\n0|a||0||0\n1|b||0||0\nNoCase\nrtrim\nBINARY\n",
        "",
    ),
    (
        "CREATE TABLE t(a COLLATE nocase PRIMARY KEY, b UNIQUE) WITHOUT ROWID;CREATE INDEX i ON t(b COLLATE Rtrim);PRAGMA index_xinfo(i); PRAGMA index_xinfo(sqlite_autoindex_t_1)",
        "0|1|b|0|Rtrim|1\n1|0|a|0|nocase|0\n0|0|a|0|nocase|1\n1|1|b|0|BINARY|0\n",
        "",
    ),
    (
        "CREATE TABLE t(a COLLATE nocase);CREATE INDEX i ON t((a||'x') COLLATE noCase);PRAGMA index_xinfo(i)",
        "0|-2||0|noCase|1\n1|-1||0|BINARY|0\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b int);CREATE TEMP VIEW v AS SELECT a,b FROM t;PRAGMA table_info(v)",
        "0|a|BLOB|0||0\n1|b|INT|0||0\n",
        "",
    ),
    (
        "CREATE TABLE t(a,b int);CREATE TEMP VIEW v AS SELECT a,b,a+1 c FROM t;PRAGMA temp.table_info(v); PRAGMA table_xinfo(v); SELECT name,ncol FROM pragma_table_list WHERE schema='temp'",
        "0|a|BLOB|0||0\n1|b|INT|0||0\n2|c||0||0\n0|a|BLOB|0||0|0\n1|b|INT|0||0|0\n2|c||0||0|0\nv|3\nsqlite_temp_schema|5\n",
        "",
    ),
    (
        "ATTACH ':memory:' AS x; CREATE TABLE x.t(a,b int);CREATE TEMP VIEW v AS SELECT * FROM x.t;PRAGMA table_info(v); PRAGMA main.table_info(v); SELECT 1;",
        "0|a|BLOB|0||0\n1|b|INT|0||0\n1\n",
        "",
    ),
    (
        "CREATE TEMP VIEW v AS SELECT * FROM nope; SELECT 1; PRAGMA table_info(v);",
        "1\n",
        "no such table: nope",
    ),
    (
        "CREATE TABLE t(a,b int); CREATE TEMP TABLE u(z text);CREATE TEMP VIEW v AS SELECT * FROM t,u;PRAGMA table_info(v)",
        "0|a|BLOB|0||0\n1|b|INT|0||0\n2|z|TEXT|0||0\n",
        "",
    ),
    (
        "CREATE TABLE t(a);CREATE INDEX i ON t(a+1);INSERT INTO t VALUES(1);REINDEX EXPRESSIONS;SELECT 1",
        "1\n",
        "",
    ),
    (
        "CREATE TABLE t(a);REINDEX expressions; CREATE TABLE expressions(b); REINDEX expressions; SELECT 2; REINDEX main.expressions; DROP TABLE expressions; REINDEX main.expressions;",
        "2\n",
        "unable to identify the object to be reindexed",
    ),
    (
        "CREATE TEMP TABLE t(a);CREATE INDEX temp.i ON t(a+1);INSERT INTO t VALUES(1);REINDEX EXPRESSIONS;SELECT 1; REINDEX expression;",
        "1\n",
        "unable to identify the object to be reindexed",
    ),
];

#[test]
fn describe_match_the_pin() {
    check(&[], DESCRIBE);
}

/// `full_column_names`, `short_column_names` and `count_changes`, with
/// the header line.
const COLUMN_NAMES: &[Probe] = &[
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); PRAGMA full_column_names=1; SELECT aa, x.b, x.rowid, aa+1, b c FROM t1 x; SELECT * FROM t1 x; SELECT x.* FROM t1 x; SELECT * FROM t1 x, t1 y; SELECT aa FROM (SELECT aa FROM t1) q; SELECT aa FROM (SELECT aa FROM t1);",
        "T1.Aa|T1.b|T1.rowid|aa+1|c\n1|2|1|2|2\nAa|b\n1|2\nAa|b\n1|2\nAa|b|Aa|b\n1|2|1|2\nq.aa\n1\n(subquery-1).aa\n1\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); PRAGMA full_column_names=1; PRAGMA short_column_names=0; SELECT aa, x.b, x.rowid, aa+1, b c FROM t1 x; SELECT * FROM t1 x; SELECT * FROM t1; SELECT x.* FROM t1 x; SELECT * FROM t1 x, t1 y;",
        "T1.Aa|T1.b|T1.rowid|aa+1|c\n1|2|1|2|2\nx.Aa|x.b\n1|2\nT1.Aa|T1.b\n1|2\nx.Aa|x.b\n1|2\nx.Aa|x.b|y.Aa|y.b\n1|2|1|2\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); PRAGMA short_column_names=0; SELECT aa, x.b, x.rowid, aa+1, b c, X . B FROM t1 x; SELECT * FROM t1 x; SELECT x.* FROM t1 x; SELECT aa FROM (SELECT aa FROM t1) q;",
        "aa|x.b|x.rowid|aa+1|c|X . B\n1|2|1|2|2|2\nAa|b\n1|2\nAa|b\n1|2\naa\n1\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); CREATE VIEW V1 AS SELECT aa, b FROM t1; PRAGMA full_column_names=1; PRAGMA short_column_names=0; SELECT * FROM v1; SELECT aa FROM v1; SELECT aa FROM v1 z; CREATE TABLE k AS SELECT aa, b+1 FROM t1; SELECT * FROM k; SELECT sql FROM sqlite_master; CREATE VIEW w AS SELECT aa, t1.b FROM t1; SELECT b FROM w;",
        "V1.Aa|V1.b\n1|2\nV1.Aa\n1\nV1.Aa\n1\nk.Aa|k.b+1\n1|3\nsqlite_master.sql\nCREATE TABLE T1(Aa,b)\nCREATE VIEW V1 AS SELECT aa, b FROM t1\nCREATE TABLE k(Aa,\"b+1\")\nw.b\n2\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa INTEGER PRIMARY KEY,b); INSERT INTO t1 VALUES(1,2); PRAGMA full_column_names=1; SELECT rowid, oid FROM t1; WITH q AS (SELECT aa FROM t1) SELECT aa FROM q; WITH q AS (SELECT aa FROM t1) SELECT aa FROM q r; SELECT value FROM json_each('[1]'); SELECT name FROM pragma_table_info('t1'); INSERT INTO t1 VALUES(5,6) RETURNING aa, b; SELECT aa FROM t1 UNION SELECT 9; SELECT b, count(*) FROM t1 GROUP BY b; SELECT max(b), aa FROM t1; SELECT aa, row_number() OVER () FROM t1;",
        "T1.Aa|T1.Aa\n1|1\nq.aa\n1\nq.aa\n1\njson_each.value\n1\npragma_table_info.name\nAa\nb\nT1.Aa|T1.b\n5|6\nT1.Aa\n1\n5\n9\nT1.b|count(*)\n2|1\n6|1\nmax(b)|T1.Aa\n6|5\nT1.Aa|row_number() OVER ()\n1|1\n5|2\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); PRAGMA count_changes=1; INSERT INTO t1 VALUES(1,2); UPDATE t1 SET b=1; DELETE FROM t1; WITH q AS (SELECT 1) INSERT INTO t1 SELECT 1,2 FROM q; CREATE TEMP TABLE z(a); INSERT INTO z VALUES(1); INSERT INTO z SELECT aa FROM t1; ATTACH ':memory:' AS x; CREATE TABLE x.zz(q); INSERT INTO zz VALUES(1); INSERT INTO zz SELECT aa FROM t1; UPDATE zz SET q=1;",
        "rows inserted\n1\nrows updated\n2\nrows deleted\n2\nrows inserted\n1\nrows inserted\n1\nrows inserted\n1\nrows inserted\n1\nrows inserted\n1\nrows updated\n2\n",
        "",
    ),
    (
        "PRAGMA busy_timeout; PRAGMA busy_timeout=5; SELECT * FROM pragma_busy_timeout; PRAGMA default_cache_size; PRAGMA default_cache_size=8; PRAGMA cache_size=9; PRAGMA user_version=8; PRAGMA cache_spill; PRAGMA threads; PRAGMA soft_heap_limit=1; PRAGMA hard_heap_limit; PRAGMA synchronous=1; PRAGMA page_size; PRAGMA journal_size_limit=4; SELECT * FROM pragma_default_cache_size; SELECT * FROM pragma_fullfsync;",
        "timeout\n0\ntimeout\n5\ntimeout\n5\ncache_size\n-2000\ncache_spill\n9\nthreads\n0\nsoft_heap_limit\n1\nhard_heap_limit\n0\npage_size\n4096\njournal_size_limit\n4\ncache_size\n8\nfullfsync\n0\n",
        "",
    ),
    (
        "CREATE TABLE T1(Aa,b); INSERT INTO t1 VALUES(1,2); PRAGMA full_column_names=1; PRAGMA short_column_names=0; CREATE TABLE k AS SELECT * FROM t1; SELECT sql FROM sqlite_schema; CREATE TABLE k2 AS SELECT * FROM (SELECT * FROM t1); SELECT sql FROM sqlite_schema; CREATE VIEW v AS SELECT * FROM t1; SELECT aa FROM v; SELECT * FROM t1 NATURAL JOIN k; SELECT * FROM t1 JOIN k USING(aa);",
        "sqlite_master.sql\nCREATE TABLE T1(Aa,b)\nCREATE TABLE k(Aa,b)\nsqlite_master.sql\nCREATE TABLE T1(Aa,b)\nCREATE TABLE k(Aa,b)\nCREATE TABLE k2(Aa,b)\nv.Aa\n1\nT1.Aa|T1.b\n1|2\nT1.Aa|T1.b|k.b\n1|2|2\n",
        "",
    ),
];

#[test]
fn column_names_match_the_pin() {
    check(&["-header"], COLUMN_NAMES);
}

/// `temp_store_directory`, which must name a writable directory.
#[cfg(unix)]
const TEMP_DIRECTORY: &[Probe] = &[
    (
        "PRAGMA temp_store_directory; PRAGMA temp_store_directory='/tmp'; PRAGMA temp_store_directory; PRAGMA temp_store_directory=''; PRAGMA temp_store_directory;",
        "/tmp\n",
        "",
    ),
    (
        "CREATE TEMP TABLE q(a); PRAGMA temp_store_directory='/tmp'; SELECT * FROM q;",
        "",
        "no such table: q",
    ),
    (
        "CREATE TEMP TABLE q(a); BEGIN; PRAGMA temp_store_directory='/tmp';",
        "",
        "temporary storage cannot be changed from within a transaction",
    ),
    (
        "CREATE TEMP TABLE q(a); PRAGMA temp_store=2; CREATE TEMP TABLE q(a); PRAGMA temp_store_directory='/tmp'; SELECT count(*) FROM q;",
        "0\n",
        "",
    ),
];

#[cfg(unix)]
#[test]
fn temp_directory_match_the_pin() {
    check(&[], TEMP_DIRECTORY);
}

/// `default_cache_size` is kept in the file: read back after a reopen,
/// by the other engine too, with `cache_size` starting from it.
#[test]
fn default_cache_size_is_stored_in_the_file() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("hipp-cli-v17-dcs");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let hipp = PathBuf::from(env!("CARGO_BIN_EXE_hipp"));
    let db = dir.join("t.db");
    let db = db.to_str().expect("utf8 path");
    let set = "CREATE TABLE t(a); PRAGMA default_cache_size=77; PRAGMA cache_size;";
    assert_eq!(run(&hipp, &[db, set]), ("77\n".into(), String::new()));
    let bytes = std::fs::read(db).expect("db bytes");
    assert_eq!(bytes[48..52], [0, 0, 0, 77]);
    let get = "PRAGMA default_cache_size; PRAGMA cache_size; PRAGMA integrity_check;";
    for bin in std::iter::once(hipp).chain(oracle()) {
        assert_eq!(
            run(&bin, &[db, get]),
            ("77\n77\nok\n".into(), String::new())
        );
    }
}
