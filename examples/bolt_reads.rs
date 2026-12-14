//! Profiling workload (valgrind --tool=callgrind target): the `bench/`
//! suite's full-table reads. Loads the bench fixture (`t(id INTEGER
//! PRIMARY KEY, g, name, v)` and `u(id INTEGER PRIMARY KEY, t_id, w)`,
//! n rows each, indexes `t(g)` and `u(t_id)`) through prepared INSERTs,
//! then runs the `scan/*` queries (COUNT(*), SUM over a REAL, a LIKE
//! filter, an expression filter) 5 rounds each, preparing each one
//! afresh as `bench/` does, on in-memory storage through the public
//! Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_reads
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_reads 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
}

const READS: &[&str] = &[
    "SELECT COUNT(*) FROM t",
    "SELECT CAST(SUM(v) AS INTEGER) FROM t",
    "SELECT COUNT(*) FROM t WHERE name LIKE 'name-1%'",
    "SELECT COUNT(*) FROM t WHERE v > 100.0 AND g % 3 = 1",
];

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
        for _ in 0..5 {
            for q in READS {
                run!(q);
            }
        }
        println!("{total}");
    });
}
