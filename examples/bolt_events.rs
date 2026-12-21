//! Profiling workload (valgrind --tool=callgrind target): an event log.
//! A table with two secondary indexes that exist while rows arrive, so
//! every bound INSERT also maintains both indexes; then the reads an
//! app issues against such a log: a user's latest events
//! (`ORDER BY ts DESC LIMIT`), a time-window count through the `ts`
//! index, and a per-kind breakdown over a window. In-memory storage,
//! through the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_events
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_events 2000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(2_000)
}

const KINDS: [&str; 5] = ["click", "view", "login", "logout", "purchase"];

fn main() {
    let n = n();
    let users = (n / 20).max(1);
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
            "CREATE TABLE events (id INTEGER PRIMARY KEY, user_id INTEGER, \
             ts INTEGER, kind TEXT, payload TEXT)"
        );
        run!("CREATE INDEX events_user_ts ON events(user_id, ts)");
        run!("CREATE INDEX events_ts ON events(ts)");
        run!("BEGIN");
        {
            let mut st = db
                .prepare("INSERT INTO events (user_id, ts, kind, payload) VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 0..n {
                // Users interleave; timestamps rise with jitter.
                let user = (i * 7919) % users;
                let ts = 1_700_000_000 + i * 3 + (i * 31) % 5;
                st.reset();
                st.bind_i64(1, user).expect("bind");
                st.bind_i64(2, ts).expect("bind");
                st.bind_text(3, KINDS[(i % 5) as usize]).expect("bind");
                st.bind_text(4, &format!("{{\"seq\":{i},\"ref\":\"r{}\"}}", i % 97))
                    .expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        run!("COMMIT");
        {
            let mut st = db
                .prepare(
                    "SELECT id, ts, kind FROM events WHERE user_id = ?1 \
                     ORDER BY ts DESC LIMIT 10",
                )
                .await
                .expect("prepare");
            for u in 0..users {
                st.reset();
                st.bind_i64(1, u).expect("bind");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }
        }
        {
            let mut st = db
                .prepare("SELECT COUNT(*) FROM events WHERE ts BETWEEN ?1 AND ?2")
                .await
                .expect("prepare");
            for w in (0..n).step_by(50) {
                let lo = 1_700_000_000 + w * 3;
                st.reset();
                st.bind_i64(1, lo).expect("bind");
                st.bind_i64(2, lo + 300).expect("bind");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }
        }
        run!(format!(
            "SELECT kind, COUNT(*) FROM events WHERE ts >= {} GROUP BY kind",
            1_700_000_000 + n * 3 / 2
        ));
        println!("{total}");
    });
}
