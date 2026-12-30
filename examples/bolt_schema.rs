//! Profiling workload (valgrind --tool=callgrind target): an application's
//! first start. A migration creates the schema of N modules (each a parent
//! table, a child table, two indexes and a view) in one transaction, adds
//! one column to every tenth table as a later migration would, and then
//! writes and reads a few rows of every module. In-memory storage, driven
//! through the public Connection API. (N up to about 150 fits the default
//! catalog arena.)
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_schema
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_schema 100
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(100)
}

fn main() {
    let n = n();
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }};
        }
        run!("BEGIN");
        for i in 0..n {
            run!(format!(
                "CREATE TABLE module{i}_item (id INTEGER PRIMARY KEY, \
                 owner_id INTEGER NOT NULL, title TEXT NOT NULL, \
                 state TEXT DEFAULT 'new', created_at INTEGER)"
            ));
            run!(format!(
                "CREATE TABLE module{i}_note (id INTEGER PRIMARY KEY, \
                 item_id INTEGER NOT NULL REFERENCES module{i}_item(id), \
                 body TEXT, score REAL)"
            ));
            run!(format!(
                "CREATE INDEX module{i}_item_owner ON module{i}_item (owner_id, created_at)"
            ));
            run!(format!(
                "CREATE INDEX module{i}_note_item ON module{i}_note (item_id)"
            ));
            run!(format!(
                "CREATE VIEW module{i}_open AS SELECT id, title \
                 FROM module{i}_item WHERE state = 'new'"
            ));
        }
        run!("COMMIT");
        for i in (0..n).step_by(10) {
            run!(format!(
                "ALTER TABLE module{i}_item ADD COLUMN priority INTEGER DEFAULT 3"
            ));
        }
        run!("BEGIN");
        for i in 0..n {
            for k in 1..=3 {
                run!(format!(
                    "INSERT INTO module{i}_item (id, owner_id, title, created_at) \
                     VALUES ({k}, {}, 'item {k}', {})",
                    k % 2,
                    i * 100 + k
                ));
                run!(format!(
                    "INSERT INTO module{i}_note (item_id, body, score) \
                     VALUES ({k}, 'note', {k}.5)"
                ));
            }
        }
        run!("COMMIT");
        for i in 0..n {
            run!(format!("SELECT sum(id) FROM module{i}_open"));
            run!(format!(
                "SELECT count(*) FROM module{i}_item i \
                 JOIN module{i}_note n ON n.item_id = i.id WHERE i.owner_id = 1"
            ));
        }
        run!("SELECT count(*) FROM sqlite_schema");
        println!("{total}");
    });
}
