//! Profiling workload (valgrind --tool=callgrind target): documents
//! larger than a page. Bound INSERTs of ~6 KiB TEXT bodies (each
//! spills to overflow pages) in one transaction, then point reads
//! of whole bodies by rowid, `length()` over every row, and a
//! `substr` of each, on in-memory storage through the public
//! Connection API.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_overflow
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_overflow 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

fn n() -> i64 {
    std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(500)
}

fn body(i: i64) -> String {
    let mut s = String::with_capacity(6200);
    while s.len() < 6000 + (i % 200) as usize {
        s.push_str(&format!(
            "doc {i} line {} lorem ipsum dolor sit amet; ",
            s.len()
        ));
    }
    s
}

fn main() {
    let n = n();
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
        run!("CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT)");
        run!("BEGIN");
        {
            let mut st = db
                .prepare("INSERT INTO docs VALUES (?1, ?2, ?3)")
                .await
                .expect("prepare");
            for i in 1..=n {
                st.reset();
                st.bind_i64(1, i).expect("bind");
                st.bind_text(2, &format!("title {i}")).expect("bind");
                st.bind_text(3, &body(i)).expect("bind");
                while st.step().await.expect("step") == Step::Row {}
            }
        }
        run!("COMMIT");
        {
            let mut st = db
                .prepare("SELECT body FROM docs WHERE id = ?1")
                .await
                .expect("prepare");
            for i in (1..=n).step_by(3) {
                st.reset();
                st.bind_i64(1, i).expect("bind");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_bytes(0).map_or(0, |t| t.len() as i64);
                }
            }
        }
        run!("SELECT SUM(length(body)) FROM docs");
        run!("SELECT COUNT(*) FROM docs WHERE substr(body, 5, 2) = '10'");
        println!("{total}");
    });
}
