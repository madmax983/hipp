# hipp usage guide

This guide covers hipp as a library, from adding the dependency to running
on a microcontroller. The [profile pages](profiles/README.md) list every
SQL capability per build. This page is about the Rust side.

Contents:

1. [Add the dependency and choose a profile](#1-add-the-dependency-and-choose-a-profile)
2. [The model: one connection, prepared statements, steps](#2-the-model-one-connection-prepared-statements-steps)
3. [Opening a database: storage](#3-opening-a-database-storage)
4. [Running statements and reading rows](#4-running-statements-and-reading-rows)
5. [Bound parameters](#5-bound-parameters)
6. [Transactions, durability and crash recovery](#6-transactions-durability-and-crash-recovery)
7. [Errors](#7-errors)
8. [Configuration and memory](#8-configuration-and-memory)
9. [Async: executors, cancellation, threads](#9-async-executors-cancellation-threads)
10. [Implementing `Storage`](#10-implementing-storage)
11. [Embedded (`no_std`) targets](#11-embedded-no_std-targets)
12. [Clocks, time zones, VACUUM INTO, ATTACH](#12-clocks-time-zones-vacuum-into-attach)
13. [Introspection](#13-introspection)
14. [Interoperating with SQLite](#14-interoperating-with-sqlite)
15. [The CLI](#15-the-cli)
16. [Recipes](#16-recipes)

Every code fragment here comes from a program in [`examples/`](../examples)
that CI runs, or is a shortened form of one.

---

## 1. Add the dependency and choose a profile

```toml
[dependencies]
hipp = { git = "https://github.com/madmax983/hipp" }   # std + xl (everything)
```

The default features are `std` (host file storage, system clock) and `xl`
(the largest profile). On a constrained target, turn the defaults off and
choose a profile:

| you need | features | code size on thumbv7em |
|---|---|---|
| store and scan records, rowid lookups, transactions | *(none)*: the **tiny** profile | ≤ 128 KiB |
| real SQL: WHERE, joins, aggregates, indexes, UPDATE / DELETE, views, parameters | `["full"]` | ≤ 512 KiB |
| window functions, triggers, foreign keys, JSON, FTS5, WAL, date / time, ... | `["max"]` | ≤ 1 MiB |
| SQLite's join planner and other optimisations | `["xl"]` | ≤ 1.5 MiB |

```toml
hipp = { git = "https://github.com/madmax983/hipp", default-features = false, features = ["full"] }
```

Add `"std"` to any profile on a hosted target to get `FileStorage`.
Individual features (`indexes`, `params`, `json`, `wal`, ...) can be mixed
too. Each feature's comment in [`Cargo.toml`](../Cargo.toml) says what it
adds and what it implies.

A profile also decides what files you can open. A build without `wal`
refuses a WAL-mode file (`Error::WalUnsupported`), one without `utf16`
refuses a UTF-16 file (`Error::UnsupportedEncoding`), and so on. hipp never
reads a file it might misread. If you open files produced elsewhere, pick a
profile that covers them (`max` covers every file format feature).

## 2. The model: one connection, prepared statements, steps

The API mirrors SQLite's C API in Rust form:

| SQLite C | hipp |
|---|---|
| `sqlite3_open_v2` | `Connection::open(storage, config).await` |
| `sqlite3_prepare_v2` | `connection.prepare(sql).await`, one statement per call |
| `sqlite3_step` | `statement.step().await` → `Step::Row` or `Step::Done` |
| `sqlite3_column_*` | `statement.column_value(i)`, `column_i64`, `column_f64`, `column_bytes`, `column_is_null` |
| `sqlite3_column_name`, `sqlite3_column_decltype` | `column_name(i)`, `column_decltype(i)` (feature `sql`) |
| `sqlite3_bind_*`, `sqlite3_reset` | `bind_i64`, `bind_text`, ..., `reset()` (feature `params`) |
| `sqlite3_finalize` | drop the `Statement` |
| `sqlite3_close` | `connection.close().await` (or drop it) |
| `sqlite3_last_insert_rowid`, `sqlite3_changes` | `last_insert_rowid()`, `changes()`, `total_changes()` (feature `sql`) |

Rules that follow from it:

- A `Statement` borrows its `Connection` mutably, so **one statement at a
  time per connection**. Drop (or finish) a statement before preparing the
  next. The borrow checker enforces this.
- `prepare` takes **one** SQL statement. A trailing `;` is fine, but a
  second statement is a parse error (`TrailingInput`). To run a script,
  split it yourself and prepare each statement in turn.
- Everything that can touch storage is `async`. With in-memory or always-ready
  storage, `hipp::storage::block_on` drives it synchronously.

## 3. Opening a database: storage

`Connection::open` takes any value implementing `hipp::Storage`, and creates
the database if the storage is empty. If a hot rollback journal (a commit cut
off by a crash) is present, `open` recovers it before returning.

### `MemStorage`: RAM

```rust
use hipp::{Config, Connection, MemStorage};

let mut db = Connection::open(MemStorage::new(), Config::default()).await?;
```

`MemStorage` models a file (with a journal sidecar) in memory. Clones
**share** the same bytes, so you can keep a handle while the connection owns
another:

```rust
let medium = MemStorage::new();
let mut db = Connection::open(medium.clone(), Config::tiny()).await?;
// ... write ...
let image: Vec<u8> = medium.snapshot();      // a complete SQLite file image
assert_eq!(&image[..16], b"SQLite format 3\0");
let again = MemStorage::from_bytes(image);    // open those bytes later
```

`MemStorage::memory_db()` (feature `sql`) is SQLite's `:memory:`: its
`journal_mode` is `memory` and it never enters WAL mode. `MemStorage::new()`
behaves like a file, which is what you want for tests and for persisting
images yourself.

### `FileStorage`: files (feature `std`)

```rust
use hipp::FileStorage;

let storage = FileStorage::open("app.db").expect("open");  // creates it if missing
let mut db = Connection::open(storage, Config::default()).await?;
```

Sidecars are named as SQLite names them: `app.db-journal`, and with `wal`
`app.db-wal`. `FileStorage::anonymous(memory)` is a private temporary file.
`FileStorage::open_read_only(path)` opens an existing file for reading: a
statement that writes to it fails with `SQLITE_READONLY` before it starts, and
TEMP tables still work. The files it attaches are read-only too.
See [`examples/file_db.rs`](../examples/file_db.rs).

### Your own

On a device, implement `Storage` over whatever you have: a flash partition,
an SD card, a block device, a network store. See
[§10](#10-implementing-storage).

## 4. Running statements and reading rows

```rust
use hipp::{Step, Value};

let mut st = db.prepare("SELECT id, name, score FROM players WHERE rowid = 10").await?;
while st.step().await? == Step::Row {
    let id: Option<i64> = st.column_i64(0);
    let name: Option<&[u8]> = st.column_bytes(1);   // TEXT is UTF-8 bytes
    match st.column_value(2) {
        Some(Value::Real(f)) => println!("{f}"),
        Some(Value::Integer(i)) => println!("{i}"),
        Some(Value::Null) | None => println!("NULL"),
        Some(Value::Text(t) | Value::Blob(t)) => println!("{} bytes", t.len()),
    }
}
drop(st); // release the connection for the next statement
```

- `step()` returns `Step::Row` while rows remain, then `Step::Done`. Statements
  that return no rows (DDL, INSERT without RETURNING, BEGIN, ...) return
  `Step::Done` from their first step, and that step does the work.
- Column accessors read the current row. Values borrowed from it
  (`column_bytes`, `Value::Text`) are valid until the next `step`. Copy them
  (`to_vec()`, `OwnedValue`) to keep them.
- `column_i64` / `column_f64` / `column_bytes` return `None` when the value is
  not of that class. Use `column_value` to see the storage class.
  `column_is_null` tests for NULL.
- `column_count()` gives the number of result columns. With feature `sql`
  (the `full` profile and up), `column_name(i)` names column `i` as SQLite
  does: an `AS` alias, else a column reference's column as its table, view or
  subquery declares it (`SELECT ab FROM t` over `t(Ab)` gives `Ab`; a rowid
  gives the INTEGER PRIMARY KEY's name, else `rowid`), else the expression's
  text as written (`b + 1`). `column_decltype(i)` is the column's declared
  type (`varchar(10)`, `INTEGER`) when it reads a table column, through views
  and subqueries, and `None` for any other expression. Both return `&[u8]`
  and `None` past the last column. They are worked out on the first call, so
  a statement that never asks pays nothing. A statement whose planning waits
  for its bindings has no columns, and so no names, until its first step.
  The `tiny` profile has neither: index columns by position there.
- `rowid()` is the rowid of the row a simple table scan is on, when there is
  one.

A small helper keeps call sites short. The examples use this one
([`examples/common/mod.rs`](../examples/common/mod.rs)):

```rust
async fn rows<S: hipp::Storage>(db: &mut Connection<S>, sql: &str) -> Vec<String>
where S::Error: core::fmt::Debug {
    let mut st = db.prepare(sql).await.expect("prepare");
    let mut out = Vec::new();
    while st.step().await.expect("step") == Step::Row {
        let cells: Vec<String> = (0..st.column_count()).map(|i| render(st.column_value(i))).collect();
        out.push(cells.join("|"));
    }
    out
}
```

### Change counts and rowids (feature `sql`)

```rust
db.prepare("UPDATE emp SET salary = salary + 5 WHERE dept = 2").await?.step().await?;
assert_eq!(db.changes(), 2);
let id = db.last_insert_rowid();       // after an INSERT
let all = db.total_changes();          // since open
```

`db.set_last_insert_rowid(id)` changes what `last_insert_rowid()` returns until
the next insert. While a statement is alive it borrows the connection: read
these from `stmt.connection()`.

`INSERT ... RETURNING` / `UPDATE ... RETURNING` / `DELETE ... RETURNING`
return rows through `step` like a SELECT.

### Your own SQL functions (feature `functions`)

Define a function in Rust and call it from SQL. The feature is in `xl`, the
default profile:

```rust
use hipp::{Context, FunctionError, FunctionFlags};

db.create_scalar_function("initials", 1, FunctionFlags::DETERMINISTIC, |c: &Context<'_>| {
    Ok(c.text(0).map(|t| t.split_whitespace().filter_map(|w| w.chars().next()).collect::<String>()))
})?;
let mut q = db.prepare("SELECT name FROM author WHERE initials(name) = 'IB'").await?;
```

- The second argument is the number of SQL arguments; -1 takes any number.
  A function for the exact number wins over one for -1, and yours win over
  the built-in ones.
- `Context` reads the arguments: `int(i)`, `real(i)` and `text(i)` convert as
  SQLite's `sqlite3_value_*` do, and `args()` holds the values as they are.
  Return anything that converts to `OwnedValue`: integers, `f64`, `bool`,
  strings, bytes, or an `Option` of one (`None` is NULL).
- Return `Err("message".into())`, or `FunctionError::new(code, message)` with
  a result code of your choice, to end the statement.
- Set `DETERMINISTIC` when equal arguments always give equal results. Indexes
  and generated columns accept only such functions. Set `DIRECT_ONLY` on a
  function with side effects, so that a database file's own views and
  triggers cannot call it.
- `x REGEXP p` calls `regexp(p, x)`, which you define (SQLite has none
  built in either). Defining `like` or `glob` for two arguments changes
  those operators.
- A function belongs to the connection, not to the file. If the schema calls
  one (in an index or a view), define it each time you open the file. A
  table with a generated column whose function is missing cannot be read.

An aggregate is a type with a `step` and a `finish`. Implement
`WindowAggregate` as well, and register it with `create_window_function`,
to allow an OVER clause:

```rust
#[derive(Default)]
struct Product(Vec<i64>);

impl Aggregate for Product {
    fn step(&mut self, c: &Context<'_>) -> Result<(), FunctionError> { self.0.push(c.int(0)); Ok(()) }
    fn finish(mut self, c: &Context<'_>) -> Result<OwnedValue, FunctionError> { self.value(c) }
}
impl WindowAggregate for Product {
    fn inverse(&mut self, _: &Context<'_>) -> Result<(), FunctionError> { self.0.remove(0); Ok(()) }
    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        Ok(self.0.iter().product::<i64>().into())
    }
}
db.create_window_function("product", 1, FunctionFlags::DETERMINISTIC, Product::default)?;
// SELECT product(books) OVER (ORDER BY id ROWS 1 PRECEDING) FROM author
```

The [xl example](profiles/xl.md#application-defined-functions-functions)
runs all of these.

`create_collation` defines a collating sequence: how two strings compare,
wherever a column or a `COLLATE` names it.

```rust
let number = |s: &[u8]| s.iter().filter(|c| c.is_ascii_digit())
    .fold(0_u64, |n, c| n.saturating_mul(10).saturating_add(u64::from(c - b'0')));
db.create_collation("by_number", move |a, b| number(a).cmp(&number(b)).then(a.cmp(b)))?;
// SELECT tag FROM release ORDER BY tag COLLATE by_number     -- v9 before v10
```

The comparison gets UTF-8 and must be a total order that never changes,
because an index keeps its rows in that order in the file. Define it again
each time you open a file that uses it. Until then its tables can be read, but
whatever compares by the collation, or writes an index that it orders, fails
with "no such collation sequence".

## 5. Bound parameters

Feature `params` (in `full` and up; it also works on top of tiny). Prepare
once, then bind, step and reset for each execution:

```rust
let mut ins = db.prepare("INSERT INTO readings (sensor, v) VALUES (:sensor, :v)").await?;
let sensor = ins.parameter_index(":sensor").expect("named");
let v = ins.parameter_index(":v").expect("named");
for (name, value) in [("north", 21.5), ("south", 19.25)] {
    ins.bind_text(sensor, name)?;
    ins.bind_f64(v, value)?;
    ins.step().await?;
    ins.reset();               // ready to run again; bindings are kept
}
```

- Placeholders: `?`, `?NNN`, `:name`, `@name`, `$name`, numbered as SQLite
  numbers them. Indexes start at 1.
- `bind_null`, `bind_i64`, `bind_f64`, `bind_text`, `bind_blob`, and
  `bind_value(i, hipp::Value)`.
- `parameter_count()`, `parameter_index(name)`, `parameter_name(i)`.
- An unbound parameter is NULL. `clear_bindings()` sets every parameter back
  to NULL.
- Binding to a statement that has stepped and not been reset is
  `Error::ResetRequired`. A bad index is `Error::BindIndexOutOfRange`.
- In the tiny grammar (no `query`), parameters go wherever a literal goes:
  INSERT VALUES and `WHERE rowid = ?`. With `query` they can be any
  expression.

Use parameters for any value that comes from outside. It avoids quoting bugs
and SQL injection, it skips re-parsing, and a statement-arena-sized literal
cannot appear in the SQL text.

See [`examples/params.rs`](../examples/params.rs) and the `params` section of
[`examples/full.rs`](../examples/full.rs).

## 6. Transactions, durability and crash recovery

Each statement outside `BEGIN ... COMMIT` is its own transaction. Group
writes in an explicit transaction for atomicity and speed (one journal, one
sync):

```rust
for sql in ["BEGIN", "INSERT ...", "INSERT ...", "COMMIT"] {
    db.prepare(sql).await?.step().await?;
}
```

- `BEGIN [DEFERRED | IMMEDIATE | EXCLUSIVE]`, `COMMIT` / `END`, `ROLLBACK`.
- `SAVEPOINT name`, `RELEASE name`, `ROLLBACK TO name` (feature `sql`).
- A failed statement inside a transaction undoes only its own changes. The
  transaction stays open.
- `db.in_explicit_transaction()` reports a `BEGIN` bracket.
  `db.in_transaction()` reports whether a write transaction is open, including
  one left behind by a dropped future.
- `db.rollback().await` rolls back whatever is open.
- `db.close().await` rolls back an open transaction, and in WAL mode
  checkpoints and removes the `-wal`. Dropping a connection without `close` is
  safe: committed data is durable, and anything uncommitted is rolled back by
  the next open.

**Durability.** hipp uses SQLite's rollback journal, byte-compatible with
SQLite's: original pages go to `<db>-journal` and are synced before the
database file is touched. The journal's deletion is the commit point. If
power fails at any instant, the next `Connection::open` finds the hot journal
and rolls the database back to the last commit, and SQLite would do the same
with that file. [`examples/custom_storage.rs`](../examples/custom_storage.rs)
cuts power at every write of a commit and checks that each reopen finds
either the old state or the new one, never a torn file:

```text
the commit takes 12 mutating storage operations
cut at each of 12 points: 12 recovered to the old state, 0 found the commit complete, 0 torn
with 12 operations of power the commit completes: ids 1, 2, 3
```

With the `wal` feature, `PRAGMA journal_mode = WAL` switches to write-ahead
logging, in SQLite's file format (see the [max profile](profiles/max.md#write-ahead-logging-wal)).
With the `journal_modes` feature, `PRAGMA journal_mode` also takes
`MEMORY`, `TRUNCATE` and `PERSIST`, and `PRAGMA locking_mode` takes
`EXCLUSIVE`, with SQLite's files and rollback rules (see the
[max profile](profiles/max.md#journal-modes-and-locking-journal_modes)).
MEMORY gives up crash safety, as it does on SQLite. `OFF` is read as a
query, as in SQLite's defensive shell.
`PRAGMA query_only = 1` refuses writes with
`Schema { kind: ReadOnlyDatabase }`. `PRAGMA max_page_count` caps the file,
and a write past the cap fails with `Schema { kind: DatabaseFull }`.

### Sharing a database (feature `locking`)

With `locking` (in `xl`, the default) any number of connections may open the
same file, in one process or many, and SQLite may be among them. Open a second
connection as you opened the first:

```rust
let mut db = Connection::open(FileStorage::open("app.db")?, Config::default()).await?;
db.set_busy_timeout(5_000);   // or: PRAGMA busy_timeout = 5000
```

- One connection writes at a time, and a reader never sees half a commit.
  When a lock is held elsewhere, `prepare` or `step` fails with
  `Error::DatabaseBusy`. Nothing has happened then: `reset` and try again. A
  `COMMIT` that fails so leaves its transaction open, so commit again.
- `set_busy_timeout(ms)` waits first. `set_busy_handler(|tries| ...)` asks you
  each time whether to go on. Each replaces the other.
- A transaction that began with a read and then writes may find that another
  connection got there first. Waiting cannot help, so it fails at once (in WAL
  mode with `Error::BusySnapshot`, if the other one has committed): roll
  back and start over, or begin with `BEGIN IMMEDIATE`.
- A statement holds its read lock until it is `Done`, reset or dropped. In
  rollback mode that keeps writers from committing, so do not leave one
  half-read.
- `FileStorage` waits by sleeping, which blocks the thread. On an async runtime
  implement [`Storage::busy_wait`](#10-implementing-storage) with its timer.
- Without `locking`, or on storage without locks, open each file once.

## 7. Errors

Every fallible call returns `Result<T, hipp::Error<E>>`, where `E` is your
storage's error type. The variants name the problem and its remedy, and
carry no strings (so they are cheap on `no_std`). The ones you will meet
most:

| variant | meaning |
|---|---|
| `Parse { offset, kind }` | SQL did not parse, or uses grammar this build lacks (`kind: UnsupportedStatement` etc.). `offset` is a byte offset into the SQL. |
| `Schema { kind }` | A schema or constraint error: `UnknownTable`, `UnknownColumn`, `UniqueViolation`, `NotNullViolation`, `CheckViolation`, `ForeignKeyViolation`, `DuplicateRowid`, ... (`hipp::SchemaKind`) |
| `Unsupported` | A statement shape this build cannot execute (for example a non-rowid WHERE in tiny). |
| `ArenaExhausted { scope, needed }` | A statement, transaction or catalog arena hit its maximum. Raise it in `Config`. See [§8](#8-configuration-and-memory). |
| `CacheExhausted` | Every page-cache frame is pinned. Raise `Config::cache_pages`. |
| `TransactionState { nested }` | `BEGIN` stepped inside a transaction (`nested: true`), or `COMMIT` / `ROLLBACK` with none open. |
| `OperationInFlight` | A commit was cut off by a dropped future. Call `resume_txn` or `rollback` first. See [§9](#9-async-executors-cancellation-threads). |
| `BadMagic`, `TruncatedHeader`, `CorruptPage { page }`, `CorruptRecord`, `CorruptJournal`, ... | The file is not a SQLite database, or it is damaged. |
| `WalUnsupported`, `UnsupportedEncoding`, `AutoVacuumUnsupported` | The file needs a feature this build does not have. |
| `NoClock` | A statement needs the time and no `Config::clock` is set. |
| `Storage(E)` | Your storage returned an error. It is passed through untouched. |

`offset` and `needed` are an `error::Size`, `page` is an `error::PageNumber`.
They print and compare like numbers, and `get()` returns the `usize` or `u32`.
On a microcontroller they are small and capped: 65,535 means "that or more" for
a `Size`, 16,777,215 for a page. An error whose offset is capped gives no
`near "..."` and no `error_offset`.

Match on the variants to handle an error:

```rust
match db.prepare("INSERT INTO dept (name) VALUES ('eng')").await?.step().await {
    Err(hipp::Error::Schema { kind: hipp::SchemaKind::UniqueViolation }) => { /* already there */ }
    Err(e) => return Err(e),
    Ok(_) => {}
}
```

`Error::generalize` converts `Error<E>` to `Error<F>` when `E: Into<F>`,
which helps when you combine several storage types.

### SQLite result codes and messages

Each error also says what SQLite 3.54.1 reports for the same failure, so
code that already speaks SQLite's codes, or a user who reads its messages,
sees the same thing:

- `e.result_code()` is the extended result code as a `hipp::ResultCode`:
  `.get()` is SQLite's integer (2067 for a UNIQUE violation),
  `.primary()` the primary code (19, `SQLITE_CONSTRAINT`), `.name()` the
  symbol (`SQLITE_CONSTRAINT_UNIQUE`) and `.description()` SQLite's
  `sqlite3_errstr()` text.
- `db.error_message()` (`full` and up) is SQLite's `sqlite3_errmsg()`:
  the full message of the error the connection's last `prepare` or
  `step` returned, object names included (`no such table: t`, `UNIQUE
  constraint failed: t.a`, `CHECK constraint failed: a > 0`, `table t
  already exists`), or `not an error` after a call that succeeded.
  `Statement::error_message()` is the same text while the statement
  still borrows the connection. With `error_text` (`xl`) every other error
  reads as SQLite's too (`table t has 2 columns but 1 values were
  supplied`, `no such table: main.t`, a trigger's `RAISE()` message).
  Without it, where hipp does not know a name (a schema qualifier it
  dropped, `main.t`), the message is the error's own text, never another
  object's name.
- `db.error_offset()` (`full` and up) is SQLite's `sqlite3_error_offset()`:
  the byte offset in the prepared SQL of a parse error's token, or of the
  function or column name `prepare` could not resolve (`no such
  function: f`, `no such column: t.b`), else `None`. With `error_text`
  (`xl`) every error SQLite places has its offset, also in a statement
  that runs on the TEMP or an attached database.
- `e.message()`, and `Display` (`{e}`), are the error's own text: the
  errors carry no strings (they are plain values, in every profile), so
  where SQLite names an object they stop before the name (`no such
  table`).
- `e.message_in(sql)` renders the message with the SQL that was prepared.
  A parse error then reads exactly as SQLite's: `near "FROM": syntax
  error`, `unrecognized token: "'abc"`, `incomplete input`.
  `e.error_offset(sql)` is SQLite's `sqlite3_error_offset()` for it.
- `Error` implements `core::error::Error`, so `?` into `Box<dyn Error>` or
  `anyhow::Error` works.

```rust
let sql = "SELECT * FROM missing";
match db.prepare(sql).await {
    Err(e) => {
        assert_eq!(e.result_code(), hipp::ResultCode::ERROR);
        assert_eq!(e.to_string(), "no such table");
        assert_eq!(db.error_message(), "no such table: missing");
    }
    Ok(_) => unreachable!(),
}
```

A trigger's `RAISE(ABORT, 'msg')` reports `SQLITE_CONSTRAINT_TRIGGER`;
its message is `Connection::raise_message()`. The text is linked only into
programs that print it.

## 8. Configuration and memory

`Config` sets the page cache and the three arena scopes. There are two
starting points:

| | `Config::default()` (hosted) | `Config::tiny()` (embedded reference) |
|---|---|---|
| page cache (`cache_pages`) | 16 pages | 4 pages |
| statement arena (init / max) | 16 / 64 KiB | 4 / 16 KiB |
| transaction arena | 8 / 32 KiB | 2 / 8 KiB |
| catalog arena (the schema) | 16 / 256 KiB | 4 / 16 KiB |
| page size for new files | 4096 | 4096 |
| clock / time zone / VACUUM INTO writer | system ones under `std`, else none | none |
| expression / parser / view nesting limits | SQLite's defaults, reduced to fit a 2 MiB thread | small (64 / 64 / 16) |

With 4 KiB pages, `Config::tiny()` uses 56 KiB of pool and arenas, inside the
64 KiB engine-RAM gate.

Builder methods adjust either one:

```rust
let cfg = Config::default()
    .cache_pages(64)                    // more pages cached = fewer reads
    .statement_arena(32 * 1024, 1 << 20)
    .txn_arena(16 * 1024, 256 * 1024)
    .catalog_arena(16 * 1024, 1 << 20)  // large schemas
    .page_size(8192)                    // only applies when creating a file
    .nonce_seed(hardware_rng());        // seed journal nonces from real entropy
```

How memory works:

- **Arenas are scoped bump allocators.** The statement arena is reset per
  statement, the transaction arena per transaction, and the catalog arena when
  the schema reloads. An arena starts at `init` and grows in chunks up to
  `max`. Past `max` the operation fails with `ArenaExhausted { scope, needed }`.
  It does not abort, and the connection stays usable.
- **What fills the statement arena:** the parsed SQL (its literals
  included), the plan, and per-row working values. A 20 KB string literal
  does not fit `Config::tiny()`'s 16 KiB statement arena (the tiny example
  shows the error). Bind large values as parameters, or raise the maximum.
- **The page pool** holds `cache_pages` pages. A statement that needs more
  pages pinned at once than the pool holds fails with `CacheExhausted`.
- **Index builds:** `CREATE INDEX` and `REINDEX` sort the index's entries in
  memory: up to 64 MiB with `std`, else up to the statement arena's maximum.
  A larger index takes more passes over the table, not more memory.
- **Watching usage:** `db.arena_stats()` returns catalog / transaction high
  water marks, the pool size and the database's page count.
  `statement.arena_high_water()` gives the high-water mark of one statement.
  Size your `max` values from these, measured on your real workload.
- **Stack.** Parsing, planning and evaluation recurse, bounded by
  `max_expr_depth`, `max_parser_depth`, `max_nesting` (views / CTEs) and
  `max_trigger_depth`. The defaults fit a 2 MiB thread in a release build.
  `Config::stack_budget(bytes)` derives limits from the stack you have.
  `depth_limits(expr, parser)` sets them directly, and
  `db.set_depth_limits(expr, parser, trigger)` changes them on an open
  connection (feature `sql`).
- `max_vtab_rows` (feature `vtab`) caps how many virtual-table rows a
  statement may hold in memory at once (so `generate_series(1)` cannot
  exhaust the heap).

## 9. Async: executors, cancellation, threads

hipp ships no executor and spawns nothing. Its futures advance state machines
stored in the `Connection` and `Statement`, so they can be driven by anything.
Two facts shape how:

- **A `Connection` and its futures are not `Send`** (the engine uses `Rc`
  internally). A connection stays on the thread that opened it.
- **One statement at a time.** A `Statement` borrows its connection mutably.
  To share a connection between tasks on one thread, put it behind an *async*
  mutex, and hold the lock for a statement (or a whole transaction).

| runtime | how | example |
|---|---|---|
| none (always-ready storage: RAM, memory-mapped flash, blocking files) | `hipp::storage::block_on(fut)`, a no-op-waker poll loop. `FileStorage` is built for it. | every program in [`examples/`](../examples) |
| **tokio** | Implement `Storage` over `tokio::fs` so file I/O never blocks a worker. On one thread, use a current-thread runtime or a `LocalSet`, with `Rc<tokio::sync::Mutex<Connection<_>>>` shared between `spawn_local` tasks. From a multi-threaded runtime (axum, tonic, ...), give the connection a thread of its own and send it requests over an `mpsc` channel with a `oneshot` reply. The handle is `Send + Clone`. | [`runtimes/examples/tokio.rs`](../runtimes/examples/tokio.rs) |
| **smol** | Implement `Storage` over `std::fs`, running each call on smol's blocking pool with `smol::unblock`. Run the connection on a `LocalExecutor`, shared through `smol::lock::Mutex`. | [`runtimes/examples/smol.rs`](../runtimes/examples/smol.rs) |
| **embassy** | Await hipp from a task. Your `Storage` returns `Pending` while a DMA transfer or flash program runs, so other tasks keep running. Box hipp's work inside the task (`Box::pin(work).await`) to keep the task's static small (the example's database future is about 11 KB in a debug build). | [`runtimes/examples/embassy.rs`](../runtimes/examples/embassy.rs) |

The runtime examples live in their own workspace crate,
[`runtimes/`](../runtimes), so the core library keeps zero dependencies,
dev-dependencies included:

```bash
cargo run -p hipp-runtimes --example tokio
```

```bash
cargo run -p hipp-runtimes --example smol
```

```bash
cargo run -p hipp-runtimes --example embassy
```

hipp's futures nest deeply. If rustc reports "queries overflow the depth
limit" while computing the layout of an executor's future, box the future you
hand the executor (`ex.run(Box::pin(app()))`), as the smol example does,
rather than raising `recursion_limit`.

**Cancellation is safe.** You can drop any hipp future at an await point:

| dropped future | effect |
|---|---|
| `open` | Nothing was changed. Call `open` again (it recovers any hot journal). |
| `prepare` | Prepare again. |
| `step` on a read | The statement's cursor is kept, and the next `step` resumes without skipping a row. |
| a write, before its commit | The transaction stays open on the connection. Continue it or roll it back. |
| a write, mid-commit | The commit machine is stored in the connection, and every stage is idempotent. `prepare` returns `OperationInFlight` until you call `db.resume_txn().await` (finishes the commit) or `db.rollback().await`. If you never do, the next `open` recovers from the journal. The file is never torn. |

Implementations of `Storage` must tolerate cancellation at any await point: a
write that was cancelled may or may not have landed, which is exactly what
the journal absorbs.

## 10. Implementing `Storage`

```rust
#[allow(async_fn_in_trait)]
pub trait Storage {
    type Error;
    type Sidecar: SidecarFile<Error = Self::Error>;
    async fn len(&self) -> Result<u64, Self::Error>;
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), Self::Error>;
    async fn set_len(&mut self, len: u64) -> Result<(), Self::Error>;
    async fn sync(&mut self) -> Result<(), Self::Error>;
    async fn sidecar(&mut self, kind: Sidecar) -> Result<Self::Sidecar, Self::Error>;
    // ...plus methods with defaults: file_name, log_beside, is_memory, read_only,
    // open_attached, open_named, claim_wal / release_wal, locks, busy_wait
}

pub trait SidecarFile {   // the -journal (and -wal / -shm with `wal`)
    type Error;
    fn existed(&self) -> bool;                    // did it exist before this open?
    async fn len(&self) -> Result<u64, Self::Error>;
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), Self::Error>;
    async fn set_len(&mut self, len: u64) -> Result<(), Self::Error>;
    async fn sync(&mut self) -> Result<(), Self::Error>;
    async fn delete(&mut self) -> Result<(), Self::Error>;   // deleting twice is Ok
}
```

The contract:

- **Byte-addressed.** hipp reads and writes whole pages at page-aligned
  offsets, plus the 100-byte header. The trait itself knows nothing about
  pages.
- `read_at` must fill the whole buffer. `set_len` grows (new pages arrive this
  way) or truncates.
- **`sync` is a durability barrier.** When it returns, everything written
  before it must survive power loss. The journal protocol's safety rests on
  this. On flash it means "programmed", not "queued".
- `sidecar(kind)` opens, creating if needed, the database's journal (and with
  `wal`, its log). `existed()` must say whether the sidecar was there before:
  recovery uses it to tell a hot journal from a fresh one. `delete` must be
  idempotent.
- `Error` is whatever you like. It comes back as `hipp::Error::Storage(e)`.
  On a microcontroller keep it at two bytes or less, for example a plain
  `enum`: `hipp::Error` is then four bytes, one register. With a four-byte
  storage error it is eight, and `max` is 32 KB larger.

[`examples/custom_storage.rs`](../examples/custom_storage.rs) is a complete,
working implementation: a wrapper over `MemStorage` that simulates power loss
after N writes. Use it as a template. A flash implementation usually maps
the main file and the journal to two regions, keeps each one's length in a
small header, and makes `sync` wait for program completion.

Optional methods worth knowing:

- `file_name()`: what `PRAGMA database_list` shows.
- `read_only()` (feature `sql`): the database cannot be written, so writing
  statements are refused before they start.
- `open_attached(target)` (feature `attach`): how `ATTACH 'name'` finds
  storage when no hook is set. See also [§12](#12-clocks-time-zones-vacuum-into-attach).
- `open_named(name)`: a named sidecar, used for the super-journal of a
  multi-database commit.
- `claim_wal` / `release_wal` (feature `wal`): refuse WAL mode when another
  process holds the database. Not used when `locks` gives some.
- `locks()` (feature `locking`): byte-range locks (`FileLocks`) on the
  database file, which let several connections share it. `SidecarFile::locks`
  gives the same for the `-shm` file, and `sidecar(kind)` must then look at the
  medium afresh every time. The default has none.
- `busy_wait(ms)` (feature `locking`): wait before a held lock is tried again.
  The default does not wait, so it fails at once.

## 11. Embedded (`no_std`) targets

hipp needs `core` + `alloc`: a global allocator and nothing else. No `libm`,
no `std`, no C library.

1. Depend on hipp with `default-features = false` and a profile.
2. Provide a `#[global_allocator]` over the RAM you dedicate to the engine.
   Budget roughly `cache_pages × page_size` plus the arena maxima (56 KiB for
   `Config::tiny()`), plus your own row copies.
3. Implement `Storage` over your medium ([§10](#10-implementing-storage)).
4. Start from `Config::tiny()`. Measure with `arena_stats()` and raise limits
   as needed.
5. Seed `Config::nonce_seed` from a hardware RNG if you have one (journal
   nonces). Supply `Config::clock` if your SQL uses the time
   ([§12](#12-clocks-time-zones-vacuum-into-attach)).
6. Drive futures with your executor, or `hipp::storage::block_on` if your
   storage completes synchronously.

[`src/bin/hipp_thumb_demo.rs`](../src/bin/hipp_thumb_demo.rs) is a complete
bare-metal program for `thumbv7em-none-eabihf` (a bump allocator over a
static heap, a panic handler, create / insert / select over `MemStorage`).
CI builds it in every profile to measure the size gates:

```bash
cargo build --profile tiny --target thumbv7em-none-eabihf --no-default-features --bin hipp_thumb_demo
```

```bash
cargo xtask size-gate --section tiny target/thumbv7em-none-eabihf/tiny/hipp_thumb_demo
```

CI also builds the library for `thumbv6m-none-eabi`, `riscv32imac-unknown-none-elf`
and `wasm32-unknown-unknown` in every profile.

## 12. Clocks, time zones, VACUUM INTO, ATTACH

The core has no clock, no time zone database and no file system. Each is a
hook in `Config` (or on the connection) that `std` fills in for you:

```rust
fn now_ms() -> i64 { rtc_unix_millis() }                    // Unix time in ms
fn zone(_unix_secs: i64) -> Option<i64> { Some(2 * 3600) }  // offset east of UTC, seconds

let cfg = Config::default()
    .clock(now_ms)          // DEFAULT CURRENT_TIMESTAMP, 'now', CURRENT_* (feature query/datetime)
    .tz_offset(Some(zone)); // 'localtime' / 'utc' modifiers (feature datetime)
```

- Without a clock, a statement that needs the time fails with
  `Error::NoClock`. `Config::no_clock()` removes the `std` default (useful for
  reproducible tests).
- `Config::vacuum_into(writer)` (feature `sql`) is called with the target
  name and the finished image when `VACUUM INTO 'name'` runs. Under `std` the
  default writes a new file and refuses one that already holds data.
- **Backup** (feature `sql`): `db.backup_image(b"main")` returns the bytes of
  the database file as last committed, WAL included, and
  `db.restore_image(b"main", bytes)` replaces a database with such an image in
  one crash-safe transaction. The two connections may have different storage,
  so this also moves a database between a file and memory. Both take an
  attached name, and both fail with `Error::OperationInFlight` inside a
  transaction.
- **ATTACH** (feature `attach`): `db.set_attach_hook(|target| ...)` maps the
  name in `ATTACH 'name' AS x` (`AttachTarget::File(name)`, `Memory`,
  `Temporary`) to storage of the main database's type, or returns `None` for
  "unable to open database". Without a hook, `Storage::open_attached` is
  asked (`FileStorage` opens files, `MemStorage` creates in-memory ones). The
  [max example](profiles/max.md#attach--detach-attach) maps names to shared
  `MemStorage` values.

## 13. Introspection

From Rust, without SQL:

```rust
for t in db.tables().iter()  { /* t.name, t.sql, t.columns, t.generated */ }
for i in db.indexes().iter() { /* i.name, i.table, i.sql, i.unique */ }
for v in db.views().iter()   { /* v.name, v.sql, v.columns */ }
let stats = db.arena_stats();          // page_count, pool_bytes, high-water marks
let temp = db.temp_db();               // the TEMP database, once created (feature sql)
```

The lists borrow the connection until they are dropped: `drop` one kept in a
variable before you use the connection again.

From SQL (feature `sql`): `sqlite_schema`, `PRAGMA table_info / index_list /
index_info / index_xinfo / foreign_key_list / database_list / ...` and their
table-valued forms (`SELECT * FROM pragma_table_info('t')`),
`PRAGMA integrity_check`, and with `vtab` the `dbstat` table. With
`pragma_tables` (in xl) those forms are ordinary table sources: `SELECT
m.name, c.name FROM sqlite_schema m JOIN pragma_table_info(m.name) c`.

### Files from an untrusted source

A database file carries views, triggers, CHECKs and DEFAULTs that run when
you use its tables. With `pragma_settings` (in xl), turn off trust in them
before reading such a file:

```rust
db.set_trusted_schema(false);          // or PRAGMA trusted_schema = OFF
```

A schema object that then uses a function or virtual table SQLite does not
mark innocuous fails with `SchemaKind::UnsafeFunction` ("unsafe use of
median()") or `SchemaKind::UnsafeVirtualTable`. A function you define
counts as innocuous when it is registered with
`FunctionFlags::INNOCUOUS`. Your own statements and TEMP
objects are not affected. The default is on, as in SQLite's library. The CLI
turns it off, as SQLite's does.

## 14. Interoperating with SQLite

- A database hipp writes is an ordinary SQLite 3 file. `sqlite3 app.db`
  opens it, and so do Python's `sqlite3` module, DB Browser and other tools.
  `PRAGMA integrity_check` there returns `ok`.
- hipp opens files SQLite writes, as far as the build's features cover the
  file's format ([§1](#1-add-the-dependency-and-choose-a-profile)).
- A rollback journal hipp leaves behind is recovered by SQLite, and SQLite's
  is recovered by hipp. With `wal`, the same holds for the `-wal` log.
- With `locking` both may have the file open at once
  ([§6](#sharing-a-database-feature-locking)). Without it, only one may.
- SQL behaves as on SQLite 3.54.1: the same answers, the same type affinity
  and collation rules, the same row order where SQLite defines one. Error
  values are hipp's own enum rather than SQLite's messages. The CLI prints
  SQLite's messages.

### From C, or in place of libsqlite3

[`hipp-capi`](../hipp-capi/README.md) builds a `libsqlite3` whose `sqlite3_*`
functions run on hipp:

```bash
cargo xtask capi --install /opt/hipp
cc app.c $(PKG_CONFIG_PATH=/opt/hipp/lib/pkgconfig pkg-config --cflags --libs sqlite3)
LD_LIBRARY_PATH=/opt/hipp/lib ./a.out
```

What the engine lacks returns an error there. The table is in
[ADR 0013](adr/0013-a-sqlite3-c-interface.md).

## 15. The CLI

`hipp-cli` builds `hipp`, a shell compatible with `sqlite3`:

```bash
cargo run -p hipp-cli -- app.db
```

See [`hipp-cli/README.md`](../hipp-cli/README.md) for options, modes and
dot-commands. An SQL error prints as `sqlite3` prints it:

```text
Parse error near line 2: near ";": syntax error
  SELECT * FROM;
               ^--- error here
Error in 2nd command line argument: UNIQUE constraint failed
```

## 16. Recipes

**Insert many rows fast.** One transaction and one prepared statement:

```rust
db.prepare("BEGIN").await?.step().await?;
{
    let mut ins = db.prepare("INSERT INTO t (a, b) VALUES (?, ?)").await?;
    for (a, b) in data {
        ins.bind_i64(1, a)?;
        ins.bind_text(2, b)?;
        ins.step().await?;
        ins.reset();
    }
}
db.prepare("COMMIT").await?.step().await?;
```

**Upsert a counter** (feature `sql`):

```sql
INSERT INTO kv (k, v) VALUES ('a', 5)
  ON CONFLICT (k) DO UPDATE SET hits = hits + 1, v = excluded.v;
```

**Ship a database image from a device.** Keep a `MemStorage` handle, call
`snapshot()` after a commit, and send the bytes. On the host they are an
ordinary `.db` file.

**Key-value store on tiny.** `CREATE TABLE kv (k INTEGER PRIMARY KEY, v BLOB)`
gives you O(log n) get (`WHERE rowid = ?` with `params`), put
(`INSERT`; replacing needs `full`'s `INSERT OR REPLACE`) and ordered scans,
with transactions and crash safety, in under 128 KiB of code.

**Full-text search on a device.** `max` includes FTS5 with SQLite's file
format, so an index built on the device can be queried on a host, and the
reverse.

**Read-mostly reporting.** Use `xl` (the default) on a host: the join planner
picks join orders and builds automatic indexes as SQLite does. Run `ANALYZE`
after loading data so the planner has statistics.
