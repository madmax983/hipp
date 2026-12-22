//! Profiling workload (valgrind --tool=callgrind target): an order
//! entry schema with `PRAGMA foreign_keys = ON`. Prepared INSERTs load
//! customers, products, orders and order items (every row checks its
//! parents), an AFTER INSERT trigger keeps each order's total, orders
//! change customer and status, customers are deleted (ON DELETE CASCADE
//! through two levels), then three reports read the result. In-memory
//! storage, public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_fkeys
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_fkeys 500
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const SCHEMA: &[&str] = &[
    "PRAGMA foreign_keys = ON",
    "CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT)",
    "CREATE TABLE products (id INTEGER PRIMARY KEY, sku TEXT NOT NULL UNIQUE, price INTEGER NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY,
        customer_id INTEGER NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
        status TEXT NOT NULL DEFAULT 'new', total INTEGER NOT NULL DEFAULT 0)",
    "CREATE TABLE items (id INTEGER PRIMARY KEY,
        order_id INTEGER NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
        product_id INTEGER NOT NULL REFERENCES products(id),
        qty INTEGER NOT NULL)",
    "CREATE INDEX orders_customer ON orders(customer_id)",
    "CREATE INDEX items_order ON items(order_id)",
    "CREATE INDEX items_product ON items(product_id)",
    "CREATE TRIGGER items_total AFTER INSERT ON items BEGIN
        UPDATE orders SET total = total + NEW.qty WHERE id = NEW.order_id;
     END",
];

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(500)
        .max(20)
}

/// `n` orders of 3 items each, `n / 5` customers, `n / 10` products.
fn main() {
    let n = n();
    let (customers, products) = (n / 5, n / 10);
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total = total
                        .wrapping_mul(31)
                        .wrapping_add(st.column_i64(0).unwrap_or(0));
                }
            }};
        }
        // One prepared write, stepped once per row of bindings.
        macro_rules! each {
            ($sql:expr, $rows:expr, |$i:ident| $ints:expr, $text:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                for $i in $rows {
                    let ints: &[i64] = &$ints;
                    for (k, v) in ints.iter().enumerate() {
                        st.bind_i64(k + 1, *v).expect("bind");
                    }
                    let text: Option<String> = $text;
                    if let Some(t) = text {
                        st.bind_text(ints.len() + 1, &t).expect("bind");
                    }
                    assert_eq!(st.step().await.expect("step"), Step::Done);
                    st.reset();
                }
            }};
        }
        for sql in SCHEMA {
            run!(sql);
        }
        run!("BEGIN");
        each!(
            "INSERT INTO customers (id, email) VALUES (?1, ?2)",
            1..=customers,
            |i| [i],
            Some(format!("user{i}@example.com"))
        );
        each!(
            "INSERT INTO products (id, price, sku) VALUES (?1, ?2, ?3)",
            1..=products,
            |i| [i, i * 37 % 500 + 1],
            Some(format!("SKU-{i:05}"))
        );
        each!(
            "INSERT INTO orders (id, customer_id) VALUES (?1, ?2)",
            1..=n,
            |i| [i, i * 7 % customers + 1],
            None
        );
        each!(
            "INSERT INTO items VALUES (?1, ?2, ?3, ?4)",
            1..=n * 3,
            |i| [i, (i - 1) / 3 + 1, i * 11 % products + 1, i % 5 + 1],
            None
        );
        run!("COMMIT");
        run!("BEGIN");
        each!(
            "UPDATE orders SET status = ?2 WHERE id = ?1",
            (1..=n).step_by(2),
            |i| [i],
            Some(String::from("shipped"))
        );
        each!(
            "UPDATE orders SET customer_id = ?2 WHERE id = ?1",
            (1..=n).step_by(10),
            |i| [i, i % customers + 1],
            None
        );
        each!(
            "DELETE FROM customers WHERE id = ?1",
            (1..=customers).step_by(10),
            |i| [i],
            None
        );
        run!("COMMIT");
        run!("SELECT COUNT(*) FROM items");
        run!("SELECT SUM(total) FROM orders GROUP BY status ORDER BY status");
        run!(
            "SELECT SUM(i.qty * p.price) FROM items i JOIN products p ON p.id = i.product_id
             JOIN orders o ON o.id = i.order_id WHERE o.status = 'shipped'"
        );
        println!("{total}");
    });
}
