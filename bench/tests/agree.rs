//! Both engines compute the same answers for every benchmarked workload,
//! so the benches never compare a fast wrong answer with a right one.

use hipp::MemStorage;
use hipp_bench::{Engine, Hipp, LOOKUPS, QUERIES, Sqlite, lookup_keys, t_rows};

/// Small enough for a debug build, big enough to cross page splits.
const N: i64 = 600;

fn both() -> (Hipp<MemStorage>, Sqlite) {
    let mut h = Hipp::open(MemStorage::new()).unwrap();
    let mut s = Sqlite::memory().unwrap();
    h.load_fixture(N).unwrap();
    s.load_fixture(N).unwrap();
    (h, s)
}

#[test]
fn every_query_agrees() {
    let (mut h, mut s) = both();
    for q in QUERIES {
        assert_eq!(h.checksum(q.sql), s.checksum(q.sql), "{}", q.name);
    }
}

#[test]
fn every_lookup_agrees() {
    let (mut h, mut s) = both();
    let keys = lookup_keys(N);
    for l in LOOKUPS {
        let a = s.lookups(l.sql, &keys).unwrap();
        assert_ne!(a, 0, "{} found nothing", l.name);
        assert_eq!(h.lookups(l.sql, &keys).unwrap(), a, "{}", l.name);
    }
}

#[test]
fn literal_inserts_match_prepared_ones() {
    let sum = "SELECT id + g + length(name) + CAST(v * 2 AS INTEGER) FROM t";
    let (mut h, mut s) = both();
    let want = s.checksum(sum).unwrap();
    assert_eq!(h.checksum(sum).unwrap(), want);
    for e in [&mut h as &mut dyn Engine, &mut s] {
        e.exec("DELETE FROM t").unwrap();
        e.insert_literal(&t_rows(N)).unwrap();
        assert_eq!(e.checksum(sum).unwrap(), want);
    }
}

#[test]
fn writes_agree() {
    let (mut h, mut s) = both();
    for e in [&mut h as &mut dyn Engine, &mut s] {
        e.exec("UPDATE t SET v = v + 1 WHERE g = 7").unwrap();
        e.exec("CREATE INDEX t_name ON t(name)").unwrap();
    }
    let q = "SELECT CAST(SUM(v) AS INTEGER) FROM t WHERE name >= 'name-3'";
    assert_eq!(h.checksum(q), s.checksum(q));
}
