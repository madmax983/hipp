//! Profiling workload (valgrind --tool=callgrind target): analytic reads.
//! Full-table scans with filters, ORDER BY sorts, GROUP BY aggregates and
//! DISTINCT (over a fixed-cardinality key and one that grows with n)
//! over an in-memory table, driven through the public
//! Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_scan
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_scan 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(2_000)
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
        run!(
            "CREATE TABLE sales (id INTEGER PRIMARY KEY, region TEXT, sku INTEGER, qty INTEGER, price REAL, cust INTEGER)"
        );
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO sales VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                ins.bind_text(2, &format!("region-{}", (i * 31) % 17))
                    .expect("bind");
                ins.bind_i64(3, (i * 7919) % 211).expect("bind");
                ins.bind_i64(4, i % 9 + 1).expect("bind");
                ins.bind_f64(5, ((i * 37) % 1000) as f64 / 10.0)
                    .expect("bind");
                // One customer per ~8 sales: a key whose cardinality grows with n.
                ins.bind_i64(6, (i * 13) % (n / 8 + 1)).expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        for _ in 0..3 {
            run!("SELECT COUNT(*) FROM sales WHERE qty > 4 AND price < 50.0");
            run!("SELECT sku FROM sales ORDER BY price DESC, id LIMIT 20");
            run!("SELECT id FROM sales ORDER BY region, sku");
            run!("SELECT COUNT(*), SUM(qty * price) FROM sales GROUP BY region");
            run!("SELECT sku, MAX(price) FROM sales GROUP BY sku ORDER BY 2 DESC");
            run!("SELECT COUNT(DISTINCT sku) FROM sales");
            run!("SELECT cust, SUM(qty * price) FROM sales GROUP BY cust");
            run!("SELECT COUNT(DISTINCT cust) FROM sales");
            run!(
                "SELECT region FROM sales WHERE region LIKE '%-1%' GROUP BY region HAVING COUNT(*) > 10"
            );
        }
        println!("{total}");
    });
}
