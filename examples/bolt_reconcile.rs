//! Profiling workload (valgrind --tool=callgrind target): a
//! reconciliation report. Payments booked in a ledger are matched
//! against the lines of a bank statement by reference with FULL and
//! RIGHT JOINs: about 3% of each side is missing on the other, some
//! amounts differ, and a customer without a payment must still show.
//! Bound INSERTs, `MemStorage`, the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_reconcile
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_reconcile 500
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(500)
}

const REPORTS: [&str; 4] = [
    // What does not reconcile: missing on a side, or another amount.
    "SELECT coalesce(l.id, 0) * 3 + coalesce(b.line, 0) \
     FROM ledger l FULL JOIN bank b ON b.ref = l.ref \
     WHERE l.id IS NULL OR b.line IS NULL OR l.cents <> b.cents \
     ORDER BY coalesce(l.ref, b.ref)",
    // The totals of both sides.
    "SELECT count(*) + count(l.id) + count(b.line) + sum(l.cents) - sum(b.cents) \
     FROM ledger l FULL JOIN bank b USING (ref)",
    // Bank lines nobody booked.
    "SELECT b.line FROM ledger l RIGHT JOIN bank b ON l.ref = b.ref WHERE l.id IS NULL",
    // Payments per customer, those without one included.
    "SELECT c.id * 7 + count(l.id) + coalesce(sum(l.cents), 0) \
     FROM ledger l RIGHT JOIN customer c ON l.customer = c.id GROUP BY c.id",
];

fn main() {
    let n = n();
    let customers = n / 5 + 1;
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }};
        }
        run!("CREATE TABLE customer (id INTEGER PRIMARY KEY, name TEXT)");
        run!(
            "CREATE TABLE ledger (id INTEGER PRIMARY KEY, customer INTEGER, ref TEXT, cents INTEGER)"
        );
        run!("CREATE TABLE bank (line INTEGER PRIMARY KEY, ref TEXT, cents INTEGER)");
        run!("CREATE INDEX ledger_customer ON ledger(customer)");
        run!("CREATE INDEX ledger_ref ON ledger(ref)");
        run!("CREATE INDEX bank_ref ON bank(ref)");
        run!("BEGIN");
        {
            let mut st = db
                .prepare("INSERT INTO customer VALUES (?1, ?2)")
                .await
                .expect("prepare");
            for i in 1..=customers {
                st.reset();
                st.bind_i64(1, i).expect("bind");
                st.bind_text(2, &format!("customer {i}")).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        {
            let mut st = db
                .prepare("INSERT INTO ledger VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in (1..=n).filter(|i| i % 31 != 0) {
                st.reset();
                st.bind_i64(1, i).expect("bind");
                st.bind_i64(2, i * 7 % customers + 1).expect("bind");
                st.bind_text(3, &format!("PAY-{i:06}")).expect("bind");
                st.bind_i64(4, i * 37 % 9000 + 100).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        {
            // The bank's lines come in another order.
            let mut st = db
                .prepare("INSERT INTO bank VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for line in 1..=n {
                let i = (line * 7919) % n + 1;
                if i % 37 == 0 {
                    continue;
                }
                let off = i64::from(i % 41 == 0);
                st.reset();
                st.bind_i64(1, line).expect("bind");
                st.bind_text(2, &format!("PAY-{i:06}")).expect("bind");
                st.bind_i64(3, i * 37 % 9000 + 100 + off).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        run!("COMMIT");
        for sql in REPORTS {
            run!(sql);
        }
        println!("{total}");
    });
}
