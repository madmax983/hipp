//! Profiling workload (valgrind --tool=callgrind target): recursive
//! CTEs over an adjacency-list tree. An organisation of N people,
//! each with a manager, loaded through one prepared INSERT; then the
//! usual questions, on in-memory storage through the public
//! Connection API: everyone under the root with their depth, the
//! teams under a few managers, the management chain above a few
//! people, and the headcount per depth.
//!
//! Reproduce (instruction counts, deterministic):
//!   CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release --example bolt_tree
//!   valgrind --tool=callgrind --callgrind-out-file=cg.out \
//!     target/release/examples/bolt_tree 1000
//!   callgrind_annotate --inclusive=yes cg.out

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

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
        let (mut rows, mut total) = (0i64, 0i64);
        macro_rules! run {
            ($sql:expr) => {{
                let mut st = db.prepare(&$sql[..]).await.expect("prepare");
                while st.step().await.expect("step") == Step::Row {
                    rows += 1;
                    total += st.column_i64(0).unwrap_or(0) * 7 + st.column_i64(1).unwrap_or(0);
                }
            }};
        }
        run!("CREATE TABLE org (id INTEGER PRIMARY KEY, boss INTEGER, name TEXT, pay INTEGER)");
        run!("CREATE INDEX org_boss ON org(boss)");
        run!("BEGIN");
        {
            let mut ins = db
                .prepare("INSERT INTO org VALUES (?1, ?2, ?3, ?4)")
                .await
                .expect("prepare");
            for i in 1..=n {
                ins.bind_i64(1, i).expect("bind");
                // Person 1 has no boss; everyone else has about six
                // direct reports at most.
                if i == 1 {
                    ins.bind_null(2).expect("bind");
                } else {
                    ins.bind_i64(2, (i + 4) / 6).expect("bind");
                }
                ins.bind_text(3, &format!("person-{i}")).expect("bind");
                ins.bind_i64(4, 1_000 + i * 37 % 900).expect("bind");
                assert_eq!(ins.step().await.expect("step"), Step::Done);
                ins.reset();
            }
        }
        run!("COMMIT");
        // Everyone under the root, with their depth.
        run!(
            "WITH RECURSIVE tree(id, depth) AS (
               SELECT id, 0 FROM org WHERE boss IS NULL
               UNION ALL
               SELECT o.id, t.depth + 1 FROM org o JOIN tree t ON o.boss = t.id)
             SELECT id, depth FROM tree"
        );
        // The headcount and payroll of a few managers' teams.
        for m in 2..=6 {
            run!(format!(
                "WITH RECURSIVE team(id, pay) AS (
                   SELECT id, pay FROM org WHERE id = {m}
                   UNION ALL
                   SELECT o.id, o.pay FROM org o, team WHERE o.boss = team.id)
                 SELECT count(*), sum(pay) FROM team"
            ));
        }
        // The management chain above a few people.
        for k in 0..20 {
            run!(format!(
                "WITH RECURSIVE chain(id, boss) AS (
                   SELECT id, boss FROM org WHERE id = {}
                   UNION ALL
                   SELECT o.id, o.boss FROM org o JOIN chain c ON o.id = c.boss)
                 SELECT id, boss FROM chain",
                n - k * n / 40
            ));
        }
        // The headcount per depth.
        run!(
            "WITH RECURSIVE tree(id, depth) AS (
               SELECT id, 0 FROM org WHERE boss IS NULL
               UNION
               SELECT o.id, t.depth + 1 FROM org o JOIN tree t ON o.boss = t.id)
             SELECT depth, count(*) FROM tree GROUP BY depth ORDER BY depth"
        );
        println!("{rows} rows, checksum {total}");
    });
}
