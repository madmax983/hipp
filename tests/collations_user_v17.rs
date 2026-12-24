//! #67: application-defined collating sequences
//! (`Connection::create_collation`), checked against SQLite 3.54.1.
//!
//! `fixtures/collations/cases.txt` holds the statements and
//! `expected.txt` the pin's answers (`fixtures/functions/pin.py`).

#![cfg(feature = "xl")]

#[path = "common/cases.rs"]
mod cases;

use std::cmp::Ordering;
use std::rc::Rc;

use cases::{one, open, run};
use hipp::ResultCode;

/// Where hipp is known to answer otherwise.
const DIFFERS: &[(&str, &str)] = &[
    // The message does not name the collation a table of the file lacks.
    ("not defined", "SELECT a FROM t ORDER BY a"),
    ("not defined", "SELECT a FROM t WHERE a < 'b'"),
    ("not defined", "INSERT INTO t VALUES('d', 1)"),
    ("not defined", "DELETE FROM t WHERE rowid = 1"),
    ("not defined", "SELECT max(a) FROM t"),
    ("not defined", "CREATE INDEX q ON t(a)"),
    ("not defined", "INSERT INTO t VALUES('e', 1)"),
    // The message does not name the trigger.
    (
        "TEMP triggers across databases",
        "ALTER TABLE w RENAME COLUMN b TO d",
    ),
];

#[test]
fn answers_match_the_pin() {
    cases::replay(include_str!("fixtures/collations/expected.txt"), DIFFERS);
}

#[test]
fn binary_cannot_be_replaced() {
    let mut db = open();
    let e = db.create_collation("Binary", |a, b| b.cmp(a)).unwrap_err();
    assert_eq!(e.result_code(), ResultCode::MISUSE);
    assert!(db.remove_collation("binary").is_err());
}

#[test]
fn a_removed_built_in_name_comes_back() {
    let mut db = open();
    db.create_collation("rtrim", |a, b| b.cmp(a))
        .expect("defined");
    assert_eq!(one(&mut db, "SELECT 'a' = 'a ' COLLATE rtrim"), "0");
    db.remove_collation("RTRIM").expect("removed");
    assert_eq!(one(&mut db, "SELECT 'a' = 'a ' COLLATE rtrim"), "1");
}

#[test]
fn a_closure_lives_as_long_as_its_definition() {
    let alive = Rc::new(());
    let compare = |alive: &Rc<()>| {
        let a = Rc::clone(alive);
        move |x: &[u8], y: &[u8]| {
            assert!(Rc::strong_count(&a) > 1);
            x.cmp(y)
        }
    };
    // Connections come and go, each with its own function.
    for _ in 0..3 {
        let mut db = open();
        let mut other = open();
        db.create_collation("c", compare(&alive)).expect("defined");
        other
            .create_collation("c", |a, b| b.cmp(a))
            .expect("defined");
        db.create_collation("C", compare(&alive)).expect("replaced");
        assert_eq!(Rc::strong_count(&alive), 2);
        assert_eq!(one(&mut db, "SELECT 'a' < 'b' COLLATE c"), "1");
        assert_eq!(one(&mut other, "SELECT 'a' < 'b' COLLATE c"), "0");
        db.remove_collation("c").expect("removed");
        assert_eq!(Rc::strong_count(&alive), 1);
        db.create_collation("c", compare(&alive)).expect("defined");
        drop(db);
        assert_eq!(Rc::strong_count(&alive), 1);
        assert_eq!(one(&mut other, "SELECT 'a' < 'b' COLLATE c"), "0");
    }
}

/// A comparison that is no order at all gives some answer, and no panic.
#[test]
fn a_comparison_that_is_no_order_does_not_panic() {
    use std::cell::Cell;
    let mut db = open();
    let n = Cell::new(0_u32);
    db.create_collation("noise", move |_, _| {
        n.set(n.get().wrapping_mul(1_103_515_245).wrapping_add(12_345));
        [Ordering::Less, Ordering::Equal, Ordering::Greater][(n.get() >> 16) as usize % 3]
    })
    .expect("defined");
    run(&mut db, "CREATE TABLE t(a COLLATE noise, b)");
    run(&mut db, "CREATE INDEX ta ON t(a)");
    run(
        &mut db,
        "INSERT INTO t SELECT 'k' || value, value FROM generate_series(1, 2000)",
    );
    for sql in [
        "SELECT a FROM t ORDER BY a",
        "SELECT a, count(*) FROM t GROUP BY a",
        "SELECT DISTINCT a FROM t",
        "SELECT a FROM t WHERE a > 'k5'",
        "SELECT a FROM t UNION SELECT a FROM t",
        "UPDATE t SET a = a || 'x' WHERE b % 3 = 0",
        "DELETE FROM t WHERE b % 2",
        "PRAGMA integrity_check",
        "REINDEX",
    ] {
        run(&mut db, sql);
    }
}

#[test]
fn collation_list_shows_them() {
    let mut db = open();
    db.create_collation("mine", |a, b| a.cmp(b))
        .expect("defined");
    db.create_collation("nocase", |a, b| a.cmp(b))
        .expect("defined");
    db.create_collation("gone", |a, b| a.cmp(b))
        .expect("defined");
    db.remove_collation("gone").expect("removed");
    assert_eq!(
        run(
            &mut db,
            "SELECT name FROM pragma_collation_list ORDER BY name"
        ),
        ["= 'BINARY'", "= 'NOCASE'", "= 'RTRIM'", "= 'mine'"]
    );
}
