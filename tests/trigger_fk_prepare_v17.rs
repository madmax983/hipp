//! v0.17: the foreign keys that a trigger's program, an upsert's DO
//! UPDATE or a key's action reaches resolve when the statement that
//! starts them is prepared, even when no row fires it, differentially
//! vs the pinned oracle (SQLite 3.54.1, live).

#![cfg(all(feature = "xl", feature = "std"))]

mod common;
#[path = "common/pair.rs"]
mod pair;

use pair::{lines, same};

fn failed(tag: &str, script: &str) -> Vec<String> {
    let s = lines(script);
    let r = same(tag, &s);
    s.into_iter()
        .zip(r)
        .filter_map(|(s, a)| a.1.is_some().then_some(s))
        .collect()
}

/// One row inserted into a parent table is no violation, so a top-level
/// INSERT ignores an unusable key naming the table. A program's does not.
#[test]
fn an_insert_of_a_program_checks_every_key() {
    let f = failed(
        "fkp-insert",
        "PRAGMA foreign_keys=1
         CREATE TABLE t1(a PRIMARY KEY, b REFERENCES t2)
         CREATE TABLE t2(a, b)
         INSERT INTO t2 VALUES(5, 6)
         CREATE TRIGGER r BEFORE UPDATE OF b ON t2 BEGIN INSERT INTO t2 VALUES(old.a, old.b); END
         UPDATE t2 SET b=1 WHERE 0
         UPDATE t2 SET a=1 WHERE 0
         SELECT * FROM t2",
    );
    assert_eq!(f, ["UPDATE t2 SET b=1 WHERE 0"]);
}

#[test]
fn programs_actions_and_views() {
    failed(
        "fkp-nest",
        "PRAGMA foreign_keys=1
         CREATE TABLE m(a REFERENCES gone, b)
         CREATE TABLE k(a PRIMARY KEY, b, c)
         CREATE TABLE ch(p REFERENCES k(b), q)
         CREATE TABLE log(m)
         CREATE TABLE log2(m)
         CREATE TRIGGER l1 AFTER INSERT ON log WHEN 0 BEGIN INSERT INTO k VALUES(1,2,3); END
         INSERT INTO log VALUES(1)
         DROP TRIGGER l1
         CREATE TRIGGER l1 AFTER INSERT ON log WHEN 0 BEGIN UPDATE k SET c=1; END
         INSERT INTO log VALUES(1)
         DROP TRIGGER l1
         CREATE TRIGGER l1 AFTER INSERT ON log WHEN 0 BEGIN UPDATE m SET b=2; END
         INSERT INTO log VALUES(1)
         DROP TRIGGER l1
         CREATE TRIGGER l1 AFTER INSERT ON log WHEN 0 BEGIN INSERT INTO log2 VALUES(1); END
         INSERT INTO log VALUES(1)
         CREATE TRIGGER l2 AFTER INSERT ON log2 WHEN 0 BEGIN INSERT INTO m VALUES(1,2); END
         INSERT INTO log VALUES(1)
         CREATE TABLE p(id INTEGER PRIMARY KEY)
         CREATE TABLE c(x REFERENCES p ON DELETE CASCADE)
         DELETE FROM p WHERE 0
         CREATE TRIGGER cd AFTER DELETE ON c BEGIN INSERT INTO m VALUES(1,2); END
         DELETE FROM p WHERE 0
         CREATE VIEW v AS SELECT 1 AS a
         CREATE TRIGGER vt INSTEAD OF INSERT ON v BEGIN INSERT INTO k VALUES(1,2,3); END
         INSERT INTO v VALUES(1)
         SELECT * FROM log",
    );
}

/// An UPDATE that changes no key does not look at an unusable key of the
/// table on itself.
#[test]
fn an_update_of_other_columns() {
    let f = failed(
        "fkp-self",
        "PRAGMA foreign_keys=1
         CREATE TABLE b(x, y REFERENCES b(y), z)
         INSERT INTO b VALUES(1,NULL,3)
         UPDATE b SET x=9
         UPDATE b SET y=9
         SELECT * FROM b",
    );
    // (The first: an INSERT looks at every key.)
    assert_eq!(
        f,
        ["INSERT INTO b VALUES(1,NULL,3)", "UPDATE b SET y=9"],
        "{f:?}"
    );
}

/// A DO UPDATE's own keys and actions count, and so do the triggers it
/// fires, unless the table has nothing a new row could conflict with:
/// then it is never compiled.
#[test]
fn upserts() {
    failed(
        "fkp-upsert",
        "PRAGMA foreign_keys=1
         CREATE TABLE a(x, y, z)
         CREATE TABLE c(x, y, z REFERENCES a(x))
         INSERT INTO a VALUES(1,2,3) ON CONFLICT DO UPDATE SET x=5
         CREATE TRIGGER r AFTER UPDATE OF y ON a BEGIN DELETE FROM nosuch; END
         INSERT INTO a VALUES(1,2,3) ON CONFLICT DO UPDATE SET y=5
         CREATE UNIQUE INDEX az ON a(z)
         INSERT INTO a VALUES(1,2,4) ON CONFLICT DO UPDATE SET y=5
         INSERT INTO a VALUES(1,2,5) ON CONFLICT DO UPDATE SET x=5
         INSERT INTO a VALUES(1,2,6) ON CONFLICT DO UPDATE SET z=5
         SELECT * FROM a
         CREATE TABLE i(id INTEGER PRIMARY KEY, y)
         CREATE TRIGGER ir AFTER UPDATE ON i BEGIN DELETE FROM nosuch; END
         INSERT INTO i(y) VALUES(1) ON CONFLICT DO UPDATE SET y=5
         INSERT INTO i(id, y) VALUES(7,1) ON CONFLICT DO UPDATE SET y=5
         SELECT * FROM i
         CREATE TABLE wr(k PRIMARY KEY, y) WITHOUT ROWID
         CREATE TRIGGER wt AFTER UPDATE ON wr BEGIN DELETE FROM nosuch; END
         INSERT INTO wr VALUES(7,1) ON CONFLICT DO UPDATE SET y=5
         CREATE TABLE p(x INTEGER PRIMARY KEY, y)
         CREATE TABLE q(x PRIMARY KEY REFERENCES p(x) ON UPDATE CASCADE, y)
         CREATE TABLE s(y REFERENCES q(y))
         INSERT INTO p VALUES(1,1) ON CONFLICT DO UPDATE SET x=5
         CREATE TABLE w(y REFERENCES q)
         CREATE TABLE u(y REFERENCES w)
         DROP TABLE s
         INSERT INTO p VALUES(1,1) ON CONFLICT DO UPDATE SET y=5
         SELECT * FROM p",
    );
}

/// A trigger's statements run under the OR clause of the statement that
/// fires them: OR IGNORE turns their OR REPLACE off, whose deletions
/// would reach a key, and OR REPLACE turns it on. So with TEMP triggers.
#[test]
fn the_conflict_clause_is_handed_on() {
    for temp in ["", "TEMP "] {
        failed(
            &format!("fkp-or{}", temp.trim()),
            &format!(
                "PRAGMA foreign_keys=1
                 PRAGMA recursive_triggers=1
                 CREATE TABLE a(x UNIQUE, y, z)
                 CREATE TABLE d(x, y REFERENCES a, z)
                 CREATE TABLE b(x, y)
                 INSERT INTO b VALUES(1,2)
                 CREATE {temp}TRIGGER r BEFORE UPDATE ON b BEGIN UPDATE OR REPLACE a SET x=1; END
                 UPDATE b SET x=9
                 UPDATE OR IGNORE b SET x=8
                 UPDATE OR ABORT b SET x=7
                 UPDATE OR REPLACE b SET x=6
                 DROP TRIGGER r
                 CREATE {temp}TRIGGER r BEFORE UPDATE ON b BEGIN UPDATE a SET x=1; END
                 UPDATE b SET x=9
                 UPDATE OR REPLACE b SET x=6
                 DROP TABLE d
                 CREATE TRIGGER ad AFTER DELETE ON a BEGIN DELETE FROM nosuch; END
                 UPDATE b SET x=5
                 UPDATE OR REPLACE b SET x=4
                 SELECT * FROM b"
            ),
        );
    }
}
