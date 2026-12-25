//! v0.17 `alter_constraints` unit: ALTER TABLE adding and dropping NOT
//! NULL and CHECK constraints, and comments after a column's type or
//! DEFAULT, differentially vs the pinned oracle (SQLite 3.54.1, live).
//!
//! Every script runs on both engines, statement by statement: the rows
//! (the stored CREATE TABLE text above all) and whether the statement
//! failed must agree.

#![cfg(all(feature = "sql", feature = "std"))]

mod common;
#[path = "common/pair.rs"]
mod pair;

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};
use pair::{hipp_run, lines, same};

/// A column's type and DEFAULT end with their last token: a comment
/// after it is no part of them. (`INTEGER /* c */ PRIMARY KEY` was no
/// rowid alias, so the key read as NULL.)
#[test]
fn comments_after_types_and_defaults() {
    let s = lines(
        "CREATE TABLE a(k INTEGER /* key */ PRIMARY KEY, v DEFAULT -5 /*x*/)
         INSERT INTO a(k) VALUES(NULL)
         SELECT k, v, typeof(v), rowid FROM a
         CREATE TABLE b(k INTEGER -- key\\n PRIMARY KEY)
         INSERT INTO b VALUES('5')
         SELECT rowid, k FROM b
         CREATE TABLE c(x BLOB /*CHAR*/, y \"int\" /*TEXT*/)
         INSERT INTO c VALUES(5, '5')
         SELECT typeof(x), typeof(y) FROM c
         SELECT typeof(CAST(5 AS BLOB /*CHAR*/ ))
         CREATE TABLE d(a DEFAULT + /*y*/ 5 /*x*/ NOT NULL, b DEFAULT (1 /*z*/ ) /*q*/, c DEFAULT 'it''s' /*y*/, d DEFAULT 1.5e-3 -- k\\n, e DEFAULT abc /*x*/, f DEFAULT x'01' /*m*/, g VARCHAR /*i*/ ( /*k*/ 10 ) /*o*/)
         PRAGMA table_info(d)
         CREATE TABLE s(a INT /*x*/) STRICT",
    );
    same("comments", &s);
}

/// The key of a table that SQLite wrote reads back.
#[test]
fn a_commented_key_of_an_oracle_file() {
    let p = common::temp_db("v17ac-key");
    common::cli(
        &p,
        "CREATE TABLE t(id INTEGER /* key */ PRIMARY KEY, v); INSERT INTO t VALUES(7,'x');",
    );
    let r = hipp_run(&p, &lines("SELECT id, v FROM t"));
    assert_eq!(r, [(vec!["7|x".to_string()], None)]);
}

/// A table whose key is the rowid has no index for it: a file with one
/// is malformed, as on the pin (hipp wrote such files before it left
/// comments out of a type).
#[test]
fn an_index_of_a_rowid_key_is_refused() {
    let p = common::temp_db("v17ac-orphan");
    let made = std::process::Command::new(common::oracle())
        .arg(&p)
        .arg("CREATE TABLE t(id INT PRIMARY KEY, v); INSERT INTO t VALUES(7,'x')")
        .arg(".dbconfig defensive off")
        .arg(
            "PRAGMA writable_schema=ON; UPDATE sqlite_schema
             SET sql='CREATE TABLE t(id INTEGER PRIMARY KEY, v)' WHERE name='t'",
        )
        .output()
        .expect("oracle runs");
    assert!(made.status.success() && made.stderr.is_empty(), "{made:?}");
    let r = block_on(async {
        let fs = FileStorage::open(&p).expect("fs open");
        Connection::open(fs, Config::default()).await.map(|_| ())
    });
    assert!(matches!(r, Err(hipp::Error::CorruptRecord)), "{r:?}");
}

/// A NOT NULL's REPLACE is an ABORT where the column has no DEFAULT, at
/// once: a later column's IGNORE does not skip the row. With `DEFAULT
/// NULL` it is one after every column had its turn.
#[test]
fn not_null_replace_without_default() {
    same(
        "nn-replace",
        &lines(
            "CREATE TABLE a(a NOT NULL ON CONFLICT REPLACE, b NOT NULL ON CONFLICT IGNORE)
             INSERT INTO a VALUES(NULL, NULL)
             INSERT INTO a VALUES(1, 1)
             UPDATE a SET a=NULL, b=NULL
             CREATE TABLE b(a NOT NULL ON CONFLICT REPLACE DEFAULT NULL, b NOT NULL ON CONFLICT IGNORE)
             INSERT INTO b VALUES(NULL, NULL)
             CREATE TABLE c(a DEFAULT NULL NOT NULL, b NOT NULL, c NOT NULL DEFAULT 7)
             INSERT OR REPLACE INTO c VALUES(NULL, NULL, NULL)
             INSERT OR REPLACE INTO c VALUES(1, 1, NULL)
             UPDATE OR REPLACE c SET a=NULL, b=NULL
             SELECT * FROM a
             SELECT * FROM b
             SELECT * FROM c",
        ),
    );
}

#[cfg(feature = "alter_constraints")]
mod constraints {
    use super::*;

    /// ADD COLUMN takes a hex literal of more than 64 bits, which no
    /// expression may use: old rows read its text.
    #[test]
    fn oversized_hex_defaults() {
        let s = lines(
            "CREATE TABLE t(a)
             INSERT INTO t VALUES(1)
             ALTER TABLE t ADD COLUMN b DEFAULT 0x10000000000000000
             ALTER TABLE t ADD COLUMN c INT DEFAULT 0x1_0000_0000_0000_0000
             ALTER TABLE t ADD COLUMN d DEFAULT -0x8000000000000000
             ALTER TABLE t ADD COLUMN e TEXT DEFAULT (- -0x8000000000000000)
             ALTER TABLE t ADD COLUMN f DEFAULT -0x10000000000000000
             ALTER TABLE t ADD COLUMN g DEFAULT (CAST(0x10000000000000000 AS INT))
             ALTER TABLE t ADD COLUMN h NOT NULL DEFAULT 0X10000000000000000
             ALTER TABLE t ADD COLUMN i DEFAULT (1+0x10000000000000000)
             SELECT a, b, c, d||'', e, f, g, h, typeof(b), typeof(c), typeof(d), typeof(e), typeof(f), typeof(g) FROM t
             SELECT a FROM t WHERE b='0x10000000000000000'
             INSERT INTO t(a,b,c,d,e,f,g,h) VALUES(2,1,1,1,1,1,1,1)
             INSERT INTO t(a,c,d,e,f,g,h,i) VALUES(2,1,1,1,1,1,1,1)
             INSERT INTO t(a,b,d,e,f,g,h,i) VALUES(2,1,1,1,1,1,1,1)
             INSERT INTO t(a,b,c,e,f,g,h,i) VALUES(2,1,1,1,1,1,1,1)
             INSERT INTO t(a,b,c,d,f,g,h,i) VALUES(2,1,1,1,1,1,1,1)
             INSERT INTO t(a,b,c,d,e,g,h,i) VALUES(2,1,1,1,1,1,1,1)
             UPDATE t SET a=3
             SELECT a, b, c, d||'', e, f, g, h FROM t
             PRAGMA table_info(t)
             PRAGMA integrity_check
             CREATE TABLE u(a, b DEFAULT 0x10000000000000000)
             INSERT INTO u(a) VALUES(1)
             INSERT INTO u VALUES(1,2)
             SELECT * FROM u",
        );
        same("hex", &s);
    }

    #[test]
    fn not_null() {
        same(
            "nn",
            &lines(
                "CREATE TABLE t(a INT, b TEXT DEFAULT 'x' COLLATE nocase, c INTEGER CONSTRAINT nn NOT NULL ON CONFLICT IGNORE CHECK(c>0))
                 INSERT INTO t VALUES(1,'k',3),(NULL,NULL,4)
                 ALTER TABLE t ALTER COLUMN a SET NOT NULL
                 UPDATE t SET a=2,b='z' WHERE a IS NULL
                 ALTER TABLE t ALTER COLUMN a SET NOT NULL ON CONFLICT FAIL /*k*/ -- gg\\n
                 ALTER TABLE t ALTER b SET NOT NULL
                 ALTER TABLE t ALTER c SET NOT NULL ON CONFLICT ABORT
                 SELECT sql FROM sqlite_schema
                 INSERT INTO t VALUES(NULL,'b',1)
                 ALTER TABLE t ALTER c DROP NOT NULL
                 ALTER TABLE t ALTER COLUMN b DROP NOT NULL
                 ALTER TABLE t ALTER COLUMN b DROP NOT NULL
                 SELECT sql FROM sqlite_schema
                 INSERT INTO t VALUES(3,NULL,NULL)
                 SELECT * FROM t
                 ALTER TABLE t ALTER nosuch SET NOT NULL
                 ALTER TABLE t ALTER rowid SET NOT NULL
                 ALTER TABLE t ALTER nosuch DROP NOT NULL
                 ALTER TABLE t ALTER a SET NOT
                 ALTER TABLE t ALTER a SET NULL
                 ALTER TABLE t ALTER a DROP DEFAULT",
            ),
        );
    }

    #[test]
    fn checks() {
        same(
            "ck",
            &lines(
                "CREATE TABLE t(a INT, b TEXT, CONSTRAINT \"q r\" CHECK(a<100), CONSTRAINT u UNIQUE(a), CONSTRAINT f FOREIGN KEY(a) REFERENCES p(x) NOT DEFERRABLE)
                 INSERT INTO t VALUES(1,'k'),(NULL,NULL)
                 ALTER TABLE t DROP CONSTRAINT nosuch
                 ALTER TABLE t DROP CONSTRAINT u
                 ALTER TABLE t DROP CONSTRAINT f
                 ALTER TABLE t DROP CONSTRAINT 'Q R'
                 ALTER TABLE t ADD CONSTRAINT z CHECK(a>1)
                 ALTER TABLE t ADD CONSTRAINT z CHECK(a>0 -- why\\n ) ON CONFLICT ROLLBACK
                 ALTER TABLE t ADD CONSTRAINT Z CHECK(a>0)
                 ALTER TABLE t ADD CHECK(t.a<>7) /*x*/
                 ALTER TABLE t ADD CHECK(a>0 AND nosuch)
                 ALTER TABLE t ADD CHECK((SELECT 1))
                 ALTER TABLE t ADD CHECK(count(*))
                 ALTER TABLE t ADD CHECK(a<>?1)
                 ALTER TABLE t ADD CONSTRAINT k NOT NULL
                 ALTER TABLE t ADD UNIQUE(a)
                 ALTER TABLE t ADD COLUMN CHECK(a)
                 SELECT sql FROM sqlite_schema WHERE type='table'
                 INSERT INTO t VALUES(7,'a')
                 INSERT INTO t VALUES(0,'a')
                 BEGIN
                 ALTER TABLE t DROP CONSTRAINT z
                 INSERT INTO t VALUES(-1,'a')
                 ROLLBACK
                 INSERT INTO t VALUES(-1,'a')
                 SELECT * FROM t
                 PRAGMA integrity_check",
            ),
        );
    }

    #[test]
    fn other_objects_and_odd_definitions() {
        same(
            "odd",
            &lines(
                "CREATE TABLE t(a)
                 CREATE VIEW v AS SELECT * FROM t
                 ALTER TABLE v ADD CHECK(a>0)
                 ALTER TABLE v ALTER a DROP NOT NULL
                 ALTER TABLE nosuch DROP CONSTRAINT a
                 ALTER TABLE sqlite_schema DROP CONSTRAINT a
                 CREATE TABLE g(a INT, b AS (a+1) VIRTUAL, c AS (a*2) STORED)
                 INSERT INTO g(a) VALUES(NULL)
                 ALTER TABLE g ALTER b SET NOT NULL
                 UPDATE g SET a=1
                 ALTER TABLE g ALTER b SET NOT NULL
                 ALTER TABLE g ADD CHECK(b=2)
                 INSERT INTO g(a) VALUES(NULL)
                 CREATE TABLE m(a CONSTRAINT one CONSTRAINT two NOT NULL, b CONSTRAINT x DEFAULT 5 NOT NULL, CONSTRAINT y, CONSTRAINT z CHECK(1))
                 ALTER TABLE m DROP CONSTRAINT one
                 ALTER TABLE m DROP CONSTRAINT x
                 ALTER TABLE m DROP CONSTRAINT y
                 ALTER TABLE m DROP CONSTRAINT z
                 ALTER TABLE m ALTER b DROP NOT NULL
                 CREATE TABLE n(a REFERENCES n(a) NOT DEFERRABLE, b)
                 ALTER TABLE n ALTER a DROP NOT NULL
                 SELECT sql FROM sqlite_schema",
            ),
        );
    }

    /// Each database's table is altered, whatever its name's others.
    #[cfg(all(feature = "attach", feature = "without_rowid"))]
    #[test]
    fn every_database() {
        same(
            "dbs",
            &lines(
                "ATTACH ':memory:' AS aux
                 CREATE TABLE main.t(a)
                 CREATE TABLE aux.t(a, b)
                 CREATE TEMP TABLE t(a)
                 INSERT INTO temp.t VALUES(NULL)
                 INSERT INTO aux.t VALUES(1, NULL)
                 ALTER TABLE t ALTER a SET NOT NULL
                 ALTER TABLE main.t ALTER a SET NOT NULL
                 ALTER TABLE aux.t ALTER a SET NOT NULL
                 ALTER TABLE aux.t ALTER b SET NOT NULL
                 ALTER TABLE aux.t ADD CONSTRAINT p CHECK(a>0)
                 ALTER TABLE temp.t ADD CHECK(a IS NULL)
                 SELECT sql FROM main.sqlite_schema
                 SELECT sql FROM aux.sqlite_schema
                 SELECT sql FROM sqlite_temp_schema
                 CREATE TABLE w(k TEXT, v INT, PRIMARY KEY(k)) WITHOUT ROWID
                 ALTER TABLE w ALTER k SET NOT NULL
                 ALTER TABLE w ALTER k DROP NOT NULL
                 INSERT INTO w VALUES(NULL,1)",
            ),
        );
    }

    struct Rng(u64);

    impl Rng {
        fn int(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 >> 20).expect("44 bits") % n
        }

        fn pick(&mut self, xs: &[&str]) -> String {
            xs[self.int(xs.len())].to_string()
        }
    }

    const NAMES: [&str; 6] = ["k1", "K2", "\"k2\"", "[a b]", "'k3'", "\"check\""];
    const CHECKS: [&str; 5] = [
        "CHECK(a>0)",
        "CHECK (b IS NOT 7 OR a)",
        "CHECK('x)' <> b)",
        "CHECK((a+1)>0 /*)*/)",
        "CHECK(coalesce(c, 1))",
    ];

    /// A table whose columns have odd constraint lists and comments, and
    /// ALTERs of it.
    fn random_script(r: &mut Rng) -> Vec<String> {
        let mut items = Vec::new();
        for c in ["a", "b", "\"c\""] {
            let mut item = format!("{c}{}", r.pick(&[" INT", "", " TEXT", " VARCHAR(10,2)"]));
            for _ in 0..r.int(4) {
                item += &r.pick(&[" ", " ", "\n", " /*c, )*/ ", " -- k)\n"]);
                if r.int(3) == 0 {
                    item += &format!("CONSTRAINT {} ", r.pick(&NAMES));
                }
                item += &match r.int(3) {
                    0 => r.pick(&["NOT NULL", "NOT /**/ NULL ON CONFLICT FAIL"]),
                    1 => r.pick(&CHECKS),
                    _ => r.pick(&[
                        "DEFAULT -1.5e+3",
                        "DEFAULT x'00'",
                        "DEFAULT ('q')",
                        "COLLATE nocase",
                        "UNIQUE",
                        "REFERENCES p(x) ON DELETE CASCADE",
                        "REFERENCES p NOT DEFERRABLE",
                    ]),
                };
            }
            items.push(item);
        }
        for _ in 0..r.int(4) {
            let name = format!("CONSTRAINT {} ", r.pick(&NAMES));
            let body = match r.int(4) {
                0 => r.pick(&["UNIQUE(b)", "FOREIGN KEY(a) REFERENCES p(x)", ""]),
                _ => r.pick(&CHECKS),
            };
            items.push(name + &body);
        }
        let mut s = vec![
            format!("CREATE TABLE t({})", items.join(&r.pick(&[",", " , "]))),
            "INSERT INTO t(a,b,c) VALUES(1,'x',2)".to_string(),
        ];
        if r.int(2) == 0 {
            s.push(format!(
                "INSERT INTO t(a,b,c) VALUES({})",
                r.pick(&["NULL,'y',1", "2,NULL,0", "-3,7,NULL"])
            ));
        }
        for _ in 0..5 {
            let col = r.pick(&["a", "b", "c", "COLUMN a", "COLUMN \"B\""]);
            s.push(match r.int(6) {
                0 | 1 => format!(
                    "ALTER TABLE t ALTER {col} SET NOT NULL{}",
                    r.pick(&["", " ON CONFLICT REPLACE", " /*e*/ --f\n"])
                ),
                2 => format!("ALTER TABLE t ALTER {col} DROP NOT NULL"),
                3 | 4 => format!("ALTER TABLE t DROP CONSTRAINT {}", r.pick(&NAMES)),
                _ => format!(
                    "ALTER TABLE t ADD CONSTRAINT {} {}",
                    r.pick(&NAMES),
                    r.pick(&CHECKS)
                ),
            });
            s.push("SELECT sql FROM sqlite_schema WHERE name='t'".to_string());
        }
        s.push("INSERT INTO t(a,b,c) VALUES(NULL,NULL,NULL)".to_string());
        s.push("PRAGMA table_info(t)".to_string());
        s.push("SELECT * FROM t".to_string());
        s
    }

    #[test]
    fn generated_scripts() {
        let mut rng = Rng(0x17_a17e_c057);
        let (mut ok, mut failed) = (0, 0);
        for k in 0..200 {
            let s = random_script(&mut rng);
            for (a, sql) in same(&format!("g{k}"), &s).iter().zip(&s) {
                if sql.starts_with("ALTER") {
                    if a.1.is_some() { failed += 1 } else { ok += 1 }
                }
            }
        }
        assert!(ok >= 200 && failed >= 200, "{ok} ran, {failed} failed");
    }
}

/// The pin's own messages (`Connection::error_message`).
#[test]
#[cfg(feature = "error_text")]
fn errors_carry_the_pins_text() {
    let cases = [
        ("t ALTER COLUMN zz SET NOT NULL", "no such column: zz"),
        ("nope ADD CHECK(1)", "no such table: nope"),
        ("main.nope DROP CONSTRAINT q", "no such table: main.nope"),
        (
            "v DROP CONSTRAINT q",
            "cannot edit constraints of view \"v\"",
        ),
        ("t DROP CONSTRAINT q", "no such constraint: q"),
        ("t DROP CONSTRAINT u", "constraint may not be dropped: u"),
        ("t ALTER c SET NOT NULL", "constraint failed"),
        (
            "d DROP CONSTRAINT f",
            "error in table d after drop constraint: near \"NOT\": syntax error",
        ),
        (
            "t ADD CONSTRAINT ck CHECK(b>1)",
            "constraint ck already exists",
        ),
        ("t ADD CHECK(nocol>1)", "no such column: nocol"),
        (
            "t ADD CHECK(b>(SELECT 1))",
            "subqueries prohibited in CHECK constraints",
        ),
        (
            "t ADD CHECK(b>?)",
            "parameters prohibited in CHECK constraints",
        ),
        (
            "sqlite_schema ADD CHECK(1)",
            "table sqlite_master may not be altered",
        ),
    ];
    block_on(async {
        let mut c = Connection::open(hipp::MemStorage::new(), Config::default())
            .await
            .expect("open");
        for s in [
            "CREATE TABLE t(b, c, CONSTRAINT u UNIQUE(c), CONSTRAINT ck CHECK(b>0))",
            "CREATE VIEW v AS SELECT 1 x",
            "INSERT INTO t VALUES(2, NULL)",
            "CREATE TABLE d(a, CONSTRAINT f FOREIGN KEY(a) REFERENCES t NOT DEFERRABLE)",
        ] {
            let mut q = c.prepare(s).await.expect("prepare");
            assert!(matches!(q.step().await, Ok(Step::Done)), "{s}");
        }
        for (sql, message) in cases {
            let sql = format!("ALTER TABLE {sql}");
            let failed = match c.prepare(&sql).await {
                Ok(mut q) => q.step().await.is_err(),
                Err(_) => true,
            };
            assert!(failed, "{sql}");
            assert_eq!(c.error_message(), message, "{sql}");
        }
    });
}
