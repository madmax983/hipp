# Architecture

How hipp is put together. The design rationale is in [`SPEC.md`](SPEC.md)
(the original design foundation) and the [ADRs](adr). This page describes
the code as it stands.

## Layers

```mermaid
flowchart TD
    app["Application (Rust)"] --> api["session: Connection / Statement<br/>prepare · step · bind · column_*"]
    cli["hipp-cli (std)"] --> api
    api --> sql["sql/: lexer · parser · AST · parameter binding"]
    api --> plan["planner<br/>session.rs · xplan (expr_index) · xjoin / xmulti / flatten (planner)"]
    plan --> exec["tree-walking executor<br/>session.rs · session/stream · cte · trigger · fkey · …"]
    exec --> eval["query: resolved-expression evaluator<br/>agg · func · math · window · json · datetime · rules"]
    exec --> vt["virtual tables: vtab · rtree · fts5 · fts3 · json_tvf"]
    exec --> bt["btree: table and index B-trees, cursors<br/>wr (WITHOUT ROWID) · utf16 · autovac"]
    bt --> rec["record: serial types, affinity"]
    bt --> pager["pager: page cache, rollback journal, commit machine<br/>wal (write-ahead log)"]
    pager --> storage["storage: async Storage / SidecarFile traits<br/>MemStorage · FileStorage (std)"]
    storage --> medium[("flash · SD · file · RAM")]
    arena["arena: statement / transaction / catalog bump arenas"] -.-> api
    arena -.-> exec
    schema["schema: catalog built from sqlite_schema"] -.-> plan
```

A statement goes **SQL text → tokens → AST → resolved plan → executor**,
which pulls rows from B-tree cursors through the pager, and the pager reads
and writes pages through the caller's `Storage`.

## Modules

| module | role | feature |
|---|---|---|
| `arena` | scoped bump arenas with hard maxima. Exhaustion is an error, not an abort. The only `unsafe` blocks in the engine (a bounded exception, SPEC §6). | core |
| `storage` | the async `Storage` / `SidecarFile` traits, `MemStorage`, `FileStorage`, `block_on` | core (`FileStorage`: `std`) |
| `pager` | the page pool, the rollback-journal protocol, the resumable commit machine, hot-journal recovery | core (the MEMORY / OFF / TRUNCATE / PERSIST journal modes: `journal_modes`) |
| `wal` | the write-ahead log: frames, checksums, the heap wal-index, checkpoints | `wal` |
| `lock`, `oslock`, `pager/share`, `wal/shm`, `session/share` | several connections per file (ADR 0012): the lock levels, the OS calls behind them, read and write transactions with refresh and hot-journal recovery, the shared wal-index, and schema refresh per statement | `locking` |
| `btree` | table and index B-trees: search, cursors, overflow chains | core |
| `btree/node`, `btree/balance`, `btree/edit` | the write side, ported from SQLite's `btree.c` so that files match byte for byte (ADR 0011): one page edited in place, siblings balanced, rows and entries stored and removed | core |
| `btree/load` | an index filled from a whole table: a sort in bounded memory, then a bulk load | `indexes` |
| `wr` | WITHOUT ROWID tables, as clustered index B-trees behind the rowid-shaped B-tree interface | `without_rowid` |
| `utf16` | UTF-16 text conversion and record translation at the B-tree boundary | `utf16` |
| `autovac` | auto-vacuum pointer maps and page moves | `autovacuum` |
| `record` | the record format (serial types, varints), `Value` / `OwnedValue`, affinity | core |
| `schema` | the catalog read from `sqlite_schema`: tables, indexes, views, triggers | core |
| `sql` | lexer, parser and AST (`sql/parser.rs` holds the tiny grammar and the full one), parameter binding (`sql/bind`), the trigger NEW. / OLD. binder (`sql/trig`) | core |
| `session` | `Connection` / `Statement`, planning and the tree-walking executor | core |
| `session/stream` | streamed top-level queries, which hold no source rows | `sql` |
| `session/pragma` | the PRAGMA statements and the integrity check | `sql` |
| `session/pragma_lists` | `function_list`, `module_list`, `pragma_list`, `compile_options` | `pragma_lists` |
| `session/settings`, `session/trust` | the settings pragmas; what `trusted_schema` refuses in views, triggers, CHECKs and DEFAULTs | `pragma_settings` |
| `function`, `session/functions` | application-defined SQL functions: the registry, the `Aggregate` / `WindowAggregate` traits, `Connection::create_*_function` (ADR 0010) | `functions` |
| `collation` | application-defined collating sequences (`Coll::User`, ADR 0014) | `functions` |
| `session/colnames` | result column names and declared types (`Statement::column_name` / `column_decltype`) | `sql` |
| `session/errname` | constraint-failure messages that name the object (`UNIQUE constraint failed: t.a`), CHECK labels (ADR 0008) | `sql` |
| `session/cte` | view and CTE expansion, the recursive-CTE queue | `sql` |
| `session/maint` | savepoints, VACUUM, REINDEX, ANALYZE | `sql` |
| `session/xfer` | `INSERT INTO d SELECT * FROM s` between tables of one shape, as a copy of records | `sql` |
| `session/alter`, `session/temp` | ALTER TABLE, the TEMP database | `sql` |
| `session/trigger`, `session/fkey` | trigger programs, foreign-key actions and checks | `triggers`, `foreign_keys` |
| `session/alter/cons` | ALTER TABLE adding and dropping constraints | `alter_constraints` |
| `session/trigger/xdb`, `session/alter/texts` | TEMP triggers that reach across databases, and ALTER TABLE's edits of the TEMP schema | `temp_triggers` |
| `session/xindex` | the access planner for expression / partial indexes | `expr_index` |
| `session/join`, `session/flatten` | the join planner (path solver, automatic indexes, Bloom filters, stat1), the subquery flattener, push-down | `planner` |
| `session/unfold` | UNION ALL subqueries flattened into their reader (one copy of it per arm), a compound's ORDER BY by name | `planner` |
| `xplan`, `xmulti`, `xjoin` | index strategies: single-table loops, MULTI-INDEX OR, skip-scans, min / max, join loops | `expr_index`, `planner` |
| `session/eqp` | EXPLAIN QUERY PLAN | `explain` |
| `session/attach` | ATTACH / DETACH, cross-database statements, the super-journal | `attach` |
| `session/far` | other databases lent to a write of an attached or TEMP table, read a page at a time | `attach`, `attach_index` |
| `session/vtab`, `vtab` | the virtual-table module abstraction, `generate_series`, `dbstat` | `vtab` |
| `session/vtab_db` | virtual tables of the TEMP and attached databases: name lookup, their rows read through their own connection, pending full-text terms flushed together | `vtab_db` |
| `session/json_tvf` | `json_each` / `json_tree` | `json` |
| `rtree`, `session/rtree` | the R*Tree module | `rtree` |
| `fts5/`, `session/fts5` | FTS5: tokenizers, the query language, segments, merges, `bm25` / `highlight` / `snippet`. `fts5/sdel` holds tombstones and secure-delete. | `fts5`, `fts5_delete`, `fts5_options` |
| `fts3/`, `session/fts3` | FTS3 / FTS4: `tok` and `config` (tokenizers, table options), `expr` and `eval` (the query language and its cursor), `doclist` and `seg` (position lists, segments), `aux` (`snippet` / `offsets` / `matchinfo`); the session part reads and writes the shadow tables, flushes and merges. | `fts4` |
| `query` | the resolved-expression evaluator: operators, CAST, CASE, comparison and collation rules | `query` |
| `agg` | aggregate folding: SQLite's sum / avg rules, the percentile family, aggregate ORDER BY and DISTINCT | `query` |
| `func` | `printf` and the scalar function library | `sql` |
| `math` | correctly rounded math functions (no libm) | `math` |
| `window` | window functions on SQLite's frame engine | `window` |
| `json` | JSON and JSONB | `json` |
| `jsub` | where a nested JSON value keeps its subtype: subqueries, min / max, GROUP BY, windows, generated columns, values being written | `json` |
| `datetime` | a model of SQLite's `date.c` | `datetime` |
| `rules` | CHECK, generated-column, STRICT and DEFAULT rules | `query` |
| `systime` | the host clock and time zone | `std` |
| `error` | the remedy-named error enums; `error::sqlite` maps each to SQLite's result code and message text; `error::note` keeps the connection's last full message, object names included (`sql`; for every error with `error_text`, ADR 0008) | core |
| `vm` | an experimental register VM (ADR 0005 / 0007). It is hidden, in no profile, and frozen: it measured larger than the tree executor in every profile. | `vm` (hidden) |
| `bin/hipp_thumb_demo` | the bare-metal program the size gates measure | — |

`hipp-cli/` is a separate crate: the `sqlite3`-compatible shell. `runtimes/`
is another: the tokio, smol and embassy examples. It is kept apart so the core
crate has no dependencies, not even dev-dependencies.

## Key decisions

- **Async storage, no runtime** (SPEC §5.1, decision D2). The I/O surface is
  `async fn`, and all durable progress lives in state machines stored in the
  `Connection` / `Statement`, so every future can be dropped at an await point
  (see the [guide §9](GUIDE.md#9-async-executors-cancellation-threads)).
- **Arenas, not a general heap discipline** (SPEC §7.5). Three scopes
  (statement, transaction, catalog), each with an initial size and a hard
  maximum the caller sets.
- **A tree-walking executor.** A bytecode VM was built and measured (ADR 0005,
  ADR 0007). It was larger in every profile, so it stays frozen behind a
  hidden feature.
- **Features name capabilities** (ADR 0006), grouped into size-gated
  profiles (ADR 0001–0004). A build without a feature refuses what the
  feature would add, and never misreads it.
- **SQLite parity is checked differentially** against a pinned 3.54.1
  oracle (decision D1). A silent wrong answer is fixed in every profile,
  ungated (ADR 0001).
- **The C interface is a crate of its own** (`hipp-capi`, ADR 0013, which
  supersedes decision D3): the core has no C and no `unsafe` for it.

## Tests

| where | what |
|---|---|
| `src/**` unit tests | per-module tests, run in every profile by CI |
| `tests/*.rs` | integration and differential tests against the pinned `sqlite3` (`tests/common`), one file per unit of work (`*_v16.rs`, `*_v17.rs`) |
| `tests/gates.rs`, `tests/size_v17.rs` | the RAM and allocation gates |
| `tests/crash.rs` | crash injection at every write of a commit, plus real SQLite recovering hipp's journals |
| `hipp-cli/tests/` | the CLI diffed byte for byte against the `sqlite3` shell |
| `examples/`, `runtimes/examples/` | the profile examples, run in every profile by `cargo xtask examples`, and the async-runtime examples |
| miri (CI) | the arena's `unsafe` and an end-to-end engine run |
| `xtask/` | every CI job as a `cargo xtask` task (ADR 0009), with unit tests of the size gate's ELF reader, the ratchet verdicts and the report parsers |
