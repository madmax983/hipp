//! The SQLite side of the benchmarks is the build hipp is pinned to.

use hipp_bench::Sqlite;

#[test]
fn bundled_sqlite_is_the_pin() {
    let (version, source_id) = Sqlite::memory().unwrap().version().unwrap();
    assert_eq!(version, "3.54.1");
    assert!(
        source_id.starts_with(
            "2026-10-16 14:45:20 555e07ef33f69a0957d24d8e555b702464a131d6f1607f4c3c1e4551e8e6ca76"
        ),
        "{source_id}"
    );
}
