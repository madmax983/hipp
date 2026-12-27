//! SELECT DISTINCT over more rows than one `RowSet` chunk holds: every
//! first occurrence is kept, in arrival order. The expected rows come
//! from comparing each row with every one before it.
#![cfg(feature = "full")]

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const N: i64 = 1500;

async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut st = db.prepare(sql).await.expect(sql);
    let mut out = Vec::new();
    while st.step().await.expect(sql) == Step::Row {
        out.push(match (st.column_bytes(0), st.column_i64(0)) {
            (Some(b), _) => String::from_utf8_lossy(b).into_owned(),
            (_, Some(i)) => i.to_string(),
            _ => "NULL".to_string(),
        });
    }
    out
}

fn first_of(all: &[String], same: impl Fn(&str, &str) -> bool) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for r in all {
        if !kept.iter().any(|k| same(k, r)) {
            kept.push(r.clone());
        }
    }
    kept
}

/// t(id, up, down, mix, name, pad): keys that arrive ascending,
/// descending and scattered, each value twice or more.
async fn table() -> Connection<MemStorage> {
    let mut db = Connection::open(MemStorage::new(), Config::default())
        .await
        .expect("open");
    let mut sql = vec![
        "CREATE TABLE t(id INTEGER PRIMARY KEY, up INT, down INT, mix INT, \
         name TEXT COLLATE NOCASE, pad TEXT COLLATE RTRIM)"
            .to_string(),
        "BEGIN".to_string(),
    ];
    for i in 0..N {
        let mix = i * 7919 % 700;
        let name = if i % 3 == 0 { "Name" } else { "nAME" };
        let pad = " ".repeat((i % 4) as usize);
        sql.push(format!(
            "INSERT INTO t VALUES({i}, {}, {}, {}, '{name}{mix}', 'p{mix}{pad}')",
            i / 2,
            (N - i) / 2,
            if mix % 50 == 0 {
                "NULL".to_string()
            } else {
                mix.to_string()
            },
        ));
    }
    sql.push("COMMIT".to_string());
    for s in &sql {
        rows(&mut db, s).await;
    }
    db
}

#[test]
fn keeps_the_first_of_equal_rows_in_order() {
    block_on(async {
        let mut db = table().await;
        for c in ["up", "down", "mix", "name", "pad"] {
            let all = rows(&mut db, &format!("SELECT {c} FROM t ORDER BY id")).await;
            let same = |a: &str, b: &str| match c {
                "name" => a.eq_ignore_ascii_case(b),
                "pad" => a.trim_end_matches(' ') == b.trim_end_matches(' '),
                _ => a == b,
            };
            let want = first_of(&all, same);
            assert!(want.len() > 600, "{c}: {}", want.len());
            // Streamed, then through a subquery's projection.
            for sql in [
                format!("SELECT DISTINCT {c} FROM t"),
                format!("SELECT * FROM (SELECT DISTINCT {c} FROM t LIMIT -1)"),
            ] {
                assert_eq!(rows(&mut db, &sql).await, want, "{sql}");
            }
            // OFFSET and LIMIT count distinct rows.
            let sql = format!("SELECT DISTINCT {c} FROM t LIMIT 40 OFFSET 500");
            assert_eq!(rows(&mut db, &sql).await, want[500..540], "{sql}");
        }
    });
}

#[test]
fn sorted_and_grouped_rows() {
    block_on(async {
        let mut db = table().await;
        let want: Vec<String> = (0..=N / 2).rev().map(|i| i.to_string()).collect();
        let sql = "SELECT DISTINCT down FROM t ORDER BY down DESC";
        assert_eq!(rows(&mut db, sql).await, want[..], "{sql}");
        let sql = "SELECT DISTINCT down FROM t ORDER BY down DESC LIMIT 5 OFFSET 300";
        assert_eq!(rows(&mut db, sql).await, want[300..305], "{sql}");
        // Two columns: the pair repeats, not its parts.
        let sql = "SELECT count(*) FROM (SELECT DISTINCT up, mix % 2 FROM t)";
        let pairs = rows(&mut db, "SELECT up || '/' || ifnull(mix % 2, 'n') FROM t").await;
        let n = first_of(&pairs, |a, b| a == b).len();
        assert_eq!(rows(&mut db, sql).await, [n.to_string()], "{sql}");
        let sql = "SELECT DISTINCT count(*) FROM t GROUP BY up ORDER BY 1";
        assert_eq!(rows(&mut db, sql).await, ["2"], "{sql}");
    });
}

#[test]
fn integers_equal_reals_and_never_text() {
    block_on(async {
        let mut db = table().await;
        // 1 = 1.0, x'31' and '1' differ from both; NULLs are equal.
        let sql = "SELECT DISTINCT quote(v) FROM (SELECT DISTINCT x AS v FROM \
                   (SELECT 1 AS x UNION ALL SELECT 1.0 UNION ALL SELECT '1' \
                   UNION ALL SELECT x'31' UNION ALL SELECT NULL UNION ALL SELECT NULL \
                   UNION ALL SELECT 9007199254740993 UNION ALL SELECT 9007199254740992.0 \
                   UNION ALL SELECT 9007199254740992))";
        let want = ["1", "'1'", "X'31'", "NULL", "9007199254740993"];
        assert_eq!(rows(&mut db, sql).await[..5], want);
        assert_eq!(rows(&mut db, sql).await.len(), 6);
    });
}

#[cfg(feature = "window")]
#[test]
fn window_rows() {
    block_on(async {
        let mut db = table().await;
        let sql = "SELECT DISTINCT row_number() OVER (PARTITION BY up ORDER BY id) + up \
                   FROM t ORDER BY 1";
        let want: Vec<String> = (1..=N / 2 + 1).map(|i| i.to_string()).collect();
        assert_eq!(rows(&mut db, sql).await, want, "{sql}");
    });
}
