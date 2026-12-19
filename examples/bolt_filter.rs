//! Profiling workload (valgrind --tool=callgrind target): filtered scans
//! and aggregates. Loads the bench fixture (`bench/src/lib.rs`: `t` and
//! `u` with n rows each, bound through prepared INSERTs, then the two
//! secondary indexes), then runs the bench suite's filter / aggregate /
//! subquery queries 5x each, on in-memory storage through the public
//! Connection API. The argument after n picks one query (0-based) or
//! `load` for the load phase alone, so per-query cost is a subtraction.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_filter
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_filter 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

const QUERIES: &[&str] = &[
    "SELECT CAST(SUM(v) AS INTEGER) FROM t",
    "SELECT COUNT(*) FROM t WHERE v > 100.0 AND g % 3 = 1",
    "SELECT COUNT(*) FROM t WHERE g BETWEEN 10 AND 19",
    "SELECT g, COUNT(*), SUM(v) FROM t GROUP BY g",
    "SELECT COUNT(*) FROM u JOIN t ON t.g = u.w WHERE u.id <= 200",
    "SELECT COUNT(*) FROM t WHERE id IN (SELECT t_id FROM u WHERE w = 5)",
];

fn main() {
    let mut args = std::env::args().skip(1);
    let n: i64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(2_000);
    let pick = args.next();
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total = total.wrapping_add(match st.column_value(0) {
                        Some(Value::Integer(i)) => i,
                        Some(Value::Real(f)) => f as i64,
                        _ => 0,
                    });
                }
            }};
        }
        run!("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, name TEXT, v REAL)");
        run!("CREATE TABLE u (id INTEGER PRIMARY KEY, t_id INTEGER, w INTEGER)");
        run!("BEGIN");
        {
            let mut ins_t = db
                .prepare("INSERT INTO t VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins_t.bind_i64(1, i).expect("bind");
                ins_t.bind_i64(2, i % 50).expect("bind");
                ins_t.bind_text(3, &format!("name-{i}")).expect("bind");
                ins_t.bind_f64(4, i as f64 + 0.5).expect("bind");
                assert_eq!(ins_t.step().await.expect("step"), Step::Done);
                ins_t.reset();
            }
        }
        {
            let mut ins_u = db
                .prepare("INSERT INTO u VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins_u.bind_i64(1, i).expect("bind");
                ins_u.bind_i64(2, (i * 7) % n + 1).expect("bind");
                ins_u.bind_i64(3, i % 13).expect("bind");
                assert_eq!(ins_u.step().await.expect("step"), Step::Done);
                ins_u.reset();
            }
        }
        run!("COMMIT");
        run!("CREATE INDEX t_g ON t(g)");
        run!("CREATE INDEX u_t ON u(t_id)");
        let which: Vec<usize> = match pick.as_deref() {
            Some("load") => Vec::new(),
            Some(q) => vec![q.parse().expect("query index")],
            None => (0..QUERIES.len()).collect(),
        };
        for q in which {
            for _ in 0..5 {
                run!(QUERIES[q]);
            }
        }
        println!("checksum {total}");
    });
}
