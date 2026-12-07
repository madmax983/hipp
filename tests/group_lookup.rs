//! GROUP BY finds each row's group, and DISTINCT aggregates find each
//! value's earlier copy, by binary search over the keys seen so far
//! (Bolt). Those searches must match exactly what the old linear
//! scans matched: equality under each key's collation, INTEGER and
//! REAL equal by value, NULLs one group, many groups in scrambled
//! order. Runs without the oracle; the expected answers are SQLite's.

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step, Value};

async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut st = db.prepare(sql).await.expect("prepare");
    let n = st.column_count();
    let mut out = Vec::new();
    while st.step().await.expect("step") == Step::Row {
        let mut cols = Vec::new();
        for i in 0..n {
            cols.push(match st.column_value(i) {
                Some(Value::Integer(v)) => v.to_string(),
                Some(Value::Real(v)) => format!("{v:?}"),
                Some(Value::Text(b) | Value::Blob(b)) => String::from_utf8_lossy(b).into_owned(),
                _ => String::new(),
            });
        }
        out.push(cols.join("|"));
    }
    out
}

#[test]
fn groups_by_collation_and_value() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        rows(
            &mut db,
            "CREATE TABLE t (k INTEGER, a, b TEXT COLLATE NOCASE, c TEXT COLLATE RTRIM)",
        )
        .await;
        rows(&mut db, "BEGIN").await;
        // 1000 rows over 300 keys, arriving in scrambled order.
        for i in 0..1000 {
            let k = (i * 7919) % 300;
            rows(&mut db, &format!("INSERT INTO t (k) VALUES ({k})")).await;
        }
        for (a, b, c) in [
            ("1", "'a'", "'x'"),
            ("1.0", "'A'", "'x '"),
            ("NULL", "'b'", "'x  '"),
            ("2", "'B'", "'y'"),
            ("NULL", "NULL", "NULL"),
            ("'1'", "'a'", "' x'"),
            ("2.5", "'c'", "'y '"),
        ] {
            rows(
                &mut db,
                &format!("INSERT INTO t (k, a, b, c) VALUES (-1, {a}, {b}, {c})"),
            )
            .await;
        }
        rows(&mut db, "COMMIT").await;

        let got = rows(&mut db, "SELECT k, count(*) FROM t WHERE k >= 0 GROUP BY k").await;
        let mut want = vec![0u32; 300];
        for i in 0..1000u32 {
            want[((i * 7919) % 300) as usize] += 1;
        }
        let want: Vec<String> = want
            .iter()
            .enumerate()
            .map(|(k, n)| format!("{k}|{n}"))
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            rows(&mut db, "SELECT count(DISTINCT k) FROM t WHERE k >= 0").await,
            ["300"]
        );

        let q = |s: &'static str| s;
        assert_eq!(
            rows(
                &mut db,
                q("SELECT a, count(*) FROM t WHERE k < 0 GROUP BY a")
            )
            .await,
            ["|2", "1|2", "2|1", "2.5|1", "1|1"]
        );
        assert_eq!(
            rows(
                &mut db,
                q("SELECT b, count(*) FROM t WHERE k < 0 GROUP BY b")
            )
            .await,
            ["|1", "a|3", "b|2", "c|1"]
        );
        assert_eq!(
            rows(
                &mut db,
                q("SELECT c, count(*) FROM t WHERE k < 0 GROUP BY c")
            )
            .await,
            ["|1", " x|1", "x|3", "y|2"]
        );
        assert_eq!(
            rows(
                &mut db,
                q("SELECT b, c, count(*) FROM t WHERE k < 0 GROUP BY b, c")
            )
            .await,
            ["||1", "a| x|1", "a|x|2", "b|x  |1", "B|y|1", "c|y |1"]
        );
        assert_eq!(
            rows(
                &mut db,
                q(
                    "SELECT count(DISTINCT a), count(DISTINCT b), count(DISTINCT c), \
                   count(DISTINCT b COLLATE BINARY) FROM t WHERE k < 0"
                )
            )
            .await,
            ["4|3|3|5"]
        );
        assert_eq!(
            rows(
                &mut db,
                q("SELECT group_concat(DISTINCT b) FROM t WHERE k < 0")
            )
            .await,
            ["a,b,c"]
        );
    });
}
