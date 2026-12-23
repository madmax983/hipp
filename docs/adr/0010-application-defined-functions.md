# ADR 0010 — Application-defined SQL functions

- **Status:** accepted (2026-12-22), in v0.17
- **Context:** SQLite lets an application add SQL functions
  (`sqlite3_create_function_v2`, `sqlite3_create_window_function`), and
  issue #67 asks hipp for them. An index, a CHECK or a view in a shared
  file may call one, and the REGEXP operator does nothing until the
  application defines `regexp()`. Mark confirmed (2026-12-22) that they are
  part of SQLite parity. The README listed them as left out on purpose; it no
  longer does. Loadable extensions stay out: they are C shared libraries.

## Decision

1. **Methods on `Connection`, over Rust closures and traits.**
   `create_scalar_function` takes a closure over a `Context` (the
   arguments). `create_aggregate_function` and `create_window_function`
   take a closure that makes a state implementing `Aggregate` (`step`,
   `finish`) and, for windows, `WindowAggregate` (`inverse`, `value`).
   `remove_function` removes one. The closure owns what SQLite's
   `pApp` / `xDestroy` manage: replacing, removing or closing drops it.
2. **SQLite's lookup.** A function is found by name and argument count, an
   exact count before "any" (-1), and an application's before a built-in
   one. So an application can replace `upper(x)`, or `like()`, which LIKE
   then calls. A removed function still hides the built-in it replaced, as in
   SQLite.
3. **SQLite's flags.** `DETERMINISTIC` is required in indexes and generated
   columns. `DIRECT_ONLY` refuses a call read from the schema of a database
   file. With `PRAGMA trusted_schema = OFF` (`pragma_settings`) the schema
   may call only functions registered `INNOCUOUS`.
4. **The registry lives with the connection's notes** (`error::note`, ADR
   0008), which every statement arena already points to. So the parser and
   the resolver see it without a new parameter, and attached and TEMP
   databases share it. A resolved call holds a slot number and the flags
   (`UserFn`, `Copy`), which keeps the expression tree's nodes `Copy` where
   they were. Slots are never reused, and a registration needs `&mut
   Connection`, so no statement can see one change.
5. **An `xl` leaf, `functions`.** It costs 32 KB; `max` has 6 KB left. In
   the other profiles the hooks compile to nothing.
6. **Calls are synchronous and must not re-enter the connection.** The
   signatures give a function no way to reach it.

```mermaid
flowchart LR
    app["create_*_function"] --> reg["Registry<br/>(name, count) → body, flags"]
    sql["f(x) · x REGEXP p"] --> parse["parser: operator → call"]
    parse --> res["resolver: Registry, then built-ins"]
    reg --> res
    res --> node["ScalarFn::User / AggKind::User<br/>(slot, flags)"]
    node --> ev["eval · agg · window"]
    reg -- "body by slot" --> ev
    ev -- "FunctionError" --> err["SchemaKind::Function<br/>code + message"]
```

## Consequences

- `SchemaKind` gains `Function { code }`, `UnsafeFunction` and
  `FunctionDefinition`. A function's own error keeps its result code
  (extended ones too) and its message (`Connection::error_message`).
- A file whose schema calls an application's function needs it defined on
  every connection that uses that part, as in SQLite.
- A result is computed when the executor needs it. SQLite computes a
  deterministic call with constant arguments once per statement; hipp calls
  it for each row. The results are the same; the number of calls is not.
- A panic in a function unwinds through hipp to the caller, like a panic in
  a `Storage` implementation.
- Custom collations (`sqlite3_create_collation`) are a separate change.
