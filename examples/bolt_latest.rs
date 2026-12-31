//! Profiling workload (valgrind --tool=callgrind target): reads that
//! need a few rows from one end of a table or an index. An event log
//! of n rows, then what an application asks of it: the last id, the
//! newest rows, a feed read page by page (keyset pagination), the
//! first and last time stamp, and one kind's newest rows. In-memory
//! storage, driven through the public Connection API.
//!
//! The number of queries does not depend on n, so the reads' cost
//! should hardly grow with it.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_latest
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_latest 2000
//!   callgrind_annotate --inclusive=yes cg.out
//!
//! A second argument `load` stops after the load, for its share.

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn main() {
    let mut args = std::env::args().skip(1);
    let n: i64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(1_000);
    let load_only = args.next().is_some_and(|a| a == "load");
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        let mut total = 0i64;
        // Runs a statement; the last row's first two columns.
        macro_rules! run {
            ($sql:expr $(, $arg:expr)*) => {{
                let mut st = db.prepare($sql).await.expect("prepare");
                let args: &[i64] = &[$($arg),*];
                for (i, a) in (1..).zip(args) {
                    st.bind_i64(i, *a).expect("bind");
                }
                let mut last = (0, 0);
                while st.step().await.expect("step") == Step::Row {
                    last = (st.column_i64(0).unwrap_or(0), st.column_i64(1).unwrap_or(0));
                    total = total.wrapping_mul(31).wrapping_add(last.0 ^ last.1);
                }
                last
            }};
        }
        run!("CREATE TABLE events (id INTEGER PRIMARY KEY, at INTEGER, kind INTEGER, body TEXT)");
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO events VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                // Time stamps that arrive slightly out of order.
                ins.bind_i64(2, 1_700_000_000 + i * 10 + (i * 7919) % 97)
                    .expect("bind");
                ins.bind_i64(3, i % 20).expect("bind");
                ins.bind_text(4, &format!("event {i} happened"))
                    .expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        run!("CREATE INDEX events_at ON events(at)");
        run!("CREATE INDEX events_kind ON events(kind, at)");
        if !load_only {
            for round in 0..10 {
                run!("SELECT max(id) FROM events");
                run!("SELECT min(at) FROM events");
                run!("SELECT max(at) FROM events");
                run!("SELECT id, at, body FROM events ORDER BY id DESC LIMIT 10");
                run!(
                    "SELECT id, at, body FROM events WHERE kind = ?1 ORDER BY at DESC LIMIT 10",
                    round
                );
                // The feed's first three pages, newest first, and two
                // pages of an export by id.
                let mut at = i64::MAX;
                for _ in 0..3 {
                    at = run!(
                        "SELECT id, at, body FROM events WHERE at < ?1 ORDER BY at DESC LIMIT 20",
                        at
                    )
                    .1;
                }
                let mut id = n / 20 * round;
                for _ in 0..2 {
                    id = run!(
                        "SELECT id, at, body FROM events WHERE id > ?1 ORDER BY id LIMIT 20",
                        id
                    )
                    .0;
                }
            }
        }
        println!("{total}");
    });
}
