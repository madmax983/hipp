//! Profiling workload (valgrind --tool=callgrind target): OLTP point
//! writes. A table with a secondary index, loaded through one prepared
//! INSERT, then prepared `UPDATE ... WHERE id = ?1` statements bound
//! and stepped per key (a REAL counter bump, a TEXT rewrite, and an
//! indexed-column move), on in-memory storage through the public
//! Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_update
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_update 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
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
        run!("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, name TEXT, v REAL)");
        run!("CREATE INDEX t_g ON t(g)");
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO t VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                ins.bind_i64(2, i % 50).expect("bind");
                ins.bind_text(3, &format!("name-{i}")).expect("bind");
                ins.bind_f64(4, i as f64 + 0.5).expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        run!("BEGIN");
        {
            // Visit keys in a scattered order so updates touch every leaf.
            let key = |i: i64| (i * 7919) % n + 1;
            let mut bump = db
                .prepare("UPDATE t SET v = v + 1.0 WHERE id = ?1")
                .await
                .expect("prepare");
            for i in 0..n {
                bump.bind_i64(1, key(i)).expect("bind");
                assert_eq!(bump.step().await.expect("step"), Step::Done);
                bump.reset();
            }
            drop(bump);
            let mut rename = db
                .prepare("UPDATE t SET name = ?2 WHERE id = ?1")
                .await
                .expect("prepare");
            for i in 0..n {
                rename.bind_i64(1, key(i)).expect("bind");
                rename.bind_text(2, &format!("renamed-{i}")).expect("bind");
                assert_eq!(rename.step().await.expect("step"), Step::Done);
                rename.reset();
            }
            drop(rename);
            let mut regroup = db
                .prepare("UPDATE t SET g = ?2 WHERE id = ?1")
                .await
                .expect("prepare");
            for i in 0..n {
                regroup.bind_i64(1, key(i)).expect("bind");
                regroup.bind_i64(2, (i * 3) % 50).expect("bind");
                assert_eq!(regroup.step().await.expect("step"), Step::Done);
                regroup.reset();
            }
        }
        run!("COMMIT");
        run!("SELECT COUNT(*) FROM t WHERE name LIKE 'renamed-%'");
        run!("SELECT CAST(SUM(v) AS INTEGER) FROM t");
        run!("SELECT SUM(g) FROM t");
        println!("{total}");
    });
}
