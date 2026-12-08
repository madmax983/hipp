//! Identical workloads for hipp and SQLite, so the criterion benches in
//! `benches/vs_sqlite.rs` time the same SQL on both engines.
//!
//! Each engine implements [`Engine`]: run a statement to completion, run a
//! query and return a checksum of its first column, run one prepared
//! statement for many bound keys, and bulk-insert the fixture rows. The
//! checksums let `tests/agree.rs` prove that both engines compute the same
//! answer for every benchmarked query, so a benchmark never compares a
//! fast wrong answer with a slow right one.
//!
//! The SQLite side is rusqlite's bundled amalgamation, which is the same
//! 3.54.1 build hipp's oracle is pinned to (`tests/pin.rs` checks it).

use hipp::storage::block_on;
use hipp::{Config, Connection, Step, Storage, Value};

/// Default row count of the fixture table `t` (and of `u`). Override with
/// the `HIPP_BENCH_ROWS` environment variable.
pub const DEFAULT_ROWS: i64 = 5_000;

/// The fixture's row count: `HIPP_BENCH_ROWS`, else [`DEFAULT_ROWS`].
#[must_use]
pub fn rows() -> i64 {
    std::env::var("HIPP_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n: &i64| n > 0)
        .unwrap_or(DEFAULT_ROWS)
}

/// Schema of the fixture: `t` with a rowid key and a secondary index on
/// `g`, `u` referencing `t` with an index on `t_id`.
pub const SCHEMA: &[&str] = &[
    "CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, name TEXT, v REAL)",
    "CREATE TABLE u (id INTEGER PRIMARY KEY, t_id INTEGER, w INTEGER)",
];

/// Indexes created after the bulk load.
pub const INDEXES: &[&str] = &["CREATE INDEX t_g ON t(g)", "CREATE INDEX u_t ON u(t_id)"];

/// The prepared insert into `t`, bound with [`TRow`] values.
pub const INSERT_T: &str = "INSERT INTO t VALUES (?1, ?2, ?3, ?4)";
/// The prepared insert into `u`, bound with [`URow`] values.
pub const INSERT_U: &str = "INSERT INTO u VALUES (?1, ?2, ?3)";

/// One row of `t`.
#[derive(Debug, Clone, PartialEq)]
pub struct TRow {
    /// Rowid.
    pub id: i64,
    /// Group key, `id % 50`.
    pub g: i64,
    /// `name-<id>`.
    pub name: String,
    /// `id + 0.5`.
    pub v: f64,
}

/// One row of `u`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct URow {
    /// Rowid.
    pub id: i64,
    /// A pseudo-random `t.id`.
    pub t_id: i64,
    /// `id % 13`.
    pub w: i64,
}

/// The deterministic rows of `t` for a fixture of `n` rows.
#[must_use]
pub fn t_rows(n: i64) -> Vec<TRow> {
    (1..=n)
        .map(|i| TRow {
            id: i,
            g: i % 50,
            name: format!("name-{i}"),
            #[allow(clippy::cast_precision_loss)]
            v: i as f64 + 0.5,
        })
        .collect()
}

/// The deterministic rows of `u` for a fixture of `n` rows.
#[must_use]
pub fn u_rows(n: i64) -> Vec<URow> {
    (1..=n)
        .map(|i| URow {
            id: i,
            t_id: (i * 7) % n + 1,
            w: i % 13,
        })
        .collect()
}

/// A query benchmark: a name and the SQL both engines run.
#[derive(Debug, Clone, Copy)]
pub struct Query {
    /// Criterion group name, `area/what`.
    pub name: &'static str,
    /// The statement. Its first column is summed into the checksum.
    pub sql: &'static str,
}

/// The read-only queries timed against a loaded fixture.
pub const QUERIES: &[Query] = &[
    Query {
        name: "scan/count_star",
        sql: "SELECT COUNT(*) FROM t",
    },
    Query {
        name: "scan/sum_real",
        sql: "SELECT CAST(SUM(v) AS INTEGER) FROM t",
    },
    Query {
        name: "scan/filter_like",
        sql: "SELECT COUNT(*) FROM t WHERE name LIKE 'name-1%'",
    },
    Query {
        name: "scan/filter_expr",
        sql: "SELECT COUNT(*) FROM t WHERE v > 100.0 AND g % 3 = 1",
    },
    Query {
        name: "sort/order_by_limit",
        sql: "SELECT id FROM t ORDER BY v DESC LIMIT 10",
    },
    Query {
        name: "sort/order_by_text",
        sql: "SELECT id FROM t ORDER BY name",
    },
    Query {
        name: "index/range_count",
        sql: "SELECT COUNT(*) FROM t WHERE g BETWEEN 10 AND 19",
    },
    Query {
        name: "aggregate/group_by",
        sql: "SELECT g, COUNT(*), SUM(v) FROM t GROUP BY g",
    },
    Query {
        name: "aggregate/distinct",
        sql: "SELECT COUNT(DISTINCT w) FROM u",
    },
    Query {
        name: "join/rowid_filtered",
        sql: "SELECT COUNT(*) FROM t JOIN u ON u.t_id = t.id WHERE u.w = 3",
    },
    Query {
        name: "join/index_lookup",
        sql: "SELECT COUNT(*) FROM u JOIN t ON t.g = u.w WHERE u.id <= 200",
    },
    Query {
        name: "subquery/in_select",
        sql: "SELECT COUNT(*) FROM t WHERE id IN (SELECT t_id FROM u WHERE w = 5)",
    },
];

/// A prepared lookup: one statement run once per bound key.
#[derive(Debug, Clone, Copy)]
pub struct Lookup {
    /// Criterion group name.
    pub name: &'static str,
    /// The statement, with one parameter `?1`.
    pub sql: &'static str,
}

/// Point lookups, run for [`lookup_keys`].
pub const LOOKUPS: &[Lookup] = &[
    Lookup {
        name: "lookup/rowid",
        sql: "SELECT v FROM t WHERE id = ?1",
    },
    Lookup {
        name: "lookup/secondary_index",
        sql: "SELECT COUNT(*) FROM u WHERE t_id = ?1",
    },
];

/// Number of keys each lookup benchmark binds.
pub const LOOKUP_KEYS: i64 = 1_000;

/// The keys bound by the lookup benchmarks: spread over `1..=n`.
#[must_use]
pub fn lookup_keys(n: i64) -> Vec<i64> {
    (0..LOOKUP_KEYS).map(|k| (k * 7919) % n + 1).collect()
}

/// A failure from either engine, as text (the benches only report it).
pub type BenchResult<T> = Result<T, String>;

/// One database engine under test.
pub trait Engine {
    /// Runs `sql` to completion, discarding rows.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn exec(&mut self, sql: &str) -> BenchResult<()>;

    /// Runs `sql` and returns the wrapping sum of its first column, read
    /// as an integer (reals truncate, NULL and text count as 0) and
    /// folded in row order, so both engines can be checked to agree.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn checksum(&mut self, sql: &str) -> BenchResult<i64>;

    /// Prepares `sql` once, then binds each key as `?1`, runs it and folds
    /// the first column into a checksum, as [`Engine::checksum`] does.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn lookups(&mut self, sql: &str, keys: &[i64]) -> BenchResult<i64>;

    /// Inserts the rows with the prepared [`INSERT_T`] / [`INSERT_U`]
    /// statements inside one transaction.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn insert_prepared(&mut self, t: &[TRow], u: &[URow]) -> BenchResult<()>;

    /// Inserts the `t` rows as literal SQL text, one statement per row (so
    /// each row is parsed and planned), inside one transaction.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn insert_literal(&mut self, t: &[TRow]) -> BenchResult<()> {
        self.exec("BEGIN")?;
        for r in t {
            self.exec(&literal_insert(r))?;
        }
        self.exec("COMMIT")
    }

    /// Creates the schema, bulk-loads `n` rows into each table and builds
    /// the indexes.
    ///
    /// # Errors
    /// The engine's error, as text.
    fn load_fixture(&mut self, n: i64) -> BenchResult<()> {
        for s in SCHEMA {
            self.exec(s)?;
        }
        self.insert_prepared(&t_rows(n), &u_rows(n))?;
        for s in INDEXES {
            self.exec(s)?;
        }
        Ok(())
    }
}

/// The literal-SQL insert of one `t` row.
#[must_use]
pub fn literal_insert(r: &TRow) -> String {
    format!(
        "INSERT INTO t VALUES ({}, {}, '{}', {:?})",
        r.id, r.g, r.name, r.v
    )
}

/// Folds one first-column value into a checksum.
fn fold(acc: i64, v: i64) -> i64 {
    acc.wrapping_mul(31).wrapping_add(v)
}

#[allow(clippy::cast_possible_truncation)]
fn real_to_i64(f: f64) -> i64 {
    f as i64
}

// ---------------------------------------------------------------- hipp

/// hipp over any [`Storage`] (the benches use `MemStorage` and
/// `FileStorage`).
pub struct Hipp<S: Storage> {
    db: Connection<S>,
}

impl<S: Storage> Hipp<S>
where
    S::Error: core::fmt::Debug,
{
    /// Opens a connection on `storage` with the default [`Config`].
    ///
    /// # Errors
    /// hipp's open error, as text.
    pub fn open(storage: S) -> BenchResult<Self> {
        let db =
            block_on(Connection::open(storage, Config::default())).map_err(|e| format!("{e:?}"))?;
        Ok(Self { db })
    }
}

fn hipp_first_col<S: Storage>(st: &hipp::Statement<'_, S>) -> i64 {
    match st.column_value(0) {
        Some(Value::Integer(i)) => i,
        Some(Value::Real(f)) => real_to_i64(f),
        _ => 0,
    }
}

impl<S: Storage> Engine for Hipp<S>
where
    S::Error: core::fmt::Debug,
{
    fn exec(&mut self, sql: &str) -> BenchResult<()> {
        block_on(async {
            let mut st = self.db.prepare(sql).await?;
            while st.step().await? == Step::Row {}
            Ok(())
        })
        .map_err(|e: hipp::Error<S::Error>| format!("{e:?}"))
    }

    fn checksum(&mut self, sql: &str) -> BenchResult<i64> {
        block_on(async {
            let mut st = self.db.prepare(sql).await?;
            let mut acc = 0i64;
            while st.step().await? == Step::Row {
                acc = fold(acc, hipp_first_col(&st));
            }
            Ok(acc)
        })
        .map_err(|e: hipp::Error<S::Error>| format!("{e:?}"))
    }

    fn lookups(&mut self, sql: &str, keys: &[i64]) -> BenchResult<i64> {
        block_on(async {
            let mut st = self.db.prepare(sql).await?;
            let mut acc = 0i64;
            for &k in keys {
                st.reset();
                st.bind_i64(1, k)?;
                while st.step().await? == Step::Row {
                    acc = fold(acc, hipp_first_col(&st));
                }
            }
            Ok(acc)
        })
        .map_err(|e: hipp::Error<S::Error>| format!("{e:?}"))
    }

    fn insert_prepared(&mut self, t: &[TRow], u: &[URow]) -> BenchResult<()> {
        self.exec("BEGIN")?;
        block_on(async {
            {
                let mut st = self.db.prepare(INSERT_T).await?;
                for r in t {
                    st.reset();
                    st.bind_i64(1, r.id)?;
                    st.bind_i64(2, r.g)?;
                    st.bind_text(3, &r.name)?;
                    st.bind_f64(4, r.v)?;
                    while st.step().await? == Step::Row {}
                }
            }
            let mut st = self.db.prepare(INSERT_U).await?;
            for r in u {
                st.reset();
                st.bind_i64(1, r.id)?;
                st.bind_i64(2, r.t_id)?;
                st.bind_i64(3, r.w)?;
                while st.step().await? == Step::Row {}
            }
            Ok(())
        })
        .map_err(|e: hipp::Error<S::Error>| format!("{e:?}"))?;
        self.exec("COMMIT")
    }
}

// -------------------------------------------------------------- SQLite

/// SQLite 3.54.1 through rusqlite (bundled). Every call prepares its
/// statement afresh (no statement cache), as hipp's does.
pub struct Sqlite {
    db: rusqlite::Connection,
}

impl Sqlite {
    /// Opens an in-memory database.
    ///
    /// # Errors
    /// SQLite's open error, as text.
    pub fn memory() -> BenchResult<Self> {
        let db = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
        Ok(Self { db })
    }

    /// Opens (creating) the database file at `path`, with SQLite's
    /// defaults (rollback journal, `synchronous=FULL`).
    ///
    /// # Errors
    /// SQLite's open error, as text.
    pub fn file(path: &std::path::Path) -> BenchResult<Self> {
        let db = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
        Ok(Self { db })
    }

    /// The linked library's `sqlite_version()` and `sqlite_source_id()`.
    ///
    /// # Errors
    /// SQLite's error, as text.
    pub fn version(&self) -> BenchResult<(String, String)> {
        self.db
            .query_row("SELECT sqlite_version(), sqlite_source_id()", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(|e| e.to_string())
    }
}

fn sqlite_first_col(row: &rusqlite::Row<'_>) -> rusqlite::Result<i64> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(0)? {
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) => real_to_i64(f),
        _ => 0,
    })
}

impl Engine for Sqlite {
    fn exec(&mut self, sql: &str) -> BenchResult<()> {
        let mut st = self.db.prepare(sql).map_err(|e| e.to_string())?;
        let mut rows = st.raw_query();
        while rows.next().map_err(|e| e.to_string())?.is_some() {}
        Ok(())
    }

    fn checksum(&mut self, sql: &str) -> BenchResult<i64> {
        let mut st = self.db.prepare(sql).map_err(|e| e.to_string())?;
        let mut rows = st.raw_query();
        let mut acc = 0i64;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            acc = fold(acc, sqlite_first_col(row).map_err(|e| e.to_string())?);
        }
        Ok(acc)
    }

    fn lookups(&mut self, sql: &str, keys: &[i64]) -> BenchResult<i64> {
        let mut st = self.db.prepare(sql).map_err(|e| e.to_string())?;
        let mut acc = 0i64;
        for &k in keys {
            let mut rows = st.query([k]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                acc = fold(acc, sqlite_first_col(row).map_err(|e| e.to_string())?);
            }
        }
        Ok(acc)
    }

    fn insert_prepared(&mut self, t: &[TRow], u: &[URow]) -> BenchResult<()> {
        self.exec("BEGIN")?;
        {
            let mut st = self.db.prepare(INSERT_T).map_err(|e| e.to_string())?;
            for r in t {
                st.execute(rusqlite::params![r.id, r.g, r.name, r.v])
                    .map_err(|e| e.to_string())?;
            }
            let mut st = self.db.prepare(INSERT_U).map_err(|e| e.to_string())?;
            for r in u {
                st.execute(rusqlite::params![r.id, r.t_id, r.w])
                    .map_err(|e| e.to_string())?;
            }
        }
        self.exec("COMMIT")
    }
}
