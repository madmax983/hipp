//! Profiling workload (valgrind --tool=callgrind target): primary-key
//! reads. One prepared `SELECT ... WHERE id = ?1` bound and stepped
//! per key (hits and misses), and a join probing the rowid B-tree once
//! per outer row, on in-memory storage through the public Connection
//! API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_lookup
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_lookup 2000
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
        // Point reads by primary key, 4 per row (1 in 8 a miss).
        {
            let mut q = db
                .prepare("SELECT id, name, v FROM t WHERE id = ?1")
                .await
                .expect("prepare");
            for k in 0..4 * n {
                let key = (k * 7919) % (n + n / 7) + 1;
                q.bind_i64(1, key).expect("bind");
                while q.step().await.expect("step") == Step::Row {
                    total += q.column_i64(0).unwrap_or(0);
                }
                q.reset();
            }
        }
        // A join probing t's rowid B-tree once per u row.
        run!("SELECT t.id FROM u JOIN t ON t.id = u.t_id WHERE u.w < 7");
        run!("SELECT SUM(t.v) FROM u, t WHERE t.id = u.id");
        println!("{total}");
    });
}
