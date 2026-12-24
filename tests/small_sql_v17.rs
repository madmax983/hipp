//! v0.17 small SQL gaps: wrong answers and refusals the 2026-12-22
//! parity audit found, differentially vs the pinned oracle (SQLite
//! 3.54.1, live). The statements are `tests/fixtures/small_sql_v17.txt`,
//! one group per subject:
//!
//! - `truth`: TRUE / FALSE as a column's name against the literal
//!   (`lookupName` first, `sqlite3ExprTruthValue` after), and `x IS
//!   TRUE`.
//! - `insert_select`: INSERT ... SELECT writes each row before it reads
//!   the next, so `last_insert_rowid()`, `changes()` in the SELECT move.
//! - `window_agg`: an aggregate inside a subquery beside a window call.
//! - `ctas`: CREATE TABLE AS reads sqlite_schema with the new table's
//!   placeholder row in it.
//! - `nul_text`: text with a NUL byte as a number.
//! - `nested`: parenthesised joins (leaf `nested_from`, `xl`).
//! - `in_list`, `order_by`, `offset`, `unread`: `IN ((SELECT ...)+0, ..)`,
//!   a compound's ORDER BY expression, OFFSET as an alias, a FROM
//!   subquery no row of which is asked for.
//! - `alias`: a result alias whose subquery joins tables by an access
//!   path, read from another subquery.
//! - `outer_agg`: an enclosing query's aggregate whose arguments hold
//!   subqueries.
//! - `view_from`, `trig_values`: UPDATE ... FROM a view, NEW / OLD
//!   columns' names out of a trigger's VALUES.
//!
//! Rows and success must agree; `hipp-cli/tests/cli_v17_small_sql.rs`
//! compares the column names too.

#![cfg(all(feature = "full", feature = "std"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const CORPUS: &str = include_str!("fixtures/small_sql_v17.txt");

/// `(setup, statements)` of each line of `[group]`.
fn group(name: &str) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    let (mut on, mut setup) = (false, "");
    for l in CORPUS.lines() {
        if l.is_empty() || l.starts_with('#') {
        } else if let Some(g) = l.strip_prefix('[').and_then(|g| g.strip_suffix(']')) {
            on = g == name;
        } else if let Some(s) = l.strip_prefix('=') {
            setup = s.trim();
        } else if on {
            out.push((setup, l.strip_prefix('~').unwrap_or(l)));
        }
    }
    assert!(!out.is_empty(), "no group {name}");
    out
}

/// A script's statements: split at `;` outside quotes, a trigger's at
/// its END.
fn split(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    for ch in script.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if matches!(ch, '\'' | '"') => quote = Some(ch),
            _ => {}
        }
        let body = cur.trim_start().starts_with("CREATE TRIGGER") && !cur.ends_with("END");
        if ch != ';' || quote.is_some() || body {
            cur.push(ch);
        } else {
            out.push(std::mem::take(&mut cur));
        }
    }
    out.push(cur);
    out.retain(|s| !s.trim().is_empty());
    out
}

/// One engine's answer: its rows, and whether every statement ran (the
/// first that fails ends the script).
type Run = (Vec<String>, bool);

/// The statement's rows, in the shell's list mode.
async fn rows(db: &mut Connection<MemStorage>, sql: &str, out: &mut Vec<String>) -> bool {
    let Ok(mut q) = db.prepare(sql).await else {
        return false;
    };
    loop {
        match q.step().await {
            Ok(Step::Row) => {
                let cells: Vec<String> = (0..q.column_count())
                    .map(|i| match q.column_value(i) {
                        Some(hipp::Value::Null) | None => String::new(),
                        Some(hipp::Value::Integer(v)) => v.to_string(),
                        Some(hipp::Value::Real(f)) => {
                            let mut t = hipp::arena::AVec::new();
                            hipp::record::render_real(f, &mut t);
                            String::from_utf8_lossy(t.as_slice()).into_owned()
                        }
                        Some(hipp::Value::Text(b) | hipp::Value::Blob(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                    })
                    .collect();
                out.extend(cells.join("|").split('\n').map(str::to_string));
            }
            Ok(Step::Done) => return true,
            Err(_) => return false,
        }
    }
}

fn hipp_run(script: &str) -> Run {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut out = Vec::new();
        for s in split(script) {
            if !rows(&mut db, &s, &mut out).await {
                return (out, false);
            }
        }
        (out, true)
    })
}

fn oracle_run(script: &str) -> Run {
    let out = std::process::Command::new(common::oracle())
        .arg(":memory:")
        .arg(script)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("oracle runs");
    let rows = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    (rows, out.status.success())
}

/// Every line of `[name]` on both engines.
fn check(name: &str) {
    let mut bad = String::new();
    let mut ran = 0;
    for (setup, sql) in group(name) {
        let script = format!("{setup}{sql}");
        let (o, h) = (oracle_run(&script), hipp_run(&script));
        ran += usize::from(o.1);
        if o != h {
            bad.push_str(&format!("{script}\n  pin : {o:?}\n  hipp: {h:?}\n"));
        }
    }
    assert!(bad.is_empty(), "{bad}");
    // Agreement on errors alone would prove little.
    assert!(ran > 0, "every line of {name} fails on the pin");
}

#[test]
fn true_and_false_are_column_names_first() {
    check("truth");
}

#[test]
fn insert_select_writes_each_row_before_it_reads_the_next() {
    check("insert_select");
}

#[test]
fn text_with_a_nul_byte_is_a_real_number() {
    check("nul_text");
}

#[test]
fn create_table_as_reads_its_own_placeholder_row() {
    check("ctas");
}

#[test]
fn in_lists_may_start_with_a_parenthesised_select() {
    check("in_list");
}

#[test]
fn compound_order_by_takes_an_expression_of_a_core() {
    check("order_by");
}

#[test]
fn offset_is_an_alias_where_no_limit_clause_can_be() {
    check("offset");
}

#[test]
fn an_unread_from_subquery_never_runs() {
    check("unread");
}

#[test]
fn a_subquery_reads_an_alias_of_a_joining_subquery() {
    check("alias");
}

#[test]
fn outer_aggregates_may_hold_subqueries() {
    check("outer_agg");
}

#[cfg(feature = "window")]
#[test]
fn a_subquerys_aggregate_beside_a_window_call_groups_first() {
    check("window_agg");
}

#[cfg(feature = "triggers")]
#[test]
fn update_from_writes_a_view_through_its_trigger() {
    check("view_from");
}

#[cfg(feature = "triggers")]
#[test]
fn trigger_values_keep_new_and_old_names() {
    check("trig_values");
}

#[cfg(feature = "nested_from")]
#[test]
fn parenthesised_joins_match_the_pin() {
    check("nested");
}

/// Without the leaf a parenthesised join is a parse error, never a
/// different join.
#[cfg(not(feature = "nested_from"))]
#[test]
fn parenthesised_joins_are_refused_without_the_leaf() {
    for sql in [
        "SELECT * FROM (a)",
        "SELECT * FROM (a, b)",
        "SELECT * FROM a LEFT JOIN (a a2 JOIN b USING (id)) ON 1",
    ] {
        let script = format!("CREATE TABLE a(id, x);CREATE TABLE b(id, y);{sql}");
        assert_eq!(hipp_run(&script), (Vec::new(), false), "{sql}");
    }
}

/// Parentheses past the parser's depth limit (1,247 levels; the pin's is
/// 1,245) fail with an error, on a test thread's stack too.
#[cfg(feature = "nested_from")]
#[test]
fn deep_parentheses_end_in_an_error() {
    for n in [3_000, 100_000] {
        let sql = format!(
            "CREATE TABLE a(x);SELECT count(*) FROM {}a{}",
            "(".repeat(n),
            ")".repeat(n)
        );
        assert_eq!(hipp_run(&sql), (Vec::new(), false), "{n} levels");
    }
}
