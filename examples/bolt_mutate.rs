//! Profiling workload (valgrind --tool=callgrind target): sorted reads
//! and bulk mutation. A table with an index, ORDER BY over an
//! unindexed column with and without LIMIT, ranged UPDATEs and DELETEs
//! through a prepared statement, on in-memory storage through the
//! public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_mutate
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_mutate 2000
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
                ins.reset();
                ins.bind_i64(1, i).expect("bind");
                ins.bind_i64(2, (i * 37) % 101).expect("bind");
                ins.bind_text(3, &format!("name-{}", (i * 7919) % n))
                    .expect("bind");
                ins.bind_f64(4, ((i * 13) % 997) as f64 + 0.5)
                    .expect("bind");
                while ins.step().await.expect("step") == Step::Row {}
            }
        }
        run!("COMMIT");
        run!("SELECT id FROM t ORDER BY v, id");
        run!("SELECT id FROM t ORDER BY name LIMIT 20");
        run!("SELECT g, COUNT(*) FROM t GROUP BY g ORDER BY 2 DESC, 1");
        run!("BEGIN");
        {
            let mut up = db
                .prepare("UPDATE t SET v = v * 2, name = name || '-x' WHERE g = ?1")
                .await
                .expect("prepare");
            for g in 0..101 {
                up.reset();
                up.bind_i64(1, g).expect("bind");
                while up.step().await.expect("step") == Step::Row {}
            }
        }
        run!("DELETE FROM t WHERE id % 3 = 0");
        run!("DELETE FROM t WHERE g BETWEEN 10 AND 30");
        run!("COMMIT");
        run!("SELECT SUM(id) FROM t");
        println!("{total}");
    });
}
