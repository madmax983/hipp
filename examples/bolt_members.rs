//! Profiling workload (valgrind --tool=callgrind target): set
//! membership in subqueries, as reports and clean-up jobs use it.
//! Customers and orders are loaded through bound INSERTs in one
//! transaction, then `[NOT] IN (SELECT ...)` finds customers without
//! recent orders, orders of an unsubscribed address, and orphan rows
//! to update and delete, on in-memory storage through the public
//! Connection API. No query has an index to use for the set, so each
//! outer row is tested against the subquery's rows.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_members
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_members 1000
//!   callgrind_annotate --inclusive=yes cg.out
//! A second argument `load` stops after the inserts, to subtract them.

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn main() {
    let mut args = std::env::args().skip(1);
    let n: i64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(500);
    let load_only = args.next().is_some_and(|a| a == "load");
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total = total * 31 + st.column_i64(0).unwrap_or(-1);
                }
            }};
        }
        run!("CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT, region INTEGER)");
        run!("CREATE TABLE orders (id INTEGER PRIMARY KEY, cust INTEGER, email TEXT, day INTEGER)");
        run!("CREATE TABLE unsubscribed (email TEXT COLLATE NOCASE)");
        run!("BEGIN");
        {
            let mut st = db
                .prepare("INSERT INTO customers VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                st.reset();
                st.bind_i64(1, i).expect("bind");
                st.bind_text(2, &format!("user{i}@example.com"))
                    .expect("bind");
                st.bind_i64(3, i % 7).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        {
            let mut st = db
                .prepare("INSERT INTO orders VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=n {
                // One order in ten is of a customer no longer there.
                let cust = (i * 7919) % (n + n / 10) + 1;
                st.reset();
                st.bind_i64(1, i).expect("bind");
                st.bind_i64(2, cust).expect("bind");
                st.bind_text(3, &format!("user{cust}@example.com"))
                    .expect("bind");
                st.bind_i64(4, i % 365).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        run!("INSERT INTO unsubscribed SELECT upper(email) FROM customers WHERE id % 5 = 0");
        run!("COMMIT");
        if !load_only {
            // Customers without a recent order.
            run!(
                "SELECT count(*) FROM customers WHERE id NOT IN \
                 (SELECT cust FROM orders WHERE day > 90)"
            );
            // Who may be written to, by region (a NOCASE set).
            run!(
                "SELECT region, count(*) FROM customers WHERE region < 5 AND email COLLATE NOCASE \
                 NOT IN (SELECT email FROM unsubscribed) GROUP BY region"
            );
            // Orders at an address of one region.
            run!(
                "SELECT count(*) FROM orders WHERE email IN \
                 (SELECT email FROM customers WHERE region = 3)"
            );
            // Orphans: mark the old ones, then remove them all.
            run!(
                "UPDATE orders SET day = -1 WHERE day < 30 AND cust NOT IN \
                 (SELECT id FROM customers)"
            );
            run!("DELETE FROM orders WHERE cust NOT IN (SELECT id FROM customers)");
            run!("SELECT count(*) FROM orders");
        }
        println!("{total}");
    });
}
