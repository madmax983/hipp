# ADR 0014 — Application-defined collations

- **Status:** accepted (2026-12-22), in v0.17
- **Context:** SQLite lets an application define collating sequences
  (`sqlite3_create_collation_v2`), and issue #67 asks hipp for them. hipp's
  `Coll` was an enum of the three built-in ones: a small `Copy` value that
  every comparison, sort, key and index descriptor carries, down to the
  B-tree. About 60 call sites compare with one, most with no route back to
  the connection.

## Decision

1. **`Connection::create_collation(name, compare)`** takes a closure over two
   UTF-8 strings. `remove_collation(name)` removes it. They are part of the
   `functions` leaf (ADR 0010), so of `xl`.
2. **`Coll::User` holds a `&'static` slot**: a name and a cell with the
   closure. So `Coll` stays `Copy`, and no comparison needs a new parameter.
   The slot is leaked (`Box::leak`, no `unsafe`). The closure is not: it is
   dropped when the collation is replaced or removed, or when the connection
   closes. With `std` an emptied slot goes to a per-thread list and serves
   the next collation of the same name, so the leak is bounded by the number
   of names. Without `std` each new connection that defines a collation leaks
   one slot (about 40 bytes and the name).
3. **The catalog is read again after a change.** The next `prepare` after a
   change reads the schema again, for main, TEMP and each attached database.
   A name that is not defined gets a slot marked missing. Nothing compares by
   it: the planner fails where SQLite looks the collation up
   (`Coll::refused`), an index it orders is `opaque` (queries skip it, writes
   to it fail), and a WITHOUT ROWID table that has it is refused. Comparing as
   BINARY instead would misplace index entries.
4. **BINARY cannot be replaced.** The engine compares with it directly.
   SQLite accepts the call but applies it only to a written `COLLATE binary`,
   and its own schema lookups can then fail. NOCASE and RTRIM can be replaced.

Alternatives: a slot number in `Coll` needs the registry at every comparison;
an `Rc` in `Coll` ends `Copy` for every plan node that holds one.

## Consequences

- A comparison that is not a total order gives rows in some order and may
  leave an index inconsistent, as in SQLite. It does not panic: hipp's sort
  accepts any comparison.
- In a UTF-16 database the closure still gets UTF-8, like a `SQLITE_UTF8`
  collation in SQLite.
- `Coll` now needs a connection's thread: `UserColl` is neither `Send` nor
  `Sync`, as `Connection` already is not.
