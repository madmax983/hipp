//! Profiling workload (valgrind --tool=callgrind target): SELECT
//! DISTINCT over columns with many distinct values. Loads a page-view
//! log through one bound INSERT, then asks the questions such a log is
//! kept for: which visitors read which section, which addresses signed
//! up (NOCASE), the latest active visitors, who a campaign reached, and
//! the few distinct sections. On in-memory storage through the public
//! Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_distinct
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_distinct 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const SECTIONS: [&str; 8] = [
    "home", "docs", "blog", "pricing", "support", "jobs", "forum", "about",
];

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
        // Every row counts by its position, so the sum also checks the
        // order the rows come in.
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                let mut at = 0i64;
                while st.step().await.expect("step") == Step::Row {
                    at += 1;
                    let v = st.column_i64(0).unwrap_or(0);
                    total = (total * 31 + at * 7 + v) % 1_000_000_007;
                }
            }};
        }
        run!(
            "CREATE TABLE views (id INTEGER PRIMARY KEY, visitor INTEGER, \
             email TEXT COLLATE NOCASE, section TEXT, day INTEGER, campaign INTEGER)"
        );
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO views VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
                .await
                .expect("prepare");
            // About n / 2 visitors, a few of them much more active than
            // the rest (the product of two uniform draws).
            let visitors = (n / 2).max(1);
            let mut seed = 42u64;
            let mut draw = |m: i64| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 33) as i64) % m
            };
            for i in 1..=n {
                let visitor = draw(visitors) * (draw(1_000) + 1) / 1_000 + 1;
                let user = if draw(2) == 0 { "User" } else { "user" };
                let email = format!("{user}.{visitor}@example.com");
                let section = SECTIONS[draw(8) as usize];
                ins.reset();
                ins.bind_i64(1, i).expect("bind");
                ins.bind_i64(2, visitor).expect("bind");
                ins.bind_text(3, &email).expect("bind");
                ins.bind_text(4, section).expect("bind");
                ins.bind_i64(5, i * 90 / n).expect("bind");
                ins.bind_i64(6, draw(12)).expect("bind");
                while ins.step().await.expect("step") == Step::Row {}
            }
        }
        run!("COMMIT");
        run!("SELECT DISTINCT section FROM views");
        run!("SELECT DISTINCT visitor, section FROM views");
        run!("SELECT DISTINCT email FROM views");
        run!("SELECT DISTINCT visitor FROM views ORDER BY visitor DESC LIMIT 20");
        run!(
            "SELECT count(*) FROM (SELECT DISTINCT visitor, day FROM views \
             WHERE campaign < 6)"
        );
        println!("{total}");
    });
}
