# Benchmarks: hipp vs SQLite

`bench/` times identical workloads on hipp and on SQLite **3.54.1**, the
build hipp is pinned to (rusqlite 0.43's bundled amalgamation, source id
`2026-10-16 14:45:20 555e07ef...`; `bench/tests/pin.rs` checks it). It
measures; it does not gate. For deterministic instruction counts of hipp
alone, see [`perf-baselines.md`](perf-baselines.md).

`bench/` is its own Cargo workspace (the root `Cargo.toml` excludes it), so
the core keeps zero dependencies and `cargo test --workspace` never builds
SQLite's C.

## Running

    cargo bench --manifest-path bench/Cargo.toml          # ~4 min
    cargo xtask bench report > results.md                 # markdown table
    cargo xtask bench smoke                                # what CI runs on a PR
    cargo bench --manifest-path bench/Cargo.toml -- join/   # some groups only
    HIPP_BENCH_ROWS=20000 cargo bench --manifest-path bench/Cargo.toml

`cargo test --manifest-path bench/Cargo.toml` checks that both engines give
the same answer for every benchmarked query (`bench/tests/agree.rs`), so a
fast wrong answer can never pass for a win. In CI, the `Bench` workflow
lints, runs those tests and runs every benchmark once on each pull request;
its manual dispatch does the full timed run and writes the table below to
the job summary (GitHub runners are noisy: compare ratios, not times).

## What runs

The fixture is `t(id INTEGER PRIMARY KEY, g, name, v)` and `u(id INTEGER
PRIMARY KEY, t_id, w)`, N rows each (default 5000), with indexes `t(g)` and
`u(t_id)`. Both engines are in memory except the `file/` groups, which use a
real file with each engine's default durability (rollback journal, fsync on
commit). Every call prepares its statement afresh on both sides (no
statement cache), and `lookup/` binds 1000 keys to one prepared statement.

| group | workload |
|---|---|
| `scan/*` | full-table COUNT(*), SUM over a real, LIKE and expression filters |
| `sort/*` | ORDER BY ... LIMIT 10 (top-N) and a full sort on text |
| `index/range_count` | COUNT over an index range |
| `aggregate/*` | GROUP BY with COUNT + SUM, COUNT(DISTINCT) |
| `join/*` | join on the rowid with a filter; join through a secondary index |
| `subquery/in_select` | `id IN (SELECT ...)` |
| `lookup/*` | 1000 point lookups: by rowid, by secondary index, and by rowid prepared from literal SQL each time |
| `insert/*` | 2 × N prepared inserts in one transaction (with and without indexes); N literal-SQL inserts |
| `ddl/create_index` | CREATE INDEX over a loaded table |
| `write/*` | an indexed UPDATE of 1/50 of the table; DELETE + re-INSERT of 1/50 in one transaction |
| `file/*` | bulk insert to a file; GROUP BY and rowid lookups read from a file |

## Results

First run: main at 4e272c3 (v0.17 in progress), xl profile (default features),
5000 rows, cloud VM (4 vCPU Intel Xeon 2.1 GHz), `cargo bench` with
`opt-level = 3`, thin LTO. Medians; above 1x means hipp is slower.

| benchmark | hipp | sqlite 3.54.1 | hipp / sqlite |
|---|---:|---:|---:|
| `aggregate/distinct` | 1.91 ms | 254 µs | 7.5x |
| `aggregate/group_by` | 7.17 ms | 948 µs | 7.6x |
| `ddl/create_index` | 34 ms | 675 µs | 50.5x |
| `file/insert_prepared_txn` | 71 ms | 4.39 ms | 16.2x |
| `file/lookup_rowid` | 6.67 ms | 2.37 ms | 2.8x |
| `file/scan_group_by` | 9.77 ms | 993 µs | 9.8x |
| `index/range_count` | 348 µs | 26.9 µs | 12.9x |
| `insert/literal_sql_txn` | 33.5 ms | 7.35 ms | 4.6x |
| `insert/prepared_txn` | 52 ms | 2.54 ms | 20.5x |
| `insert/prepared_txn_indexed` | 110 ms | 5.51 ms | 20.1x |
| `join/index_lookup` | 11.2 ms | 614 µs | 18.3x |
| `join/rowid_filtered` | 7.65 ms | 167 µs | 45.9x |
| `lookup/rowid` | 6.23 ms | 352 µs | 17.7x |
| `lookup/rowid_unprepared` | 10.5 ms | 1.57 ms | 6.7x |
| `lookup/secondary_index` | 9.32 ms | 443 µs | 21.0x |
| `scan/count_star` | 1.54 ms | 1.26 µs | 1225.3x |
| `scan/filter_expr` | 1.69 ms | 213 µs | 7.9x |
| `scan/filter_like` | 1.81 ms | 215 µs | 8.4x |
| `scan/sum_real` | 1.07 ms | 145 µs | 7.4x |
| `sort/order_by_limit` | 3.22 ms | 785 µs | 4.1x |
| `sort/order_by_text` | 3.39 ms | 932 µs | 3.6x |
| `subquery/in_select` | 9.09 ms | 215 µs | 42.2x |
| `write/delete_reinsert` | 8.49 ms | 217 µs | 39.0x |
| `write/update_indexed` | 376 µs | 37 µs | 10.2x |

Reading it:

- hipp is 4x to 50x slower than SQLite on most workloads at this size;
  sorts, literal-SQL inserts and unprepared lookups (where SQLite also
  pays for parsing) are closest.
- `scan/count_star` is SQLite's `OP_Count` shortcut, which reads the
  B-tree's page counts instead of visiting rows; hipp visits every row.
- A prepared lookup is only about 1.7x faster than preparing from text in
  hipp, against about 4.5x in SQLite: hipp re-plans a prepared statement
  on each bind (issue #52).
- The rowid join, `IN (SELECT ...)`, CREATE INDEX and the delete /
  re-insert cycle have the widest gaps (39x to 50x); bulk inserts, the
  index join and indexed lookups are around 20x.

The perf issues (#9, #49, #52) track the work; this page only measures.
When a change moves these numbers, re-run and replace the table with the
commit it was measured at.
