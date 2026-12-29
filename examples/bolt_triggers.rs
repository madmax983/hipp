//! Profiling workload (valgrind --tool=callgrind target): an order
//! book kept by triggers. Every order line inserted checks and lowers
//! the stock, adds to its order's total and, when the stock runs low,
//! queues a reorder; status changes go to an audit log, and cancelled
//! orders put their stock back. Bound, prepared statements in one
//! transaction on in-memory storage, through the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_triggers
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_triggers 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const SCHEMA: &[&str] = &[
    "CREATE TABLE product (id INTEGER PRIMARY KEY, name TEXT NOT NULL, stock INTEGER NOT NULL, low INTEGER NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'new', total INTEGER NOT NULL DEFAULT 0)",
    "CREATE TABLE line (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, product_id INTEGER NOT NULL, qty INTEGER NOT NULL, price INTEGER NOT NULL)",
    "CREATE INDEX line_order ON line(order_id)",
    "CREATE TABLE reorder (product_id INTEGER PRIMARY KEY, asked INTEGER NOT NULL)",
    "CREATE TABLE audit (id INTEGER PRIMARY KEY, order_id INTEGER, was TEXT, became TEXT, note TEXT)",
    "CREATE TRIGGER line_check BEFORE INSERT ON line WHEN NEW.qty <= 0 \
     BEGIN SELECT RAISE(ABORT, 'quantity must be positive'); END",
    "CREATE TRIGGER line_added AFTER INSERT ON line BEGIN \
       UPDATE product SET stock = stock - NEW.qty WHERE id = NEW.product_id; \
       UPDATE orders SET total = total + NEW.qty * NEW.price WHERE id = NEW.order_id; \
     END",
    "CREATE TRIGGER stock_low AFTER UPDATE OF stock ON product \
     WHEN NEW.stock < NEW.low AND OLD.stock >= OLD.low \
     BEGIN INSERT OR IGNORE INTO reorder VALUES (NEW.id, NEW.low * 4 - NEW.stock); END",
    "CREATE TRIGGER order_status AFTER UPDATE OF status ON orders \
     WHEN NEW.status IS NOT OLD.status BEGIN \
       INSERT INTO audit(order_id, was, became, note) \
         VALUES (NEW.id, OLD.status, NEW.status, 'customer ' || NEW.customer); \
     END",
    "CREATE TRIGGER line_removed AFTER DELETE ON line BEGIN \
       UPDATE product SET stock = stock + OLD.qty WHERE id = OLD.product_id; \
     END",
];

/// n: orders. Each has three lines; there are n / 4 + 1 products.
fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
}

fn main() {
    let n = n();
    let products = n / 4 + 1;
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                let mut total = 0i64;
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
                total
            }};
        }
        /// Run one prepared statement for each set of integers.
        macro_rules! each {
            ($sql:expr, $rows:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                for row in $rows {
                    for (i, v) in row.iter().enumerate() {
                        st.bind_i64(i + 1, *v).expect("bind");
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
            "INSERT INTO product VALUES (?1, 'part-' || ?1, ?2, 20)",
            (1..=products).map(|i| [i, 30 + i % 40])
        );
        each!(
            "INSERT INTO orders(id, customer) VALUES (?1, ?2)",
            (1..=n).map(|i| [i, i * 31 % 97])
        );
        each!(
            "INSERT INTO line(order_id, product_id, qty, price) VALUES (?1, ?2, ?3, ?4)",
            (0..3 * n).map(|k| [k / 3 + 1, k * 7919 % products + 1, k % 5 + 1, k % 90 + 10])
        );
        each!(
            "UPDATE orders SET status = 'paid' WHERE id = ?1",
            (1..=n).filter(|i| i % 4 != 0).map(|i| [i])
        );
        // The orders never paid are cancelled.
        run!("UPDATE orders SET status = 'cancelled' WHERE status = 'new'");
        run!("DELETE FROM line WHERE order_id % 4 = 0");
        run!("COMMIT");
        println!(
            "{} {} {} {}",
            run!("SELECT SUM(stock * id) FROM product"),
            run!("SELECT SUM(total) FROM orders"),
            run!("SELECT SUM(asked + product_id) FROM reorder"),
            run!("SELECT SUM(id * length(was || became || note)) FROM audit"),
        );
    });
}
