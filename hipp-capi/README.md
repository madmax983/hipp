# hipp-capi

SQLite's C interface over [hipp](../README.md): a `libsqlite3` that C programs,
and languages that load the library, can use in place of SQLite's own. It
follows SQLite 3.54.1 and ships that version's `sqlite3.h`.

## Build and install

```bash
cargo xtask capi --install /opt/hipp
```

This installs `lib/libsqlite3.so`, `lib/libsqlite3.so.0`, `lib/libsqlite3.a`,
`lib/pkgconfig/sqlite3.pc` and `include/sqlite3.h`. It needs a C compiler. The
layout and the soname are for Linux; on other systems use what
`cargo build -p hipp-capi --release` puts in `target/release`
(`hipp_sqlite3`).

## Use

```c
#include <sqlite3.h>
#include <stdio.h>

int main(void) {
  sqlite3 *db;
  sqlite3_stmt *s;
  if (sqlite3_open("app.db", &db) != SQLITE_OK) return 1;
  sqlite3_exec(db, "CREATE TABLE IF NOT EXISTS t(a)", 0, 0, 0);
  sqlite3_exec(db, "INSERT INTO t VALUES(42)", 0, 0, 0);
  sqlite3_prepare_v2(db, "SELECT a FROM t", -1, &s, 0);
  while (sqlite3_step(s) == SQLITE_ROW) printf("%d\n", sqlite3_column_int(s, 0));
  sqlite3_finalize(s);
  return sqlite3_close(db);
}
```

```bash
cc app.c -I/opt/hipp/include -L/opt/hipp/lib -lsqlite3
LD_LIBRARY_PATH=/opt/hipp/lib ./a.out
```

A program already linked to SQLite's shared library runs on hipp with the
last line alone.

## What is missing

A call whose feature hipp lacks returns an error, and `sqlite3_errmsg()` says
which. The list, and the smaller differences, are in
[ADR 0013](../docs/adr/0013-a-sqlite3-c-interface.md). Three to know first:

- A connection that may write has the file to itself. A second connection in
  the same process gets `SQLITE_BUSY`, and **another process is not kept
  out**: this interface does not use the engine's file locks yet.
- A function registered with `sqlite3_create_function()` cannot run SQL on the
  connection that is calling it.
- The update, commit, rollback and WAL hooks are not exported, so a program
  that calls them does not link.

## Test

```bash
cargo test -p hipp-capi
```

```bash
cargo xtask oracle && cargo xtask capi
```

The second runs each program in [`probes/`](probes) twice, linked to SQLite and
to hipp, and compares what they print. To add a probe, add a `.c` file there.
