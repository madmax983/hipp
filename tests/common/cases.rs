//! Replays a cases file whose answers `fixtures/functions/pin.py`
//! recorded from SQLite 3.54.1 (its header describes the file).

#![allow(dead_code)]

use core::cell::Cell;
use core::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt::Write as _;

use hipp::storage::block_on;
use hipp::{
    Aggregate, Config, Connection, Context, FunctionError, FunctionFlags, MemStorage, OwnedValue,
    Step, Value, WindowAggregate,
};

fn lit(v: &Value<'_>) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Text(t) => format!("'{}'", String::from_utf8_lossy(t)),
        Value::Blob(b) => {
            b.iter().fold("x'".to_string(), |mut s, x| {
                let _ = write!(s, "{x:02x}");
                s
            }) + "'"
        }
    }
}

fn args(c: &Context<'_>) -> String {
    let all: Vec<String> = c.args().iter().map(|v| lit(&v.as_value())).collect();
    format!("({})", all.join(","))
}

/// An aggregate that shows the arguments of its current rows.
#[derive(Default)]
pub struct Rows(VecDeque<String>);

impl Rows {
    fn show(&self) -> OwnedValue {
        format!(
            "[{}]",
            self.0.iter().map(String::as_str).collect::<String>()
        )
        .into()
    }
}

impl Aggregate for Rows {
    fn step(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        self.0.push_back(args(c));
        Ok(())
    }
    fn finish(self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        Ok(self.show())
    }
}

impl WindowAggregate for Rows {
    fn inverse(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        assert_eq!(self.0.pop_front(), Some(args(c)), "rows leave in order");
        Ok(())
    }
    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        Ok(self.show())
    }
}

/// The definition that `+ kind name n flags` asks for.
pub fn define(db: &mut Connection<MemStorage>, spec: &str) {
    let w: Vec<&str> = spec.split(' ').collect();
    let (name, n) = (w[1], w[2].parse().expect("a count"));
    let fl = w[3].chars().fold(FunctionFlags::NONE, |f, c| {
        f | match c {
            'D' => FunctionFlags::DETERMINISTIC,
            'O' => FunctionFlags::DIRECT_ONLY,
            'I' => FunctionFlags::INNOCUOUS,
            _ => FunctionFlags::NONE,
        }
    });
    match w[0] {
        "a" => db.create_aggregate_function(name, n, fl, Rows::default),
        "w" => db.create_window_function(name, n, fl, Rows::default),
        "s" => {
            let tag = format!("{name}{n}");
            db.create_scalar_function(name, n, fl, move |c| Ok(format!("{tag}{}", args(c))))
        }
        "i" => db.create_scalar_function(name, n, fl, |c| Ok(c.args()[0].clone())),
        "c" => {
            let count = Cell::new(0_i64);
            db.create_scalar_function(name, n, fl, move |_| {
                count.set(count.get() + 1);
                Ok(count.get())
            })
        }
        "e" => db.create_scalar_function(name, n, fl, |c| {
            Err::<i64, _>(FunctionError::from(format!("boom {}", args(c))))
        }),
        k => panic!("unknown kind {k}"),
    }
    .expect("defined");
}

pub fn open() -> Connection<MemStorage> {
    open_on(MemStorage::new())
}

fn open_on(storage: MemStorage) -> Connection<MemStorage> {
    block_on(Connection::open(storage, Config::default())).expect("open")
}

/// Run `sql` and write its answer as `pin.py` does.
pub fn run(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let failed = block_on(async {
        let mut st = db.prepare(sql).await?;
        while let Step::Row = st.step().await? {
            let row: Vec<String> = (0..st.column_count())
                .map(|i| st.column_value(i).map_or("?".into(), |v| lit(&v)))
                .collect();
            out.push(format!("= {}", row.join("|")));
        }
        Ok::<(), hipp::Error<_>>(())
    })
    .err();
    if let Some(e) = failed {
        let code = e.result_code();
        out.push(format!("! {} {}", code.get(), db.error_message()));
    }
    out
}

/// What two answers must share for a statement in `DIFFERS`.
fn outline(answer: &[String]) -> Vec<&str> {
    answer
        .iter()
        .map(|l| match l.strip_prefix("! ") {
            Some(e) => e.split(' ').next().unwrap_or(""),
            None => "a row",
        })
        .collect()
}

/// EXPLAIN QUERY PLAN rows without the pin's program addresses.
fn plan(answer: &mut [String]) {
    for l in answer {
        if let Some((_, detail)) = l.rsplit_once('|') {
            *l = detail.to_string();
        }
    }
}

/// The order that `< name order` asks for.
fn order(name: &str) -> fn(&[u8], &[u8]) -> Ordering {
    fn length(s: &[u8]) -> usize {
        String::from_utf8_lossy(s).chars().count()
    }
    fn number(s: &[u8]) -> u64 {
        let digits = s.iter().filter(|c| c.is_ascii_digit());
        digits.fold(0, |n, c| n * 10 + u64::from(c - b'0'))
    }
    match name {
        "rev" => |a, b| b.cmp(a),
        "len" => |a, b| length(a).cmp(&length(b)),
        "fold" => |a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
        "num" => |a, b| number(a).cmp(&number(b)),
        o => panic!("unknown order {o}"),
    }
}

/// Replay `text`: hipp gives every recorded answer. The statements in
/// `differs` (by section) need only the pin's result code and number of
/// rows.
pub fn replay(text: &str, differs: &[(&str, &str)]) {
    let mut storage = MemStorage::new();
    let mut db = open();
    let mut lines = text.lines().peekable();
    let (mut section, mut wrong, mut asked) = ("", String::new(), 0);
    while let Some(line) = lines.next() {
        match line.split_at_checked(2) {
            Some(("# ", name)) => {
                section = name;
                storage = MemStorage::new();
                db = open_on(storage.clone());
            }
            Some(("+ ", spec)) => define(&mut db, spec),
            Some(("- ", spec)) => {
                let (name, n) = spec.split_once(' ').expect("name n");
                db.remove_function(name, n.parse().expect("a count"))
                    .expect("removed");
            }
            Some(("< ", spec)) => {
                let (name, o) = spec.split_once(' ').expect("name order");
                db.create_collation(name, order(o)).expect("defined");
            }
            Some(("> ", name)) => db.remove_collation(name).expect("removed"),
            None if line == "~" => {
                storage = MemStorage::from_bytes(storage.snapshot());
                db = open_on(storage.clone());
            }
            _ => {
                let mut want = Vec::new();
                while let Some(l) = lines.next_if(|l| l.starts_with("= ") || l.starts_with("! ")) {
                    want.push(l.to_string());
                }
                asked += 1;
                let mut got = run(&mut db, line);
                if line.starts_with("EXPLAIN") {
                    plan(&mut got);
                    plan(&mut want);
                }
                let same = if differs.contains(&(section, line)) {
                    outline(&got) == outline(&want)
                } else {
                    got == want
                };
                if !same {
                    let _ = writeln!(
                        wrong,
                        "[{section}] {line}\n  pin:  {want:?}\n  hipp: {got:?}"
                    );
                }
            }
        }
    }
    assert!(asked > 100, "only {asked} statements ran");
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// The value of a one-row query.
pub fn one(db: &mut Connection<MemStorage>, sql: &str) -> String {
    let rows = run(db, sql);
    assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
    rows[0].trim_start_matches("= ").to_string()
}
