//! Profiling workload (valgrind --tool=callgrind target): deleting
//! parents whose children are indexed on their key. A project tracker
//! with `PRAGMA foreign_keys = ON` loads N tasks (N / 10 projects, N / 20
//! members, 2 N comments, a task_details row for every other task), then
//! deletes tasks one at a time (comments and details go by CASCADE), whole
//! projects (two levels), members (SET NULL), and tries to delete labels
//! still in use (RESTRICT). In-memory storage, public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_cascade
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_cascade 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const SCHEMA: &[&str] = &[
    "PRAGMA foreign_keys = ON",
    "CREATE TABLE members (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    "CREATE TABLE labels (name TEXT PRIMARY KEY, color TEXT)",
    "CREATE TABLE projects (id INTEGER PRIMARY KEY, title TEXT NOT NULL)",
    "CREATE TABLE tasks (id INTEGER PRIMARY KEY,
        project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        assignee INTEGER REFERENCES members(id) ON DELETE SET NULL,
        label TEXT REFERENCES labels(name) ON DELETE RESTRICT,
        title TEXT NOT NULL)",
    "CREATE TABLE task_details (task_id INTEGER PRIMARY KEY
        REFERENCES tasks(id) ON DELETE CASCADE, notes TEXT)",
    "CREATE TABLE comments (id INTEGER PRIMARY KEY,
        task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
        body TEXT NOT NULL)",
    "CREATE INDEX tasks_project ON tasks(project_id)",
    "CREATE INDEX tasks_assignee ON tasks(assignee)",
    "CREATE INDEX tasks_label ON tasks(label)",
    "CREATE INDEX comments_task ON comments(task_id)",
];

const LOAD: &[&str] = &[
    "BEGIN",
    "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ?1 / 20)
     INSERT INTO members SELECT i, 'member ' || i FROM c",
    "WITH RECURSIVE c(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM c WHERE i < 19 AND ?1)
     INSERT INTO labels SELECT 'label-' || i, 'red' FROM c",
    "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ?1 / 10)
     INSERT INTO projects SELECT i, 'project ' || i FROM c",
    "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ?1)
     INSERT INTO tasks SELECT i, i * 7 % (?1 / 10) + 1, i * 11 % (?1 / 20) + 1,
         'label-' || (i / 10 % 20), 'task number ' || i FROM c",
    "INSERT INTO task_details SELECT id, 'notes for ' || title FROM tasks WHERE id % 2 AND ?1",
    "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ?1 * 2)
     INSERT INTO comments SELECT i, i * 13 % ?1 + 1, 'comment number ' || i FROM c",
    "COMMIT",
];

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
        .max(100)
}

fn main() {
    let n = n();
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        for sql in SCHEMA {
            let mut st = db.prepare(sql).await.expect("prepare");
            while st.step().await.expect("step") == Step::Row {}
        }
        for sql in LOAD {
            let mut st = db.prepare(sql).await.expect("prepare");
            if sql.contains("?1") {
                st.bind_i64(1, n).expect("bind");
            }
            while st.step().await.expect("step") == Step::Row {}
        }
        // Each statement is prepared once and stepped per id.
        for (sql, first, last, by) in [
            ("DELETE FROM tasks WHERE id = ?1", 3, n, 10),
            ("DELETE FROM projects WHERE id = ?1", 1, n / 10, 10),
            ("DELETE FROM members WHERE id = ?1", 1, n / 20, 5),
        ] {
            let mut st = db.prepare(sql).await.expect("prepare");
            for id in (first..=last).step_by(by) {
                st.bind_i64(1, id).expect("bind");
                assert_eq!(st.step().await.expect("step"), Step::Done);
                st.reset();
            }
        }
        // Every label is still in use.
        for i in 0..20 {
            let sql = format!("DELETE FROM labels WHERE name = 'label-{i}'");
            let mut st = db.prepare(&sql).await.expect("prepare");
            assert!(st.step().await.is_err(), "label-{i} is in use");
        }
        for sql in [
            "SELECT COUNT(*), SUM(id), COUNT(assignee), SUM(assignee) FROM tasks",
            "SELECT COUNT(*), SUM(id), SUM(task_id), COUNT(DISTINCT task_id) FROM comments",
            "SELECT COUNT(*), SUM(task_id), 0, 0 FROM task_details",
            "SELECT (SELECT COUNT(*) FROM projects), (SELECT COUNT(*) FROM members),
                (SELECT COUNT(*) FROM labels), 0",
        ] {
            let mut st = db.prepare(sql).await.expect("prepare");
            while st.step().await.expect("step") == Step::Row {
                let v: Vec<i64> = (0..4).map(|c| st.column_i64(c).unwrap_or(0)).collect();
                println!("{v:?}");
            }
        }
    });
}
