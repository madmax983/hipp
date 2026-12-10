//! Profiling workload (valgrind --tool=callgrind target): the read and
//! write queries where `docs/benchmarks.md` shows hipp furthest behind
//! the pin. The fixture is `bench/`'s: `t(id, g, name, v)` and
//! `u(id, t_id, w)`, n rows each, indexes on `t(g)` and `u(t_id)`. Then
//! three rounds of a rowid join with a filter, a join through the
//! secondary index, an `IN (SELECT ...)` and a DELETE + literal
//! re-INSERT of 1/50 of `t` in one transaction, on in-memory storage
//! through the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_query
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_query 2000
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
                    total = total
                        .wrapping_mul(31)
                        .wrapping_add(st.column_i64(0).unwrap_or(0));
                }
            }};
        }
        run!("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, name TEXT, v REAL)");
        run!("CREATE TABLE u (id INTEGER PRIMARY KEY, t_id INTEGER, w INTEGER)");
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
        {
            let mut ins = db
                .prepare("INSERT INTO u VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                ins.bind_i64(2, (i * 7) % n + 1).expect("bind");
                ins.bind_i64(3, i % 13).expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        run!("CREATE INDEX t_g ON t(g)");
        run!("CREATE INDEX u_t ON u(t_id)");
        for _ in 0..3 {
            run!("SELECT COUNT(*) FROM t JOIN u ON u.t_id = t.id WHERE u.w = 3");
            run!("SELECT COUNT(*) FROM u JOIN t ON t.g = u.w WHERE u.id <= 200");
            run!("SELECT COUNT(*) FROM t WHERE id IN (SELECT t_id FROM u WHERE w = 5)");
            run!("BEGIN");
            run!("DELETE FROM t WHERE g = 11");
            for i in (11..=n).step_by(50) {
                run!(format!(
                    "INSERT INTO t VALUES ({i}, 11, 'name-{i}', {}.5)",
                    i
                ));
            }
            run!("COMMIT");
        }
        run!("SELECT COUNT(*), SUM(g) FROM t");
        println!("{total}");
    });
}
