//! hipp vs SQLite 3.54.1 on identical workloads.
//!
//! Every benchmark group has two functions, `hipp` and `sqlite`, which run
//! the same SQL (see `hipp_bench`'s `QUERIES`, `LOOKUPS` and fixtures).
//! Both engines are in memory unless the group name starts with `file/`.
//!
//!     cargo bench --manifest-path bench/Cargo.toml
//!     cargo xtask bench report   # markdown table from target/criterion
//!
//! `HIPP_BENCH_ROWS` sets the fixture size (default 5000). Pass a filter
//! after `--` to run some groups only, e.g. `-- join/`.
#![allow(clippy::missing_panics_doc)]
// Benchmarks abort on an engine error: there is nothing to measure.
#![allow(clippy::expect_used, clippy::unwrap_used)]
// Criterion idiom: `c`, `b`, `g`; `h` / `s` are the two engines.
#![allow(clippy::many_single_char_names)]

use std::hint::black_box;
use std::time::Duration;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use hipp::{FileStorage, MemStorage};
use hipp_bench::{
    Engine, Hipp, INDEXES, LOOKUPS, QUERIES, SCHEMA, Sqlite, lookup_keys, rows, t_rows, u_rows,
};

fn hipp_mem() -> Hipp<MemStorage> {
    Hipp::open(MemStorage::new()).expect("open hipp")
}

fn sqlite_mem() -> Sqlite {
    Sqlite::memory().expect("open sqlite")
}

fn schema(e: &mut impl Engine) {
    for s in SCHEMA {
        e.exec(s).expect("schema");
    }
}

fn loaded<E: Engine>(mut e: E, n: i64) -> E {
    e.load_fixture(n).expect("fixture");
    e
}

fn bench_queries(c: &mut Criterion) {
    let n = rows();
    let mut h = loaded(hipp_mem(), n);
    let mut s = loaded(sqlite_mem(), n);
    for q in QUERIES {
        let mut g = c.benchmark_group(q.name);
        g.bench_function("hipp", |b| {
            b.iter(|| black_box(h.checksum(black_box(q.sql)).expect(q.name)));
        });
        g.bench_function("sqlite", |b| {
            b.iter(|| black_box(s.checksum(black_box(q.sql)).expect(q.name)));
        });
        g.finish();
    }
}

fn bench_lookups(c: &mut Criterion) {
    let n = rows();
    let keys = lookup_keys(n);
    let mut h = loaded(hipp_mem(), n);
    let mut s = loaded(sqlite_mem(), n);
    for l in LOOKUPS {
        let mut g = c.benchmark_group(l.name);
        g.throughput(Throughput::Elements(keys.len() as u64));
        g.bench_function("hipp", |b| {
            b.iter(|| black_box(h.lookups(l.sql, &keys).expect(l.name)));
        });
        g.bench_function("sqlite", |b| {
            b.iter(|| black_box(s.lookups(l.sql, &keys).expect(l.name)));
        });
        g.finish();
    }

    // The same rowid lookup, prepared from literal SQL text every time:
    // parse + plan cost per statement.
    let mut g = c.benchmark_group("lookup/rowid_unprepared");
    g.throughput(Throughput::Elements(keys.len() as u64));
    let sqls: Vec<String> = keys
        .iter()
        .map(|k| format!("SELECT v FROM t WHERE id = {k}"))
        .collect();
    g.bench_function("hipp", |b| {
        b.iter(|| {
            for q in &sqls {
                black_box(h.checksum(q).expect("lookup"));
            }
        });
    });
    g.bench_function("sqlite", |b| {
        b.iter(|| {
            for q in &sqls {
                black_box(s.checksum(q).expect("lookup"));
            }
        });
    });
    g.finish();
}

fn bench_inserts(c: &mut Criterion) {
    let n = rows();
    let t = t_rows(n);
    let u = u_rows(n);

    let mut g = c.benchmark_group("insert/prepared_txn");
    g.throughput(Throughput::Elements((t.len() + u.len()) as u64));
    g.bench_function("hipp", |b| {
        b.iter_batched(
            || {
                let mut e = hipp_mem();
                schema(&mut e);
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let mut e = sqlite_mem();
                schema(&mut e);
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.finish();

    // Inserting into tables that already carry their secondary indexes.
    let mut g = c.benchmark_group("insert/prepared_txn_indexed");
    g.throughput(Throughput::Elements((t.len() + u.len()) as u64));
    g.bench_function("hipp", |b| {
        b.iter_batched(
            || {
                let mut e = hipp_mem();
                schema(&mut e);
                for s in INDEXES {
                    e.exec(s).expect("index");
                }
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let mut e = sqlite_mem();
                schema(&mut e);
                for s in INDEXES {
                    e.exec(s).expect("index");
                }
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.finish();

    let mut g = c.benchmark_group("insert/literal_sql_txn");
    g.throughput(Throughput::Elements(t.len() as u64));
    g.bench_function("hipp", |b| {
        b.iter_batched(
            || {
                let mut e = hipp_mem();
                schema(&mut e);
                e
            },
            |mut e| e.insert_literal(&t).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let mut e = sqlite_mem();
                schema(&mut e);
                e
            },
            |mut e| e.insert_literal(&t).expect("insert"),
            BatchSize::LargeInput,
        );
    });
    g.finish();
}

fn bench_writes(c: &mut Criterion) {
    let n = rows();

    // CREATE INDEX over a loaded table (fresh fixture each iteration).
    let mut g = c.benchmark_group("ddl/create_index");
    g.throughput(Throughput::Elements(n.cast_unsigned()));
    let idx = "CREATE INDEX t_name ON t(name)";
    g.bench_function("hipp", |b| {
        b.iter_batched(
            || loaded(hipp_mem(), n),
            |mut e| e.exec(idx).expect("index"),
            BatchSize::LargeInput,
        );
    });
    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || loaded(sqlite_mem(), n),
            |mut e| e.exec(idx).expect("index"),
            BatchSize::LargeInput,
        );
    });
    g.finish();

    // An indexed UPDATE of 1/50 of the table, in place (it only grows v).
    let upd = "UPDATE t SET v = v + 1 WHERE g = 7";
    let mut h = loaded(hipp_mem(), n);
    let mut s = loaded(sqlite_mem(), n);
    let mut g = c.benchmark_group("write/update_indexed");
    g.bench_function("hipp", |b| b.iter(|| h.exec(upd).expect("update")));
    g.bench_function("sqlite", |b| b.iter(|| s.exec(upd).expect("update")));
    g.finish();

    // DELETE a range then put it back, in one transaction (net no change).
    let mut g = c.benchmark_group("write/delete_reinsert");
    let back: Vec<_> = t_rows(n).into_iter().filter(|r| r.g == 11).collect();
    let del = "DELETE FROM t WHERE g = 11";
    let cycle = |e: &mut dyn FnMut(&str)| {
        e("BEGIN");
        e(del);
        for r in &back {
            e(&hipp_bench::literal_insert(r));
        }
        e("COMMIT");
    };
    g.bench_function("hipp", |b| {
        b.iter(|| cycle(&mut |q| h.exec(q).expect("write")));
    });
    g.bench_function("sqlite", |b| {
        b.iter(|| cycle(&mut |q| s.exec(q).expect("write")));
    });
    g.finish();
}

/// File-backed: both engines write a real file with their default
/// durability (journal + fsync on commit), so this includes I/O.
fn bench_file(c: &mut Criterion) {
    let n = rows();
    let t = t_rows(n);
    let u = u_rows(n);
    let dir = std::env::temp_dir().join(format!("hipp-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let fresh = |name: &str| {
        let p = dir.join(name);
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
        }
        p
    };

    let mut g = c.benchmark_group("file/insert_prepared_txn");
    g.throughput(Throughput::Elements((t.len() + u.len()) as u64));
    g.sample_size(20);
    g.bench_function("hipp", |b| {
        b.iter_batched(
            || {
                let mut e =
                    Hipp::open(FileStorage::open(fresh("h.db")).expect("file")).expect("open");
                schema(&mut e);
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::PerIteration,
        );
    });
    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let mut e = Sqlite::file(&fresh("s.db")).expect("open");
                schema(&mut e);
                e
            },
            |mut e| e.insert_prepared(&t, &u).expect("insert"),
            BatchSize::PerIteration,
        );
    });
    g.finish();

    // Reads from a loaded file (warm OS cache): the pager path.
    let mut h = loaded(
        Hipp::open(FileStorage::open(fresh("hr.db")).expect("file")).expect("open"),
        n,
    );
    let mut s = loaded(Sqlite::file(&fresh("sr.db")).expect("open"), n);
    let keys = lookup_keys(n);
    for (name, run) in [
        ("file/scan_group_by", None),
        ("file/lookup_rowid", Some(LOOKUPS[0].sql)),
    ] {
        let mut g = c.benchmark_group(name);
        let agg = "SELECT g, COUNT(*), SUM(v) FROM t GROUP BY g";
        g.bench_function("hipp", |b| {
            b.iter(|| match run {
                Some(q) => black_box(h.lookups(q, &keys).expect(name)),
                None => black_box(h.checksum(agg).expect(name)),
            });
        });
        g.bench_function("sqlite", |b| {
            b.iter(|| match run {
                Some(q) => black_box(s.lookups(q, &keys).expect(name)),
                None => black_box(s.checksum(agg).expect(name)),
            });
        });
        g.finish();
    }
    drop((h, s));
    let _ = std::fs::remove_dir_all(&dir);
}

fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(3))
        .sample_size(30)
}

criterion_group! {
    name = benches;
    config = config();
    targets = bench_queries, bench_lookups, bench_inserts, bench_writes, bench_file
}
criterion_main!(benches);
