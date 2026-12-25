//! Runs a script on hipp and on the pinned oracle, statement by statement,
//! and compares each one's rows and error message. A test includes it
//! with `#[path = "common/pair.rs"] mod pair;` next to `mod common;`.

use crate::common;
use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step, Value};
use std::io::Write;
use std::path::Path;

/// A statement's rows, and its error's message if it failed.
pub type Answer = (Vec<String>, Option<String>);

async fn answer(db: &mut Connection<FileStorage>, sql: &str) -> Answer {
    let mut rows = Vec::new();
    let Ok(mut q) = db.prepare(&format!("{sql};")).await else {
        return (rows, Some(db.error_message()));
    };
    loop {
        match q.step().await {
            Ok(Step::Row) => {
                let cells: Vec<String> = (0..q.column_count())
                    .map(|i| match q.column_value(i) {
                        Some(Value::Integer(v)) => v.to_string(),
                        Some(Value::Real(v)) => format!("{v:?}"),
                        Some(Value::Text(b) | Value::Blob(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        Some(Value::Null) | None => String::new(),
                    })
                    .collect();
                rows.push(cells.join("|"));
            }
            Ok(Step::Done) => return (rows, None),
            Err(_) => break,
        }
    }
    drop(q);
    (rows, Some(db.error_message()))
}

/// hipp's answers to `stmts` on the database at `db`.
pub fn hipp_run(db: &Path, stmts: &[String]) -> Vec<Answer> {
    block_on(async {
        let fs = FileStorage::open(db).expect("fs open");
        let mut c = Connection::open(fs, Config::default()).await.expect("open");
        let mut out = Vec::new();
        for s in stmts {
            out.push(answer(&mut c, s).await);
        }
        c.close().await.expect("close");
        out
    })
}

/// The oracle's.
pub fn oracle_run(db: &Path, stmts: &[String]) -> Vec<Answer> {
    let mut child = std::process::Command::new(common::oracle())
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("oracle runs");
    let mut input = String::new();
    // The line each statement starts at.
    let mut starts = Vec::new();
    for (i, s) in stmts.iter().enumerate() {
        input.push_str(&format!("SELECT '#~{i}';\n"));
        starts.push(input.matches('\n').count() + 1);
        input.push_str(&format!("{s};\n"));
    }
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(input.as_bytes()).expect("write");
    drop(stdin);
    let out = child.wait_with_output().expect("oracle finishes");
    let mut answers: Vec<Answer> = vec![(Vec::new(), None); stmts.len()];
    let mut text: Vec<String> = vec![String::new(); stmts.len()];
    let mut cur = 0;
    for l in String::from_utf8_lossy(&out.stdout).split_inclusive('\n') {
        match l.trim_end().strip_prefix("#~").and_then(|n| n.parse().ok()) {
            Some(n) => cur = n,
            None => text[cur].push_str(l),
        }
    }
    for (a, t) in answers.iter_mut().zip(text) {
        a.0 = t.lines().map(str::to_string).collect();
    }
    for l in String::from_utf8_lossy(&out.stderr).lines() {
        if let Some((n, message)) = l
            .split_once("near line ")
            .and_then(|(_, r)| r.split_once(": "))
            .and_then(|(n, m)| Some((n.parse::<usize>().ok()?, m)))
        {
            let i = starts.partition_point(|s| *s <= n);
            // (The shell adds the result code to some.)
            answers[i - 1].1 = Some(message.to_string());
        }
    }
    answers
}

/// Both engines' answers to `stmts` must agree; returns them.
pub fn same(tag: &str, stmts: &[String]) -> Vec<Answer> {
    let h = hipp_run(&common::temp_db(&format!("v17pair-{tag}-h")), stmts);
    let o = oracle_run(&common::temp_db(&format!("v17pair-{tag}-o")), stmts);
    for (i, (h, o)) in h.iter().zip(&o).enumerate() {
        // (A stored text may hold line breaks.)
        let h = (h.0.join("\n"), &h.1);
        let o = (o.0.join("\n"), &o.1);
        assert_eq!(h, o, "{tag}: {}\nscript:\n{}", stmts[i], stmts.join(";\n"));
    }
    h
}

/// A script's statements, one to a line (`\\n` is a line break).
pub fn lines(script: &str) -> Vec<String> {
    script
        .lines()
        .map(|l| l.trim().replace("\\n", "\n"))
        .filter(|l| !l.is_empty())
        .collect()
}
