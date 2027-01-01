//! Profiling workload (valgrind --tool=callgrind target): tables
//! keyed by something other than a rowid, as a web service keeps them.
//! Sessions have a TEXT primary key and an index on their user;
//! daily page counters are a WITHOUT ROWID table bumped by an UPSERT.
//! n sessions are opened in one transaction, then 2n requests each
//! read a session by its token (1 in 8 unknown) and count a page view,
//! some list a user's sessions, and a day is reported and expired.
//! In-memory storage, prepared statements, the public Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_keys
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_keys 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1_000)
}

/// A session token: 32 hex digits, spread over the key space.
fn token(i: i64) -> String {
    let a = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let b = (a ^ (a >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    format!("{b:016x}{a:016x}")
}

fn main() {
    let n = n();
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
        sql!("CREATE TABLE sessions (token TEXT PRIMARY KEY, user INTEGER, seen INTEGER)");
        sql!("CREATE INDEX sessions_user ON sessions(user)");
        sql!(
            "CREATE TABLE views (page TEXT, day INTEGER, hits INTEGER, \
             PRIMARY KEY (page, day)) WITHOUT ROWID"
        );
        sql!("BEGIN");
        {
            let mut open = db
                .prepare("INSERT INTO sessions VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                open.bind_text(1, &token(i)).expect("bind");
                open.bind_i64(2, i * 7 % (n / 4 + 1)).expect("bind");
                open.bind_i64(3, i).expect("bind");
                run!(&mut open);
            }
        }
        sql!("COMMIT");
        sql!("BEGIN");
        for day in 0..4 {
            {
                let mut find = db
                    .prepare("SELECT user FROM sessions WHERE token = ?1")
                    .await
                    .expect("prepare");
                for r in 0..n / 2 {
                    let key = (day * n + r) * 7919 % (n + n / 7) + 1;
                    find.bind_text(1, &token(key)).expect("bind");
                    run!(&mut find);
                }
            }
            {
                let mut count = db
                    .prepare(
                        "INSERT INTO views VALUES (?1, ?2, 1) \
                         ON CONFLICT (page, day) DO UPDATE SET hits = hits + 1",
                    )
                    .await
                    .expect("prepare");
                for r in 0..n / 2 {
                    let page = format!("/articles/{}", r * r % (n / 5 + 1));
                    count.bind_text(1, &page).expect("bind");
                    count.bind_i64(2, day).expect("bind");
                    run!(&mut count);
                }
            }
            {
                let mut list = db
                    .prepare("SELECT seen FROM sessions WHERE user = ?1")
                    .await
                    .expect("prepare");
                for r in 0..n / 10 {
                    list.bind_i64(1, r * 31 % (n / 4 + 1)).expect("bind");
                    run!(&mut list);
                }
            }
        }
        sql!("COMMIT");
        sql!("SELECT hits FROM views WHERE day = 3 ORDER BY hits DESC LIMIT 10");
        sql!("SELECT sum(hits) FROM views WHERE page = '/articles/4'");
        sql!("DELETE FROM views WHERE day = 0");
        sql!("SELECT sum(hits) * 1000 + count(*) FROM views");
        println!("{total}");
    });
}
