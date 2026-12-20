//! Profiling workload (valgrind --tool=callgrind target): analytics.
//! A sales table filled by a bound INSERT, then an index built over the
//! populated table, window-function queries (running totals, ranks,
//! moving averages per partition), and a recursive CTE, on in-memory
//! storage through the public Connection API. Each phase can run on
//! its own (second argument) so its share of the total can be measured.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_window
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_window 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn main() {
    let mut args = std::env::args().skip(1);
    let n: i64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(1_000);
    let phase = args.next().unwrap_or_else(|| "all".into());
    let on = |p: &str| phase == "all" || phase == p;
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total = total.wrapping_add(st.column_i64(0).unwrap_or(0));
                }
            }};
        }
        run!(
            "CREATE TABLE sales (id INTEGER PRIMARY KEY, region TEXT, rep INTEGER, day INTEGER, amount REAL)"
        );
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO sales VALUES (?1, ?2, ?3, ?4, ?5)")
                .await
                .expect("prepare");
            let regions = ["north", "south", "east", "west", "central"];
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                ins.bind_text(2, regions[(i * 7 % 5) as usize])
                    .expect("bind");
                ins.bind_i64(3, (i * 31) % 40).expect("bind");
                ins.bind_i64(4, (i * 13) % 365).expect("bind");
                ins.bind_f64(5, ((i * 7919) % 1000) as f64 / 4.0)
                    .expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        if on("index") {
            run!("CREATE INDEX sales_rep_day ON sales(rep, day)");
            run!("CREATE INDEX sales_region ON sales(region, amount)");
        }
        if on("window") {
            run!("SELECT id, SUM(amount) OVER (PARTITION BY rep ORDER BY day, id) FROM sales");
            run!("SELECT id, RANK() OVER (PARTITION BY region ORDER BY amount DESC) FROM sales");
            run!("SELECT id, ROW_NUMBER() OVER (ORDER BY day, id) FROM sales");
            run!(
                "SELECT id, AVG(amount) OVER (PARTITION BY rep ORDER BY day ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING) FROM sales"
            );
            run!("SELECT rep, LAG(amount) OVER (PARTITION BY rep ORDER BY day, id) FROM sales");
        }
        if on("cte") {
            run!(format!(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {}) SELECT x FROM c",
                20 * n
            ));
            run!(format!(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {}) SELECT SUM(s.rep) FROM c JOIN sales s ON s.id = c.x",
                n
            ));
        }
        println!("{total}");
    });
}
