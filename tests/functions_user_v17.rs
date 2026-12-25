//! #67: application-defined SQL functions
//! (`Connection::create_scalar_function` and its aggregate and window
//! forms), checked against SQLite 3.54.1.
//!
//! `fixtures/functions/cases.txt` holds the statements,
//! `expected.txt` the pin's answers and `pin.py` the script that wrote
//! them. `common/cases.rs` replays them.

#![cfg(feature = "xl")]

#[path = "common/cases.rs"]
mod cases;

use std::rc::Rc;

use cases::{Rows, define, one, open, run};
use hipp::storage::block_on;
use hipp::{
    Aggregate, Connection, Context, FunctionError, FunctionFlags, MemStorage, OwnedValue,
    ResultCode, Step, WindowAggregate,
};

/// Where hipp is known to answer otherwise: these need only the pin's
/// result code and number of rows.
const DIFFERS: &[(&str, &str)] = &[
    // A table's generated columns resolve before the query that reads
    // it does.
    ("the schema: a deterministic function", "SELECT * FROM v"),
    // The calls run once more, for a group's output or for the row
    // that max() takes its bare columns from.
    ("calls counted again", "SELECT n(x) FROM t GROUP BY n(x)"),
    ("calls counted again", "SELECT max(n(x)) FROM t"),
];

#[test]
fn answers_match_the_pin() {
    cases::replay(include_str!("fixtures/functions/expected.txt"), DIFFERS);
}

#[test]
fn a_definition_has_the_pins_limits() {
    let mut db = open();
    let ok = |db: &mut Connection<MemStorage>, name: &str, n: i32| {
        let r = db.create_scalar_function(name, n, FunctionFlags::NONE, |_| Ok(1_i64));
        if let Err(e) = &r {
            assert_eq!(e.result_code(), ResultCode::MISUSE);
        }
        r.is_ok()
    };
    assert!(ok(&mut db, &"n".repeat(255), 0));
    assert!(!ok(&mut db, &"n".repeat(256), 0));
    assert!(ok(&mut db, "f", 1000));
    assert!(!ok(&mut db, "f", 1001));
    assert!(ok(&mut db, "f", -1));
    assert!(!ok(&mut db, "f", -2));
    assert!(ok(&mut db, "", 0));
    assert_eq!(one(&mut db, "SELECT \"\"()"), "1");
    assert!(db.remove_function("nothing", 0).is_ok());
    assert!(db.remove_function("nothing", -2).is_err());
}

#[test]
fn arguments_read_as_the_pins_value_functions_do() {
    let mut db = open();
    db.create_scalar_function("ints", -1, FunctionFlags::NONE, |c| {
        let v: Vec<String> = (0..=c.args().len())
            .map(|i| format!("{}/{:?}/{:?}", c.int(i), c.real(i), c.text(i)))
            .collect();
        Ok(v.join(" "))
    })
    .expect("defined");
    assert_eq!(
        one(&mut db, "SELECT ints(12, 2.5, '7x', x'3431', NULL)"),
        "'12/12.0/Some(\"12\") 2/2.5/Some(\"2.5\") 7/7.0/Some(\"7x\") \
         41/41.0/Some(\"41\") 0/0.0/None 0/0.0/None'"
    );
}

#[test]
fn results_convert_from_rust_values() {
    let mut db = open();
    let f = FunctionFlags::DETERMINISTIC;
    db.create_scalar_function("nan", 0, f, |_| Ok(f64::NAN))
        .expect("defined");
    db.create_scalar_function("inf", 0, f, |_| Ok(f64::INFINITY))
        .expect("defined");
    db.create_scalar_function("yes", 0, f, |_| Ok(true))
        .expect("defined");
    db.create_scalar_function("none", 0, f, |_| Ok(None::<String>))
        .expect("defined");
    db.create_scalar_function("some", 0, f, |_| Ok(Some("é")))
        .expect("defined");
    db.create_scalar_function("blob", 0, f, |_| Ok(vec![1_u8, 2]))
        .expect("defined");
    assert_eq!(
        one(
            &mut db,
            "SELECT nan(), inf(), yes(), none(), some(), blob()"
        ),
        "NULL|inf|1|NULL|'é'|x'0102'"
    );
}

#[test]
fn an_error_carries_its_code_and_message() {
    let mut db = open();
    let f = FunctionFlags::NONE;
    db.create_scalar_function("busy", 0, f, |_| {
        Err::<i64, _>(FunctionError::from_code(ResultCode::BUSY))
    })
    .expect("defined");
    db.create_scalar_function("unique_", 0, f, |_| {
        Err::<i64, _>(FunctionError::new(ResultCode::CONSTRAINT_UNIQUE, "mine"))
    })
    .expect("defined");
    db.create_scalar_function("okay", 0, f, |_| {
        Err::<i64, _>(FunctionError::from_code(ResultCode::from_raw(0)))
    })
    .expect("defined");
    assert_eq!(one(&mut db, "SELECT busy()"), "! 5 database is locked");
    assert_eq!(one(&mut db, "SELECT unique_()"), "! 2067 mine");
    assert!(one(&mut db, "SELECT okay()").starts_with("! 1 "));
    // A conflict clause does not take it for a constraint.
    run(&mut db, "CREATE TABLE t(x UNIQUE)");
    assert_eq!(
        one(&mut db, "INSERT OR IGNORE INTO t VALUES(unique_())"),
        "! 2067 mine"
    );
    assert_eq!(one(&mut db, "SELECT count(*) FROM t"), "0");
}

/// An aggregate that fails where its first argument says.
#[derive(Default)]
struct Fails(String);

impl Aggregate for Fails {
    fn step(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        self.0 = c.text(0).unwrap_or_default();
        self.at("step", ())
    }
    fn finish(self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.at("finish", OwnedValue::Integer(1))
    }
}

impl WindowAggregate for Fails {
    fn inverse(&mut self, _: &Context<'_>) -> Result<(), FunctionError> {
        self.at("inverse", ())
    }
    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.at("value", OwnedValue::Integer(1))
    }
}

impl Fails {
    fn at<T>(&self, here: &str, v: T) -> Result<T, FunctionError> {
        if self.0 == here {
            return Err(format!("failed in {here}").into());
        }
        Ok(v)
    }
}

#[test]
fn an_aggregate_may_fail_at_every_call() {
    let mut db = open();
    db.create_window_function("fails", 1, FunctionFlags::NONE, Fails::default)
        .expect("defined");
    run(&mut db, "CREATE TABLE t(x)");
    run(&mut db, "INSERT INTO t VALUES(1), (2), (3)");
    for at in ["step", "finish"] {
        assert_eq!(
            one(&mut db, &format!("SELECT fails('{at}') FROM t")),
            format!("! 1 failed in {at}")
        );
    }
    for at in ["step", "inverse", "value"] {
        let sql = format!("SELECT fails('{at}') OVER (ORDER BY x ROWS 1 PRECEDING) FROM t");
        assert_eq!(
            run(&mut db, &sql).pop(),
            Some(format!("! 1 failed in {at}"))
        );
    }
    // A window's results come from `value`: `finish` only ends it, and
    // the pin does not look at its outcome.
    let sql = "SELECT fails('finish') OVER (ORDER BY x ROWS 1 PRECEDING) FROM t";
    assert_eq!(run(&mut db, sql), ["= 1", "= 1", "= 1"]);
}

#[test]
fn a_subtype_travels_with_a_value() {
    const JSON: u8 = b'J';
    let mut db = open();
    let f = FunctionFlags::DETERMINISTIC;
    db.create_scalar_function("as_json", 1, f, |c| {
        c.set_result_subtype(JSON);
        Ok(c.args()[0].clone())
    })
    .expect("defined");
    db.create_scalar_function("sub", 1, f, |c| Ok(i64::from(c.subtype(0))))
        .expect("defined");
    assert_eq!(
        one(
            &mut db,
            "SELECT json_array(as_json('[1]'), '[1]'), sub(json('1')), sub('1'), \
             sub(as_json('1')), sub(as_json('1') || '')"
        ),
        "'[[1],\"[1]\"]'|74|0|74|0"
    );
    // Through a subquery and an aggregate, but not out of FROM (as the
    // pin's own `subtype()`: `tests/json_parity_v17.rs`).
    assert_eq!(
        one(
            &mut db,
            "SELECT sub((SELECT json('1') UNION ALL SELECT 'x')), sub(max(json('1'))), \
             sub(max(v)), json_array(max(as_json('[1]'))) FROM (SELECT json('1') v)"
        ),
        "74|74|0|'[[1]]'"
    );
}

#[test]
fn a_closure_lives_as_long_as_its_definition() {
    let mut db = open();
    let alive = Rc::new(());
    let held = |db: &mut Connection<MemStorage>, n: i32| {
        let a = Rc::clone(&alive);
        db.create_scalar_function("f", n, FunctionFlags::NONE, move |_| {
            Ok(i64::try_from(Rc::strong_count(&a)).unwrap_or(0))
        })
        .expect("defined");
    };
    held(&mut db, 0);
    held(&mut db, 1);
    assert_eq!(one(&mut db, "SELECT f()"), "3");
    held(&mut db, 0); // replaces
    assert_eq!(Rc::strong_count(&alive), 3);
    db.remove_function("F", 0).expect("removed");
    assert_eq!(Rc::strong_count(&alive), 2);
    drop(db);
    assert_eq!(Rc::strong_count(&alive), 1);
}

#[test]
fn function_list_shows_them() {
    let mut db = open();
    let none = FunctionFlags::NONE;
    let all = FunctionFlags::DETERMINISTIC | FunctionFlags::DIRECT_ONLY | FunctionFlags::INNOCUOUS;
    db.create_scalar_function("my_s", 2, all, |_| Ok(1_i64))
        .expect("defined");
    db.create_aggregate_function("my_a", -1, none, Rows::default)
        .expect("defined");
    db.create_window_function("my_w", 1, none, Rows::default)
        .expect("defined");
    db.create_scalar_function("my_gone", 1, none, |_| Ok(1_i64))
        .expect("defined");
    db.remove_function("my_gone", 1).expect("removed");
    assert_eq!(
        run(
            &mut db,
            "SELECT * FROM pragma_function_list WHERE name LIKE 'my\\_%' ESCAPE '\\' ORDER BY name"
        ),
        [
            "= 'my_a'|0|'a'|'utf8'|-1|0",
            "= 'my_s'|0|'s'|'utf8'|2|2623488",
            "= 'my_w'|0|'w'|'utf8'|1|0",
        ]
    );
}

#[test]
fn a_statement_with_parameters_plans_again_with_them() {
    let mut db = open();
    db.create_scalar_function(
        "f",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::DIRECT_ONLY,
        |c| Ok(c.args()[0].clone()),
    )
    .expect("defined");
    run(&mut db, "CREATE TABLE t(x, y)");
    run(&mut db, "CREATE INDEX tx ON t(x)");
    run(&mut db, "INSERT INTO t VALUES('ab', 1), ('b', 2)");
    block_on(async {
        let mut st = db
            .prepare("SELECT f(y) AS \"n\", f(?2) FROM t WHERE x LIKE ?1 AND f(y) > 0")
            .await
            .expect("prepares");
        assert_eq!(st.column_name(0), Some(&b"n"[..]));
        assert_eq!(st.column_name(1), Some(&b"f(?2)"[..]));
        for (pattern, want) in [("a%", 1), ("b%", 2)] {
            st.reset();
            st.bind_text(1, pattern).expect("binds");
            st.bind_i64(2, 9).expect("binds");
            assert_eq!(st.step().await.expect("steps"), Step::Row);
            assert_eq!(st.column_i64(0), Some(want));
            assert_eq!(st.column_i64(1), Some(9));
            assert_eq!(st.step().await.expect("steps"), Step::Done);
        }
    });
}

/// A TEMP trigger of any database calls the application's functions, and
/// ALTER TABLE rewrites a TEMP text that does.
#[test]
fn temp_triggers_across_databases_call_functions() {
    let mut db = open();
    db.set_attach_hook(|_| Some(MemStorage::new()));
    define(&mut db, "s f 1 D");
    define(&mut db, "s regexp 2 D");
    for sql in [
        "ATTACH 'x' AS aux",
        "CREATE TABLE t(a)",
        "CREATE TABLE log(m)",
        "CREATE TABLE aux.u(a)",
        "CREATE TEMP TABLE w(a)",
        "CREATE TEMP TRIGGER r1 AFTER INSERT ON aux.u BEGIN INSERT INTO main.log VALUES (f(new.a)); END",
        "CREATE TEMP TRIGGER r2 AFTER INSERT ON t WHEN f(new.a) <> 1 AND (new.a REGEXP 'p') IS NOT NULL
         BEGIN INSERT INTO aux.u SELECT f(a) FROM main.t; END",
        "CREATE TEMP TRIGGER r3 AFTER INSERT ON w BEGIN INSERT INTO main.log VALUES (f(new.a)); END",
        "CREATE TEMP VIEW v AS SELECT f(a) AS x, a REGEXP 'q' AS y FROM main.t",
        "ALTER TABLE t RENAME COLUMN a TO b",
        "ALTER TABLE t RENAME TO t2",
        "ALTER TABLE aux.u RENAME COLUMN a TO c",
        "INSERT INTO t2 VALUES (7)",
        "INSERT INTO w VALUES (8)",
    ] {
        assert_eq!(run(&mut db, sql), [""; 0], "{sql}");
    }
    let one = |db: &mut Connection<MemStorage>, x: &str| run(db, &format!("SELECT {x}"));
    let f7 = one(&mut db, "f(f(7))");
    let f8 = one(&mut db, "f(8)");
    assert_eq!(run(&mut db, "SELECT m FROM log"), [f7, f8].concat());
    let sql = run(
        &mut db,
        "SELECT sql FROM sqlite_temp_schema WHERE name = 'v'",
    );
    assert!(sql[0].contains("f(b) AS x, b REGEXP"), "{sql:?}");
    assert_eq!(run(&mut db, "SELECT count(*) FROM v"), ["= 1"]);
}

/// A CHECK that ALTER TABLE adds may call one, and is checked with it.
#[cfg(feature = "alter_constraints")]
#[test]
fn an_added_check_calls_a_function() {
    let mut db = open();
    define(&mut db, "i same 1 D");
    for sql in [
        "CREATE TABLE t(a, b)",
        "INSERT INTO t VALUES (3, 'pq')",
        "ALTER TABLE t ADD CONSTRAINT k CHECK (same(a) > 2)",
        "ALTER TABLE t ALTER b SET NOT NULL",
        "INSERT INTO t VALUES (4, 1)",
    ] {
        assert_eq!(run(&mut db, sql), [""; 0], "{sql}");
    }
    for sql in [
        "INSERT INTO t VALUES (1, 1)",
        "ALTER TABLE t ADD CHECK (same(a) > 3)",
        "ALTER TABLE t ADD CHECK (nosuch(a) > 3)",
    ] {
        assert!(run(&mut db, sql)[0].starts_with('!'), "{sql}");
    }
    for sql in [
        "ALTER TABLE t DROP CONSTRAINT k",
        "INSERT INTO t VALUES (1, 1)",
    ] {
        assert_eq!(run(&mut db, sql), [""; 0], "{sql}");
    }
}
