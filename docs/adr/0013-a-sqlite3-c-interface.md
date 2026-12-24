# ADR 0013: a `sqlite3_*` C interface, in its own crate

- **Status:** accepted (2026-12-22), in v0.17. Supersedes decision D3
  ("no C ABI, ever", 2026-10-16; `docs/SPEC.md` §11, RISKS R11).
- **Context:** D3 closed the door on a C interface because it is "a second
  product": result codes, UTF-16 calls, `sqlite3_malloc()` ownership,
  callbacks. Since then the engine has gained what that product needs from
  it: SQLite's result codes and messages (ADR 0008), column names and
  declared types, bound parameters, change counts, and answers checked
  against 3.54.1. On 2026-12-22 Mark put the C interface in scope as part
  of finishing SQLite parity (issue #67). Most programs that use SQLite do
  it through this interface, so it is also the widest test of parity there
  is: other people's programs.

## Decision

1. **A separate crate, `hipp-capi`.** It builds a shared and a static
   library exporting SQLite's functions under SQLite's names, with
   SQLite's own `sqlite3.h`. The core keeps its rules: no dependency, no
   `unsafe` outside `arena`, no size growth for C. The core gained only
   what any Rust caller can use: `Statement::connection()`,
   `Connection::set_last_insert_rowid()`, `Storage::read_only()` and
   `FileStorage::open_read_only()`.
2. **`unsafe` is allowed there, at the boundary.** A C interface takes raw
   pointers. Each `unsafe` block states the promise it relies on, which is
   one `sqlite3.h` asks of the caller, and no panic crosses into C.
3. **Refuse, never misread.** A function whose feature the engine lacks
   returns an error with a message. A function that has no way to report
   one is not exported, so a program that needs it fails to link rather
   than waits for a callback that never comes: `sqlite3_commit_hook()`,
   `sqlite3_rollback_hook()`, `sqlite3_update_hook()` and
   `sqlite3_wal_hook()`.
4. **SQLite judges it.** `cargo xtask capi` compiles each C program of
   `hipp-capi/probes/` against the pinned SQLite and against hipp (the
   shared and the static library), and requires the same output and the
   same exported names. CI runs it.
5. **The library is built as `libhipp_sqlite3`.** Cargo puts its output
   directories on the library path of what it runs, where a
   `libsqlite3.so` would shadow the system's. `cargo xtask capi --install
   PREFIX` installs it under SQLite's names, and its soname is
   `libsqlite3.so.0`.

## How it works

```mermaid
flowchart LR
    C[C program] -->|sqlite3_*| API[entry points]
    API --> M[connection mutex]
    M --> S[sqlite3_stmt: text, values, row]
    S -->|at most one live| E[hipp Statement]
    E --> K[hipp Connection]
    K --> F[Store: file or memory]
    M -. another statement runs .-> P[park: read the rest of the rows]
    P --> S
```

- **Many statements, one engine.** A hipp `Statement` borrows its
  `Connection`, and a C program keeps many statements at once. So the SQL
  text, the bound values and the current row live in the C statement, and
  at most one of a connection's statements holds the engine. When another
  needs it, a query part-way through has its remaining rows read into
  memory (up to 256 MiB, then `SQLITE_NOMEM`), and an idle statement is
  prepared again when it next runs.
- **Variadic functions** (`sqlite3_mprintf()`, `sqlite3_config()`, ...)
  cannot be defined in stable Rust. One C file (`csrc/variadic.c`) reads
  their arguments into an array. It needs a C compiler and the `cc` build
  dependency, in this crate only.
- **Functions and collations** are kept with the C connection and given to
  the engine each time it opens its own, so registering one does not read the
  file. While the engine runs, a flag outside the connection's state turns
  away every call that would touch that state: the engine has it, and a second
  reference would be undefined behaviour. What a function may read (the
  counters, the limits) is copied out before the engine starts.
- **Files are shared** as the engine shares them (ADR 0012), with other
  connections and other processes, SQLite's included. The engine calls the
  busy handler while it waits for a lock.
- **Opening is lazy**, as in SQLite: the file is created at once and read
  on first use, so a file that is not a database fails in the first
  statement.
- **Threads.** The library is serialized (`sqlite3_threadsafe()` is 1): each
  call takes its connection's recursive mutex.

## What it does not do

| Missing | What a program sees |
|---|---|
| SQL on a connection from inside a function or a collation it runs | the call returns `SQLITE_MISUSE`; reading counters, limits and client data works |
| Update, commit, rollback and WAL hooks | not exported |
| Online backup, incremental blob I/O | `sqlite3_backup_init()` returns null, `sqlite3_blob_open()` fails |
| Virtual tables in C, extensions, authorizers, VFSes, custom allocators | registering one fails |
| A shared cache | `cache=shared` on a memory database fails |
| Bytecode `EXPLAIN` | an error, as in the engine |

Smaller differences:

- `sqlite3_interrupt()` and the progress handler are looked at when a
  statement starts, at each row, and when a read-only statement reads a page
  from its file. A long computation over cached pages runs to its end.
- `INSERT ... RETURNING` outside a transaction commits at its first step.
- A `PRAGMA` that sets something does so when stepped.
- A query part-way through holds its read lock until another statement of its
  connection needs the engine. Its rows are in memory then, and another
  connection may commit before it ends.
- Where hipp does not know the system's file locks (ADR 0012 lists those it
  knows), a connection that may write has the file to itself in its process,
  and other processes are not kept out.
- Alternating between statements prepares each again: a loop over two
  statements costs more than it does in SQLite.
- Of a function's arguments, `sqlite3_value_frombind()` is always 0, and one
  bound with `sqlite3_bind_pointer()` is a plain NULL.
  `sqlite3_result_pointer()` returns NULL too.
- `sqlite3_set_auxdata()` keeps its data until the call ends, not for the
  next row.
- A function is registered for every text encoding at once, the last
  registration winning; SQLite keeps one for each encoding.
- A collation defined for several encodings is always used in its UTF-8 form,
  then its UTF-16BE one; SQLite goes by the database's encoding. BINARY cannot
  be replaced.
- A table whose collation is not defined cannot be read or written, where
  SQLite fails only when it compares (ADR 0014). The message names the
  collation only when the statement does.
- The callback of `sqlite3_collation_needed()` is called for each unknown
  collation that the statement names, then, if a table lacks one, for those
  that any table names; SQLite calls it for the ones it comes to compare with.
- When clean-up runs (`xFinal` of a statement that failed, destructors) can
  differ. SQLite does not promise it.
- SQL text that is not valid UTF-8 is refused.
- `sqlite3_limit()` enforces the length, SQL length and variable number
  limits. The others are kept and reported only.
- `sqlite3_db_config()` accepts the settings hipp already has, and turns
  foreign keys, legacy ALTER TABLE and a trusted schema on or off; changing
  another is an error.
- Memory counters cover `sqlite3_malloc()`, not the engine's own memory.
- After a failed prepare, the tail pointer is past the statement rather than
  at the token that failed.

## Alternatives

- **An FFI feature in the core crate:** rejected. It would bring `unsafe` and
  a C compiler to embedded builds that want neither.
- **A new C interface of hipp's own:** rejected. Nothing speaks it.
- **Exporting every name, with hooks that never fire:** rejected by
  decision 3.
- **Waiting for a statement that does not borrow its connection:** the engine
  could keep several cursors open in time, and the parking would go. It does
  not change the interface, so it need not come first.

## Consequences

- hipp can stand in for `libsqlite3` in programs that stay within the table
  above. Ubuntu's own Python runs on it unchanged: of the 466 tests of
  Python 3.12's `sqlite3` module, 401 pass and 5 are skipped. Of the 60 that
  fail, 59 need a feature in the table and one sets
  `SQLITE_LIMIT_FUNCTION_ARG`.
- Each engine feature that SQLite exposes through C now has a second half: its
  entry points here and a probe.
