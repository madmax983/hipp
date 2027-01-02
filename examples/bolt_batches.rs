//! Profiling workload (valgrind --tool=callgrind target): an
//! application's data layer that works in batches of ids, as an ORM's
//! eager loading does. n customers and 2n orders are inserted in one
//! transaction. Then each of 10 pages of n/10 customers loads its
//! customers and their orders by `IN (?, ?, ...)`, totals the open ones
//! and marks the page as synced. A mailing that skips a suppression list
//! of n/10 addresses (`NOT IN`) and a batch DELETE end the run.
//! In-memory storage, bound parameters, the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_batches
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_batches 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
}

/// `?, ?, ...`: `m` parameters.
fn marks(m: i64) -> String {
    vec!["?"; m as usize].join(", ")
}

fn main() {
    let n = n();
    let m = n / 10;
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($st:expr) => {{
                let st = $st;
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
                st.reset();
            }};
        }
        macro_rules! sql {
            ($sql:expr) => {
                run!(&mut db.prepare($sql).await.expect("prepare"))
            };
        }
        sql!("CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT, synced INTEGER)");
        sql!(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, \
             status TEXT, total INTEGER)"
        );
        sql!("CREATE INDEX orders_customer ON orders(customer_id)");
        sql!("BEGIN");
        {
            let mut add = db
                .prepare("INSERT INTO customers VALUES (?1, ?2, 0)")
                .await
                .expect("prepare");
            for i in 1..=n {
                add.bind_i64(1, i).expect("bind");
                add.bind_text(2, &format!("user{i}@example.com"))
                    .expect("bind");
                run!(&mut add);
            }
        }
        {
            let mut add = db
                .prepare("INSERT INTO orders VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=2 * n {
                let status = ["paid", "sent", "new", "void"][(i % 4) as usize];
                add.bind_i64(1, i).expect("bind");
                add.bind_i64(2, i * 7 % n + 1).expect("bind");
                add.bind_text(3, status).expect("bind");
                add.bind_i64(4, i % 90 + 10).expect("bind");
                run!(&mut add);
            }
        }
        sql!("COMMIT");

        for sql in [
            "SELECT id, email FROM customers WHERE id IN (",
            "SELECT id, customer_id, total FROM orders WHERE customer_id IN (",
            "SELECT sum(total) FROM orders WHERE status IN ('new', 'paid') AND customer_id IN (",
            "UPDATE customers SET synced = 1 WHERE id IN (",
        ] {
            let mut st = db
                .prepare(&format!("{sql}{})", marks(m)))
                .await
                .expect("prepare");
            for page in 0..10 {
                for k in 0..m {
                    let id = (page * m + k) * 37 % n + 1;
                    st.bind_i64(k as usize + 1, id).expect("bind");
                }
                run!(&mut st);
            }
        }
        {
            let mut mail = db
                .prepare(&format!(
                    "SELECT id FROM customers WHERE email NOT IN ({})",
                    marks(m)
                ))
                .await
                .expect("prepare");
            for k in 0..m {
                mail.bind_text(k as usize + 1, &format!("user{}@example.com", k * 13 + 1))
                    .expect("bind");
            }
            run!(&mut mail);
        }
        {
            let mut void = db
                .prepare(&format!("DELETE FROM orders WHERE id IN ({})", marks(m)))
                .await
                .expect("prepare");
            for k in 0..m {
                void.bind_i64(k as usize + 1, k * 4 + 3).expect("bind");
            }
            run!(&mut void);
        }
        sql!("SELECT sum(total) + count(*) FROM orders");
        sql!("SELECT sum(synced) FROM customers");
        println!("{total}");
    });
}
