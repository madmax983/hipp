//! Profiling workload (strace -c / callgrind target): an on-disk
//! database through `FileStorage` in rollback-journal mode, the way an
//! application logging events uses it. n autocommit INSERTs (one
//! transaction each), one batched transaction of n more, an UPDATE,
//! point reads by primary key, a reopen and a full scan, all through
//! the public Connection API.
//!
//! Reproduce (syscall counts, deterministic):
//!   cargo build --release --example bolt_file
//!   strace -f -c -o sc.txt target/release/examples/bolt_file 500 /tmp/bolt.db
//! Instruction counts:
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_file
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_file 500 /tmp/bolt.db

use hipp::storage::block_on;
use hipp::{Config, Connection, FileStorage, Step};

fn main() {
    let mut args = std::env::args().skip(1);
    let n: i64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(500);
    let path = args.next().map_or_else(
        || std::env::temp_dir().join(format!("hipp-bolt-file-{}.db", std::process::id())),
        std::path::PathBuf::from,
    );
    let _ = std::fs::remove_file(&path);
    let mut total = 0i64;
    block_on(async {
        let mut db = Connection::open(FileStorage::open(&path).expect("open"), Config::default())
            .await
            .expect("open");
        macro_rules! run {
            ($db:expr, $sql:expr) => {{
                let mut st = $db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    total += st.column_i64(0).unwrap_or(0);
                }
            }};
        }
        run!(
            db,
            "CREATE TABLE ev (id INTEGER PRIMARY KEY, kind INTEGER, msg TEXT)"
        );
        run!(db, "CREATE INDEX ev_kind ON ev(kind)");
        // Autocommit: one transaction per row.
        {
            let mut ins = db
                .prepare("INSERT INTO ev (kind, msg) VALUES (?1, ?2)")
                .await
                .expect("prepare");
            for i in 0..n {
                ins.bind_i64(1, i % 17).expect("bind");
                ins.bind_text(2, &format!("event number {i} with some payload text"))
                    .expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        // One batched transaction.
        run!(db, "BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO ev (kind, msg) VALUES (?1, ?2)")
                .await
                .expect("prepare");
            for i in 0..n {
                ins.bind_i64(1, i % 17).expect("bind");
                ins.bind_text(2, &format!("batched event {i} with some payload text"))
                    .expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!(db, "COMMIT");
        run!(db, "UPDATE ev SET msg = msg || '!' WHERE kind = 3");
        {
            let mut q = db
                .prepare("SELECT id, kind FROM ev WHERE id = ?1")
                .await
                .expect("prepare");
            for k in 0..n {
                q.bind_i64(1, (k * 7919) % (2 * n) + 1).expect("bind");
                while q.step().await.expect("step") == Step::Row {
                    total += q.column_i64(1).unwrap_or(0);
                }
                q.reset();
            }
        }
        db.close().await.expect("close");
        let mut db = Connection::open(FileStorage::open(&path).expect("open"), Config::default())
            .await
            .expect("reopen");
        run!(db, "SELECT count(*) FROM ev WHERE kind = 5");
        run!(db, "SELECT sum(length(msg)) FROM ev");
        db.close().await.expect("close");
    });
    let _ = std::fs::remove_file(&path);
    println!("{total}");
}
