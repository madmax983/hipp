# Changelog

All notable changes to hipp. Versions follow the milestones in
`STATUS.md`; the oracle pin is SQLite 3.54.1 throughout.

## Unreleased (0.17)

### Smaller builds

- Every profile is smaller on a microcontroller, with the same behaviour:
  `max` by 134,308 bytes, `xl` by 208,716, `full` by 67,040 and `tiny` by
  6,064. `max` has 135,332 bytes left of its 1 MiB budget (it had 1,024).
  32 KB of this needs a storage error (`Storage::Error`) of at most two bytes;
  see the guide, [Implementing `Storage`](docs/GUIDE.md#10-implementing-storage).
- CREATE TABLE and other statements that declare names compile faster: a name
  is looked up among SQLite's keywords by a binary search.
- **Rust API:** the lists `Connection::tables()`, `indexes()` and `views()`
  return borrow the connection until they are dropped (`AVec` has its own
  `Drop`). Code that kept one in a variable and then used the connection
  needs a `drop(list)` between the two; the compiler points to the place.
- **Rust API:** the numbers in an `Error` have types of their own:
  `error::Size` (`offset`, `needed`, `index`) and `error::PageNumber`
  (`page`). They print and compare like the `usize` and `u32` they were, and
  `get()` returns those; a pattern such as `CorruptPage { page: 2 }` becomes
  `CorruptPage { page } if page == 2`. On a microcontroller they are capped, at
  65,535 and 16,777,215, and a `ResultCode` over 65,535 keeps only its low byte.
- **Rust API:** `AVec::extend_from_slice` and `replace_range` need `T: Copy`
  (`extend_cloned` clones), an `AVec` is read by value with
  `arena::IntoIter`, and `AVec::append` and `split_off` are new. In
  `query::RExpr::Agg`, `marks` holds the four flags.

### Faster IN lists

- `x IN (1, 2, ...)` over many rows searches a sorted copy of the list instead
  of comparing each item, for literals and bound parameters.
  `examples/bolt_batches` (new: an ORM's batches of ids) runs 14.7% / 25.5% /
  38.2% fewer instructions at n=500 / 1000 / 2000 (lists of 50 / 100 / 200),
  with 38.2% fewer allocations at n=1000.
- **Rust API:** the items of a `query::RExpr::InList` are a `query::InItems`,
  which reads as the `AVec` it was and is made from one with `into()`.

### A WAL database that SQLite holds (Linux)

- **Fixed:** without shared-file locking (`max` with `std`, or a storage that
  offers no locks), hipp could open a WAL database that a live SQLite
  connection held, if other processes locked or unlocked files in that moment.
  It now asks the system for the lock on the file itself.

### Pragma functions and TEMP triggers in cross-database writes

- `xl`: a write of an attached or TEMP table may read a `pragma_*`
  function, `pragma_integrity_check` or `dbstat`, with any arguments, also
  through a view or in a trigger's program (it was refused). They answer
  from the connection's databases, as in SQLite.
- **Fixed a damaged index** (`max`, `xl`): a transaction that wrote main and an
  attached file lost the index entries it gave full-text tables of the
  attached one, so MATCH missed those rows and SQLite called the index
  malformed. To repair such a table: `INSERT INTO t(t) VALUES('rebuild')`.
- `xl`: writes with TEMP triggers can read virtual tables of other
  databases, an UPDATE or DELETE can read a `dbstat` table made in TEMP or
  an attached database, and full-text writes by TEMP triggers count in
  `changes()` and `total_changes()` as in SQLite.
- **Fixed a wrong answer:** a TEMP view over a pragma function, read by a
  write of a TEMP table, gave the TEMP database's answer or no rows.
- A write of an attached or TEMP table refuses a stored view that uses a
  function or virtual table the schema is not trusted with
  (`PRAGMA trusted_schema`), as a query of the view does.
- `xl`: a write whose TEMP triggers reach another database reads the other
  databases' tables by their indexes, so its unordered rows come in
  SQLite's order. It read each table whole again after each trigger run.
- `EXPLAIN QUERY PLAN` shows `UPDATE main.t` as `main.t`, and names the
  right table in a `count(*)` of another database's.

### Shared files from C (issue #67, ADR 0013)

- `hipp-capi`: connections share a file with each other and with other
  processes, through SQLite's own locks (ADR 0012). `sqlite3_busy_timeout()`
  and `sqlite3_busy_handler()` wait for a lock, `sqlite3_serialize()` reads
  one state of a file that others write, and `sqlite3_txn_state()` reports
  the read transaction of an open `BEGIN`.
- For Rust callers: `Connection::in_read_transaction()` (`locking`).

### Collations from C (issue #67, ADR 0013)

- `hipp-capi`: `sqlite3_create_collation()`, `_v2()` and `16()`, and
  `sqlite3_collation_needed()` and `16()` work. BINARY cannot be replaced.

### Index lookups with a scalar subquery

- **Fixed a wrong answer** (`max`, `xl`): `WHERE a = (SELECT i FROM m ...)`
  could lose or add rows when `a` had an index and the types of the two
  columns differ (`a` untyped and `i` INTEGER, or `a` TEXT and `i`
  untyped). The index was probed with a value converted the wrong way.
- `UPDATE` and `DELETE` with `WHERE col = (SELECT ...)` (also `<`, `>`,
  `BETWEEN`) look the rows up by an index on `col` or by rowid, as SQLite
  does; they scanned the whole table.
- `changes()` is 0 after an `EXPLAIN QUERY PLAN` of an INSERT, UPDATE or
  DELETE, as in SQLite; it kept the count of the statement before.
- `EXPLAIN QUERY PLAN DELETE FROM t` with no WHERE prints no plan, as in
  SQLite, which clears the table whole, unless a trigger, RETURNING or a
  foreign key needs the rows.

### Views and CTEs across databases

- `CREATE TABLE aux.c AS SELECT ...` reads views of main and of other
  attached databases (it was refused).
- A CTE may have the name of a view or table of another database that the
  statement reads (it was refused for a view).
- **Fixed wrong answers:** beside a CTE of the same name, `aux.t` and
  `temp.t` read the CTE instead of the table, and an unqualified write
  target (`WITH t AS (...) DELETE FROM t`) skipped the TEMP table of that
  name for main's.
- A TEMP view is read by statements that also read attached tables, or
  that write a main or attached table.
- `SELECT x.*` tells a subquery or CTE from a table of the same name.
- `VACUUM temp` and `VACUUM temp INTO 'file'` do nothing, as in SQLite
  (the second was refused).
### Whole-table copies between databases

- **Fixed, wrong rowids:** `INSERT INTO d SELECT * FROM s` keeps the rowids
  of `s` when the two tables are in different databases (main, TEMP or
  attached), as SQLite does. hipp numbered the rows from 1. It applies, as
  within one database, when `d` is empty, has an index and has no INTEGER
  PRIMARY KEY.
- Such a copy into an attached file leaves that file byte for byte as SQLite
  does (`xl`).
- **Fixed:** an UPDATE or DELETE trigger on `d`, or another table's foreign
  key that names `d`, no longer makes the copy renumber its rows.
  `PRAGMA count_changes` does, as in SQLite.
- **Fixed:** SQLite checks no foreign key in such a copy, and hipp now
  agrees: a key that names `d` by columns without a unique index is an error
  only if the copy needs `d` to be empty, and the copied rows do not settle
  a deferred violation.
### Virtual tables: TEMP and attached databases, FTS5 options, renames

- New leaf feature `vtab_db` (in `xl`): `CREATE VIRTUAL TABLE` in the TEMP
  database and in attached ones, for every module (R*Tree, FTS5, FTS3 / FTS4,
  `dbstat`, `fts5vocab`, `fts4aux`). Statements join them with tables of any
  database, and a TEMP vocabulary table can name another database's table.
- New leaf feature `fts5_options` (in `xl`): the FTS5 table options `locale`,
  `tokendata` and `contentless_unindexed`, and `fts5_locale()`,
  `fts5_get_locale()`, `fts5_insttoken()` and `fts5_source_id()`.
- New leaf feature `vtab_alter` (in `xl`): `ALTER TABLE ... RENAME TO` of a
  virtual table rewrites the views, triggers and foreign keys that name it,
  TEMP ones included.
  It used to be refused while the schema had a view or trigger.
- R*Tree: `INSERT ... RETURNING` and `UPDATE ... FROM` work.
- `PRAGMA integrity_check` and `quick_check` check R*Tree and FTS5 tables, and
  accept a virtual table's name. Damage in one was reported as `ok`.
- Fixed: writing an FTS table whose shadow table has an index (SQLite can make
  one) left that index out of date. Such a write is now refused.
- Fixed: after a write to an FTS5 table, `total_changes()` left out the
  shadow-table rows SQLite counts, and `last_insert_rowid()` could differ
  after a DELETE, an UPDATE or CREATE.
- Fixed: a `RETURNING` subquery that reads the virtual table being written
  gave the first row's answer for every row, and its MATCH missed the rows
  just inserted.
- Fixed: `INSERT OR IGNORE` into a contentless FTS5 table is an error on a
  duplicate, as in SQLite. After an unknown FTS5 command fails in a
  transaction, the terms it flushed stay flushed.
- Fixed: `ALTER TABLE ... RENAME` was refused when the schema held a virtual
  table made without arguments (`USING dbstat`).
- Fixed: `ALTER TABLE` of any table failed with "no such table" while a TEMP
  view or trigger read a virtual table.
- Shell: `random()` and `randomblob()` differ from run to run. Every run gave
  the same values.
### Aggregates in writes, target aliases, COLLATE on a rowid, ALTER TABLE over a broken view

- An aggregate where a write may have none (`UPDATE t SET a = max(b)`,
  `DELETE FROM t WHERE a = (SELECT max(t.b) FROM v)`, INSERT values, upserts,
  RETURNING, an ON clause, LIMIT, ATTACH, a table-valued function's
  arguments, trigger bodies) is "misuse of aggregate", as in SQLite. It was
  "not supported by this build". In a column's DEFAULT it is an unknown
  function.
- `UPDATE view SET a = max(b)` through an INSTEAD OF trigger is the same
  error. It ran the trigger once, a wrong answer.
- `UPDATE t SET a = max(s.b) FROM s ...` runs, and changes the one row SQLite
  changes; window functions work there too (`nested_from`, in `xl`).
- `WHERE rowid = 1 COLLATE bogus` runs: a condition the rowid is searched by
  never looks its collation up (`planner`, in `xl`).
- ALTER TABLE works beside a view or trigger that only fails when it runs: a
  GROUP BY or ORDER BY number that names an aggregate or no column, or a
  misused aggregate.
- `DELETE FROM t AS q WHERE q.a = 1` works; it was a syntax error. As in
  SQLite the alias needs its `AS` (`UPDATE t q SET ...` ran before), and hides
  the table's own name in the WHERE clause and SET, but not in RETURNING,
  where only the table's name qualifies a column.
- `PRAGMA table_info` of a view that cannot run fails when it is prepared.

### hipp writes the same file as SQLite, byte for byte (ADR 0011)

- The same statements now give the same database file: every row on the
  same page at the same offset, the same page numbers and freelist, and the
  same bytes in the parts of a page nothing uses. Before, files held the
  same rows, but multi-page files differed in bytes and sometimes in page
  count. This covers tables, indexes, WITHOUT ROWID tables, `CREATE INDEX`,
  `REINDEX`, `VACUUM`, `ALTER TABLE`, `ANALYZE`, auto-vacuum files, R*Tree
  and FTS5 shadow tables.
- One difference is left: pages on the freelist may hold other old bytes,
  because hipp's default page cache is much smaller than SQLite's. Nothing
  reads them. A larger `Config::cache_pages` removes it.
- **Fixed, wrong rowids:** `INSERT INTO d SELECT * FROM s` between tables of
  the same shape keeps the rowids of `s` when `d` is empty, has an index and
  has no INTEGER PRIMARY KEY, as SQLite does. hipp numbered the rows from 1.
- `ANALYZE` also clears stale rows from the `sqlite_stat3` and
  `sqlite_stat4` tables another build left in the file, as SQLite does.
- `CREATE INDEX`, `REINDEX` and `VACUUM` sort an index's entries and pack
  its pages, so a new index is smaller.
- Bulk writes are faster: 1.8 to 2.2 times for appends and index builds, 4
  times for random inserts, 5 to 7 times for bulk deletes and updates.
- Every profile is smaller: `full` by 15 KB, `max` by 21 KB and `xl` by
  23 KB.

### FTS3 and FTS4 full-text search (issue #62)

- New leaf feature `fts4` (in `xl`, the default profile; at about 110 KB it
  does not fit `max`): `CREATE VIRTUAL TABLE ... USING fts3(...)` /
  `fts4(...)` with every table option of SQLite's (`tokenize=simple |
  porter | unicode61`, `prefix=`, `order=`, `content=`, `languageid=`,
  `notindexed=`, `matchinfo=`, `compress=` / `uncompress=`), the enhanced
  query syntax through MATCH, `snippet()`, `offsets()`, `matchinfo()`,
  `optimize()`, the special INSERT commands, `PRAGMA integrity_check`,
  RENAME and DROP, and the `fts4aux` and `fts3tokenize` modules. The shadow
  tables are byte-compatible with SQLite's, so a file SQLite wrote with such
  a table can now be read and written. New `SchemaKind`s:
  `Fts4Definition`, `Fts4Query`, `Fts4Function` and `Fts4Constraint`.
  With `functions`, `compress=` and `uncompress=` may name the application's
  own functions.
- FTS5 (with `fts5`): inside a transaction, `CREATE TABLE` / `INDEX` /
  `VIEW`, `DROP TABLE` / `INDEX`, `ALTER TABLE`, `REINDEX` and `ANALYZE` now
  flush the terms gathered so far, as in SQLite, so the segments are the
  ones SQLite writes. `EXPLAIN QUERY PLAN` shows an OR of full-text
  searches as `MULTI-INDEX OR`.
- `ALTER TABLE ... RENAME TO` works on `dbstat` and `fts5vocab` tables,
  and dropping a table that does not exist but has a shadow table's name
  is "no such table" rather than "may not be dropped".

### JSON parity: nested values, hidden columns, `subtype()`

- Fixed wrong answers (every profile with `json`): a nested JSON value stays
  JSON, not a quoted string, where SQLite keeps it: a `json_each` value read
  through a FROM subquery, view or CTE that SQLite flattens, `min()` /
  `max()` of any JSON value, and scalar subqueries, compound ones included
  (`json_array((SELECT json('[1]') UNION ALL SELECT 'x'))` is `[[1]]`). It
  becomes a string where SQLite loses it: after a GROUP BY that sorts, and
  in a query with window functions.
- The same for a generated column that returns JSON (`b AS (json(a))`:
  `json_array(b)` is `[[1]]`, not `["[1]"]`), unless the query reads it from
  an index, and for a JSON value being written, which CHECK constraints,
  STORED generated columns, RETURNING, `excluded.x` and triggers' `NEW.x`
  now see as JSON. As on SQLite, that holds for a single VALUES row, an
  UPDATE without FROM and a column default, not for `INSERT ... SELECT`.
- An index on such an expression (`CREATE INDEX i ON t(json_array(b))`, or
  a partial index's WHERE) has the keys SQLite gives it, so both can use the
  same file. Run `REINDEX` on one an earlier hipp 0.17 build wrote.
- NATURAL JOIN no longer matches the hidden columns of a table-valued
  function or virtual table.
- New function `subtype(X)`.
- `t RIGHT JOIN json_each(t.a)` and `FULL JOIN` run (they were refused).
- New leaf feature `json_constraints` (in `xl`, the default profile; `max`
  has no room for it): `FROM json_each WHERE json = X`, `root = X`,
  `json IN (...)`, and the same in ON, USING and `UPDATE ... FROM`. Without
  it such a clause is refused. `FROM json_each` without one has no rows.

### Small SQL gaps: wrong answers and refusals from the parity audit

Wrong answers fixed, in every profile that has the feature involved:

- `TRUE` and `FALSE` name a column when there is one (`CREATE TABLE t("true"
  INT); SELECT true FROM t` read 1), and a view, subquery or CREATE TABLE AS
  column of that name becomes `columnN`, as in SQLite. `x IS TRUE` tests
  truth, so `2 IS TRUE` is 1 through COLLATE and parentheses too.
- `INSERT INTO t SELECT last_insert_rowid() FROM s` writes each row before it
  reads the next, so the function (and `changes()`, `total_changes()`) moves
  with the rows. It read one value for all of them.
- A window call beside an aggregate inside a subquery (`SELECT sum(a) OVER (),
  (SELECT max(t.a)) FROM t`) runs over the grouped row, not over every row.
- `CREATE TABLE x AS SELECT ... FROM sqlite_schema` sees the new table's
  placeholder row.
- Text or a blob with a NUL byte is a real number in arithmetic:
  `typeof(x'3500' + 0)` is `real`.
- A subquery in FROM whose join partner is a FULL JOIN subquery no longer
  loses every row when it has an ON clause (`planner` builds), and `SELECT
  a.* FROM a NATURAL LEFT JOIN a` shows SQLite's columns.
- An alias of a subquery that joins tables, read from another subquery
  (`SELECT (SELECT z.e FROM w y JOIN w z ON z.e = y.e) AS s FROM u WHERE
  (SELECT s + x.c FROM u x)`), no longer loses rows (`expr_index` builds).
- `SELECT (SELECT count(t.a)) AS s ... HAVING (SELECT s)` is "misuse of
  aggregate", as in SQLite. It returned rows.

Statements that were refused and now run:

- Parenthesised joins: `a LEFT JOIN (b JOIN c USING (id)) ON ...`, `(a, b)`,
  `(t) AS x`, nested to any depth (new leaf feature `nested_from`, in `xl`).
- `x IN ((SELECT 1) + 0, 9)`: a list whose first item starts with a
  parenthesised SELECT.
- `SELECT a + 0 FROM t UNION SELECT ... ORDER BY a + 0`: a compound's ORDER BY
  takes an expression one of its SELECTs has as a result column.
- `SELECT (SELECT sum((SELECT t.a))) FROM t`: an enclosing query's aggregate
  whose arguments hold subqueries.
- `UPDATE view SET ... FROM ...` through an INSTEAD OF trigger, and a WITH
  clause before any write to a view (`triggers`).
- `new.k` by name out of a trigger's `(VALUES (new.k), ...)`.
- `SELECT 1 offset` (an alias), and a FROM subquery that would fail but is
  never read (`... WHERE 0`, `LIMIT 0`).

### The last pragmas (issue #55)

- New leaf feature `pragma_settings` (in `xl`, the default profile): the 18
  pragmas hipp still refused. `trusted_schema`, `count_changes`,
  `reverse_unordered_selects`, `automatic_index`, `legacy_alter_table`,
  `full_column_names`, `short_column_names` and `default_cache_size` work as
  SQLite's; `shrink_memory` runs. `cache_spill`, `checkpoint_fullfsync`,
  `empty_result_callbacks`, `fullfsync`, `hard_heap_limit`,
  `read_uncommitted`, `soft_heap_limit`, `temp_store_directory` and `threads`
  are stored and reported as SQLite does, but change nothing in hipp.
- `trusted_schema` off refuses a view, trigger, CHECK or DEFAULT that uses a
  function or virtual table SQLite does not mark innocuous
  (`SchemaKind::UnsafeFunction`, `SchemaKind::UnsafeVirtualTable`), and
  `dbstat` there is refused whatever the setting. `Connection::
  set_trusted_schema` sets it without a statement. **The CLI now starts with
  it off**, as `sqlite3` does, so it refuses such views; the library's
  default stays on, as SQLite's.
  An application's function needs `FunctionFlags::INNOCUOUS` to be used
  there.
- Fixed: a TEMP view over main tables may call a `DIRECT_ONLY` function, and
  ALTER TABLE works beside a view or trigger that names one.
- New leaf feature `pragma_tables` (in `xl`): the `pragma_*` functions are
  ordinary table sources. Their argument may come from another table
  (`sqlite_schema m JOIN pragma_table_info(m.name)`) or from a term on the
  hidden `arg` / `schema` columns; `pragma_foreign_key_check`,
  `pragma_optimize` and `temp.pragma_*` work. `PRAGMA table_info` describes a
  TEMP view over main tables, and `PRAGMA index_xinfo` spells a collation as
  the schema does (`COLLATE nocase` was printed as `NOCASE`).
- The C interface's `sqlite3_db_config()` turns `SQLITE_DBCONFIG_TRUSTED_SCHEMA`
  and `SQLITE_DBCONFIG_LEGACY_ALTER_TABLE` on and off.
- `REINDEX EXPRESSIONS` rebuilds every expression index (with `expr_index`).
- Fixed: `PRAGMA busy_timeout` names its column `timeout`, as SQLite's.
- Fixed: `rtreenode()`, `rtreedepth()`, `highlight()`, `snippet()`, `bm25()`
  and `MATCH` are refused in generated columns and indexes, as in SQLite.
  They were accepted.

### Writes to attached and TEMP tables use main's indexes (issue #99)

- New leaf feature `attach_index` (in `xl`, the default profile): a write
  of an attached or TEMP table that reads another database now plans that
  read as SQLite does, with that database's indexes, rowid lookups,
  statistics and join order, and reads only the pages the plan visits.
  `UPDATE aux.t SET y = (SELECT a FROM m WHERE m.id = t.x)` used to copy
  all of `m` first and scan the copy for every row. `EXPLAIN QUERY PLAN`
  shows the same plans as SQLite, `INDEXED BY` works there, and an
  `INSERT ... SELECT` without ORDER BY gives its rows the rowids SQLite
  gives them when SQLite walks an index. `max` keeps the whole-table reads.
- With `planner` too, FROM subqueries, views and CTEs over another
  database's tables are flattened into the query that reads them.
- `UPDATE ... FROM` a subquery, view or CTE is flattened as SQLite does it
  (with `planner`, in one database too). When several source rows match one
  target row, the row that wins is now SQLite's in the shapes this covers.
- `INSERT INTO temp.t SELECT ...` reading main accepts bound parameters
  (it was refused), in every profile with `attach`.
- `EXPLAIN QUERY PLAN` of a TEMP `INSERT ... SELECT` or `CREATE TEMP TABLE
  ... AS SELECT` that reads main shows the SELECT's plan (it was empty).

### Error messages are SQLite's (rest of issue #54)

- New leaf feature `error_text` (in `xl`, the default profile):
  `Connection::error_message()` and `error_offset()` now give
  `sqlite3_errmsg()`'s and `sqlite3_error_offset()`'s answers for nearly
  every error SQL can raise, not only for missing and duplicate names:
  `table t has 2 columns but 1 values were supplied`, `cannot store TEXT
  value in INT column t.a`, `no such table: main.x`, `1st ORDER BY term out
  of range - should be between 1 and 2`, `error in view v after rename: no
  such column: a`, `misuse of aggregate: sum()`, `bad JSON path: 'x'`,
  `fts5: syntax error near "AND"`, and so on. A name in a statement run on
  the TEMP or an attached database is placed in the text you gave. A
  trigger's `RAISE()` message is the connection's message too. `tiny`,
  `full` and `max` keep the shorter text; error kinds and result codes are
  the same in every profile.
- The shell prints these messages, with SQLite's `^--- error here` lines.
- Fixed: `CREATE TRIGGER ... ON nosuch.t`, naming a database that does not
  exist, was stored; it is refused, as in SQLite (`attach`: max, xl).
- Fixed: `REINDEX nosuch.x` reports the unknown database (every profile
  with REINDEX; the result code is unchanged), and the FTS5 query
  `NEAR(a b, "3")` is an error, as in SQLite: a quoted distance is no
  number.
- `sum(*)` and every aggregate but `count(*)` given `*` report a wrong
  argument count; hipp said "not supported" (every profile with aggregates).
- Changed (`error_text`): CREATE TABLE / INDEX / VIEW of a name in use fails
  in `prepare`, as in SQLite, rather than in the first `step`.
- The same for the features added beside it: ambiguous columns of `*` over
  joins (`ambiguous column name: main.t.a`), writes to `json_each` or a
  `pragma_*` function (`table json_each may not be modified`), ALTER TABLE
  beside TEMP views and triggers, and the place of an out-of-range ORDER BY
  or GROUP BY number.
- Fixed: `DROP TABLE IF EXISTS json_each` succeeded and did nothing; it is an
  error, as in SQLite (`error_text`).
- Fixed: a column of a table named `true` or `false` can be written `true.x`
  (full, max and xl).
- Fixed: when an ALTER TABLE breaks several views and triggers, the error
  names the one SQLite names, the first in the schema (max, xl).
- A lone `@`, `$`, `:` or `#` is an `unrecognized token`, and an
  out-of-range `?NNN` has no error offset, as in SQLite (every profile with
  parameters).

### The shell: the rest of the pin's commands, options and modes (issue #65)

- **Fixed: a parameter in a table-valued function's arguments was never
  bound** (`json_each(?1)`, `pragma_table_info(?1)`, `generate_series(1, ?1)`)
  and read as NULL, a silent wrong answer in the library.
- New `hipp` commands: `.import`, `.backup`, `.save`, `.restore`, `.clone`,
  `.connection`, `.sha3sum`, `.selftest`, `.dbtotxt`, `.testcase`, `.check`,
  `.trace`, `.prompt`, `.excel`, `.www`, `.shell`, `.system`, `.cd`,
  `.explain`, `.crlf`, `.timeout`. `.limit` can change the depth limits.
- `.open` takes `--new`, `--readonly`, `--ifexists`, `--nofollow`,
  `--deserialize`, `--hexdb` and `--maxsize`, and URIs. `.output` and `.once`
  take commands, `-e`, `-x`, `-w`, `--bom`, `--show`, `--keep` and
  `--error-prefix`.
- `.mode` has every mode and option of the pin (`-v`, `--reset`, `--quote`,
  `--align`, `--wrap`, `--limits`, ...), and commands may be shortened as in
  the pin.
- The command line takes `-readonly`, `-ifexists`, `-nofollow`,
  `-deserialize`, `-init`, `-interactive`, `-escape`, `-screenwidth`, `-eqp`
  and the pin's other options, and the start-up file is read. The prompts and
  `.help` text are the pin's.
- A database in memory can `ATTACH` a file, and `ATTACH` takes URIs, in the
  shell. Script input that is not UTF-8 is kept in string literals.
- Fixed: `.tables` left out virtual tables, and `.schema`, `.fullschema`,
  `.tables`, `.indexes` and `.dump` ignored the mode's escapes, limits,
  headers, row count and `--multiinsert`.
- What stays refused, by name, is listed in `hipp-cli/README.md`.
- New library API: `Connection::backup_image` / `restore_image` (whole
  database images) and `Connection::set_depth_limits`.
- The files that a `FileStorage::open_read_only` database attaches are
  read-only too.
- A failed ATTACH names the file (`unable to open database: x.db`), and
  "Expression tree is too large" names the limit in force.

### Custom SQL functions from C (issue #67, ADR 0013)

- `hipp-capi`: `sqlite3_create_function()`, `_v2()` and `16()`,
  `sqlite3_create_window_function()`, `sqlite3_overload_function()`,
  `sqlite3_aggregate_context()`, `sqlite3_user_data()`, the auxiliary data
  calls and every `sqlite3_result_*()` work. A function cannot run SQL on
  the connection that calls it.
- Fixed: an error from a window aggregate's `finish` after an OVER clause
  failed the statement. SQLite does not look at it there, and neither does
  hipp now.

### RIGHT and FULL joins use indexes and SQLite's join order

- The tables of a RIGHT or FULL join are searched through their indexes
  and put in SQLite's order. Before, each was read whole, in FROM order.
- The rows of the right side that matched nothing are read through the
  WHERE clause's own index, as SQLite reads them.
- A WHERE term that rejects a join's NULL rows turns RIGHT into an inner
  join, and FULL into a LEFT, RIGHT or inner one.
- A FROM subquery or view beside a RIGHT or FULL join is merged into the
  query where SQLite merges it.
- Several plans of other joins now match SQLite too: joins on a column the
  WHERE fixes to a constant, Bloom filters on rowid lookups, joins of
  WITHOUT ROWID tables, and the order of equal rows under ORDER BY ...
  DESC. In `xl` (`planner`).

### Single tables use more of their indexes

- A search on a WITHOUT ROWID table's secondary index continues through
  the PRIMARY KEY columns the index ends with.
- `a = 1 AND b = a` searches an index on `b`, in SELECT, UPDATE and
  DELETE. Before, the table was read whole.
- A DISTINCT over rows a UNIQUE key already tells apart builds no
  temporary b-tree. A UNIQUE key matched by `IS` counts as one row.
- EXPLAIN QUERY PLAN says COVERING for an UPDATE or DELETE on a WITHOUT
  ROWID table where SQLite does, and shows a WHERE subquery after a RIGHT
  JOIN's loop. In `xl` (`planner`).
- `PRAGMA index_list` and the planner list a table's `ON CONFLICT
  REPLACE` indexes last, as SQLite does. In `full`, `max` and `xl`.

### Fixed: files SQLite called malformed

- A WITHOUT ROWID table with a single INTEGER PRIMARY KEY column and
  UNIQUE constraints got other index names in `sqlite_schema` than SQLite
  gives them when the key was written before a constraint, and SQLite then
  refused the file ("database disk image is malformed"). New tables get
  SQLite's names. hipp still reads the files written before; to make one
  readable by SQLite, `.dump` it with hipp and load the dump into a new
  file. In every build with `without_rowid`.

### Subqueries are planned as SQLite plans them (issue #60, last part)

- A UNION ALL subquery, view or CTE in FROM is flattened into the query
  that reads it: the reader runs once per arm, each arm with its own index
  and join order, and rows without an ORDER BY come in SQLite's order.
- A compound whose ORDER BY names its columns, or carries a COLLATE, is
  merged as SQLite merges it, and returns rows of equal keys in SQLite's
  order.
- A materialized subquery is read backwards when that serves the reader's
  ORDER BY or GROUP BY, and an automatic index can be built on it.
- A join inside a correlated subquery is planned for the number of times
  the enclosing query runs it.
- A WHERE term on a column another term fixes to a constant, and an inner
  join's ON terms, are pushed into the subquery; into a window query, on
  its PARTITION BY columns.
- A sort after an ordered prefix sorts only the remaining terms in joins
  and window queries.
- EXPLAIN QUERY PLAN matches SQLite in each case, nested compounds and
  several windows included. In `xl` (`planner`).

### SQLite's C interface (issue #67, ADR 0013)

- New crate `hipp-capi`: a shared and a static `libsqlite3` whose
  `sqlite3_*` functions run on hipp, with SQLite 3.54.1's own header.
  Connections, statements, bound values, columns in UTF-8 and UTF-16,
  `sqlite3_exec()`, `sqlite3_get_table()`, URIs, read-only files, tracing,
  progress and interrupts, busy handlers, `sqlite3_serialize()` /
  `sqlite3_deserialize()`, checkpoints, `sqlite3_mprintf()` and the rest of
  the interface that the engine can serve. This supersedes decision D3
  ("no C ABI, ever").
- What the engine lacks returns an error: online
  backup, incremental blob I/O, virtual tables in C, extensions and
  authorizers. The four commit, rollback, update and WAL hooks cannot return
  one, so they are not exported.
- `cargo xtask capi` compiles C programs against the pinned SQLite and
  against hipp and requires the same output (a new CI job);
  `cargo xtask capi --install PREFIX` installs the library.
- For Rust callers: `FileStorage::open_read_only()`, `Storage::read_only()`,
  `Statement::connection()` and `Connection::set_last_insert_rowid()`.
- A `PRAGMA` that sets a value has no result columns, as in SQLite
  (`column_count()` was 1).

### Application-defined SQL functions (issue #67, ADR 0010)

- New leaf feature `functions` (in `xl`, the default profile). An application
  defines its own SQL functions in Rust:
  `Connection::create_scalar_function`, `create_aggregate_function`,
  `create_window_function` and `remove_function`, with the traits
  `Aggregate` and `WindowAggregate`, `Context`, `FunctionFlags` and
  `FunctionError`. Lookup by argument count, replacing built-in functions,
  the DETERMINISTIC / DIRECTONLY / INNOCUOUS rules, JSON subtypes, error
  codes and messages, and `PRAGMA function_list` follow SQLite.
- `x REGEXP p` and `x MATCH q` call `regexp(p, x)` and `match(q, x)`, and
  LIKE and GLOB call an application's `like()` and `glob()`.
- With `functions`: a quoted name may call a function (`"abs"(-1)`), and
  BETWEEN computes its left operand once.
- The messages for a non-deterministic function in an index now say "index
  expressions" or "partial index WHERE clauses" (every profile with
  `expr_index`); they said "generated columns".
- With the `vm` feature, an ORDER BY term that is a result column is no
  longer computed a second time, so `SELECT random() ... ORDER BY 1` is in
  order.
- New `ResultCode::from_raw`.

### Tables whose collation is not defined (issue #67)

- With `functions`, a table that names a collation the application has not
  defined can be read and written, as in SQLite. A statement fails with "no
  such collation sequence: name" only when it compares by that collation, or
  writes an index ordered by it. Queries do not use such an index.

### Application-defined collations (issue #67, ADR 0014)

- With `functions`: `Connection::create_collation` defines a collating
  sequence as a Rust closure over two UTF-8 strings, and
  `remove_collation` removes it. Columns, indexes, `COLLATE`, ORDER BY,
  GROUP BY, DISTINCT, compounds, `REINDEX name` and `PRAGMA collation_list`
  use it as SQLite does, in main, TEMP and attached databases.
- A file whose tables name an application's collation can now be read and
  written once the collation is defined. Without it, see the entry above.
- With `functions`, "no such collation sequence" names the collation where
  the statement does.

### Fixed: a subquery's constant column against a UNION ALL column

- `xl`: `(SELECT 1 x FROM b) s2 ON s2.x <= s1.x`, where `s1` is a UNION ALL
  of an INTEGER and a TEXT column, returned rows SQLite does not: the TEXT
  arm compared its '0' with the number 1. The constant is now compared in
  each arm, as SQLite does. The same goes for `x BETWEEN y AND z` over a
  LEFT JOIN whose columns are `y` and `z`, and for a merged expression
  (`z + 0`) that a term compares with a constant.

### Fixed: a subquery column a WHERE term fixes to a constant (issue #112)

- With `s.n = 2` in the WHERE clause (or an inner join's ON), SQLite reads
  the constant in place of a subquery's computed column `n` in the other
  terms. Over a REAL 2.0, `SELECT * FROM (SELECT min(r) n FROM t) s, w
  WHERE s.n = w.f AND s.n = 2` with `f TEXT` now returns the row holding
  '2', as SQLite does, not the one holding '2.0'. UPDATE ... FROM too.

### Fixed: EXISTS over a UNION ALL subquery (issue #111)

- `xl`: a term inside `EXISTS (SELECT 1 FROM t WHERE ...)` that reads only
  a FROM subquery's columns compares them with the type affinity of each
  UNION ALL arm, as in SQLite, and an arm's index can serve it.

### Fixed: wrong rows from the collation of a subquery column (issue #108)

- `xl` (the profile that merges subqueries into their reader): a computed
  column of a FROM subquery or view keeps its BINARY collation when the
  subquery is merged. `SELECT s.m FROM (SELECT x||'' m FROM t) s, w WHERE
  s.m = w.k` with a NOCASE `k` also returned rows equal only under NOCASE.
- A WHERE term pushed down into a subquery compares with its columns'
  own collations: `SELECT * FROM (SELECT DISTINCT x a, y||'' b FROM t)
  WHERE a = b` with a NOCASE `x` lost rows.
- A subquery with a `COLLATE` result column, and a UNION ALL subquery whose
  arms have different collations, are now merged as in SQLite, so their
  query plans match too.

### Fixed: wrong rows comparing a computed subquery column (issue #89)

- A computed column of a FROM subquery, view or CTE (`count(*)`, `a + 0`,
  a literal) compared with a TEXT column is now a TEXT comparison, as in
  SQLite: `SELECT * FROM (SELECT count(*) n FROM t) s, w WHERE s.n = w.f`
  with `f TEXT` returned no rows. It covers every comparison operator,
  BETWEEN, IN, CASE, `IN (SELECT ...)`, EXISTS and correlated terms, and
  index lookups, in every profile with subqueries in FROM.
- A CAST (or unary plus) column of a subquery on the right of a LEFT JOIN
  keeps its type affinity and collation when the subquery is merged into
  the join: `... LEFT JOIN (SELECT CAST(x AS INTEGER) n FROM t) s ON s.n =
  w.g` missed matches.
- `json_each` / `json_tree` columns compare as the BINARY table columns
  they are, typeless but for the hidden `json` and `root` (NUMERIC): the number 2 no longer
  equals a TEXT column's `'2'`, nor `'a'` a NOCASE column's `'A'` in
  `j.value = t.c`.

### Several connections and processes on one database (issue #67)

- New leaf feature `locking` (in `xl`, the default profile): any number of
  connections may use one database file at once, in one process or many,
  SQLite's own among them. hipp takes SQLite's locks at SQLite's bytes:
  readers beside one writer in rollback mode, snapshots beside a writer in
  WAL mode through the shared `-shm` file, and hot journals and logs recovered
  by whoever comes next. A second connection used to be refused in WAL mode
  and went unnoticed in rollback mode, where two writers could corrupt the
  file.
- `Connection::set_busy_timeout` and `Connection::set_busy_handler`.
  `PRAGMA busy_timeout` now waits. A lock held elsewhere fails with
  `Error::DatabaseBusy`. A write from an outdated WAL snapshot fails with
  `Error::BusySnapshot` (`ResultCode::BUSY_SNAPSHOT`, 517), as waiting
  cannot help it.
- A connection opened while another has the file to itself can run
  `PRAGMA busy_timeout`, the other settings that need no schema, and `BEGIN`.
- The shell's `.timeout MS` waits for locks. It used to do nothing.
- On Unix, a connection's locks go the moment it closes. They could outlive
  it briefly while the program was starting another process, so the next
  open or close saw the file as busy.
- `ATTACH` of a file that is already attached, or of the main file, works.
- `PRAGMA data_version` counts other connections' commits.
  `PRAGMA wal_checkpoint` reports busy, and without a schema name covers
  the attached databases too. `locking_mode = EXCLUSIVE` keeps
  others out.
- For your own storage: `Storage::locks`, `Storage::busy_wait`,
  `SidecarFile::locks`, `FileLocks`. The defaults keep one connection per
  file. `MemStorage::connect` gives one in-memory file several connections.
- With `locking`, a new `FileStorage` database stays an empty file until its
  first commit, as with SQLite. It used to get its first page when opened.
- **On Windows**, a rollback journal deleted while another connection had it
  open could stay and undo the commit. It is now emptied first.

### Performance: table interior pages are written without a per-cell allocation

- Rewriting a table B-tree interior page (on every leaf split) used to
  allocate a vector for each divider cell twice, once to measure the page
  and once to write it. It now measures varints arithmetically and writes
  cells straight into the page image. With rows larger than a page, so
  leaves split every few rows, `examples/bolt_overflow` (new) runs 6.4% to
  12.8% fewer instructions at 500 to 2,000 rows and makes 59% fewer
  allocations. File bytes are unchanged.

### Foreign key errors of trigger programs come at prepare

- "foreign key mismatch" and "no such table" for a key that a trigger's
  program would use now fail the firing statement when it is prepared, as
  in SQLite, even when no row would fire the trigger. Before, an `INSERT`
  in a program, the actions of an upsert's `DO UPDATE`, and what a program
  inherits from `OR IGNORE` / `OR REPLACE` were only noticed when it ran.
- The reverse too: an `UPDATE` that changes no key ignores an unusable key
  of the table on itself, and `ON CONFLICT DO UPDATE` on a table without a
  UNIQUE index checks no key or trigger, because it can never run.

### Double-quoted text

- A double-quoted name that matches no column is text, as in SQLite's
  default build (`WHERE city = "Oslo"`), in queries, DML, CHECK, DEFAULT,
  generated columns, indexes, views and triggers (every profile with
  `sql`: full and up). It was an "unknown column" error. **A misspelled
  `"name"` is therefore no error any more.** `[name]`, `` `name` `` and
  `t."name"` still are.
- `ALTER TABLE` RENAME COLUMN and DROP COLUMN rewrite such texts with
  single quotes throughout the schema, as SQLite does.
- A function's name may be quoted: `"abs"(-1)`.
- `ADD COLUMN c DEFAULT 0x10000000000000000` (a hex literal of more than
  64 bits) works with `alter_constraints`; existing rows read its text.
- Fix: a subquery's column written `x COLLATE nocase` keeps its name `x`.
- Fix: a view whose text names an unknown column is refused inside a
  correlated subquery too, where it could read the outer query's column.
- **Fix, a row lost without an error:** with `a NOT NULL ON CONFLICT
  REPLACE` (no DEFAULT) before `b NOT NULL ON CONFLICT IGNORE`, a row with
  NULL in both was skipped. It is now an error naming `a`, as in SQLite.

### ALTER TABLE adds and drops NOT NULL and CHECK constraints

- New leaf feature `alter_constraints` (in `xl`, the default profile):
  `ALTER [COLUMN] c SET NOT NULL`, `ALTER [COLUMN] c DROP NOT NULL`,
  `ADD [CONSTRAINT n] CHECK (...)` and `DROP CONSTRAINT n`, as in SQLite
  3.54. They were syntax errors, and still are without the feature. New
  `SchemaKind`s: `ConstraintFailed`, `UnknownConstraint`,
  `DuplicateConstraint`, `CannotDropConstraint`.
- Fix, in every profile: a comment after a column's type is no longer part
  of the type. The key of `CREATE TABLE t(id INTEGER /* key */ PRIMARY
  KEY)` was not taken for the rowid, so it read as NULL, also in files that
  SQLite wrote. Such a comment could also change a column's affinity
  (`BLOB /* CHAR */`), and showed in `PRAGMA table_info`. If an older hipp
  created such a table, SQLite calls the file malformed, and hipp now
  refuses it too: dump it with the older version and load the dump.

### Joins: a constant-false ON before a RIGHT / FULL JOIN keeps its rows

- `SELECT * FROM a JOIN b ON 0 RIGHT JOIN c ON 1` returned no rows; it now
  returns every row of `c` padded with NULLs, as SQLite does. The same held
  for any inner join whose ON clause was false without reading a column
  (`ON NULL`, `ON 1=2`), before or after a RIGHT or FULL JOIN. Every profile
  had it.

### TEMP triggers across databases (issues #96, #97, #98)

- TEMP triggers (leaf `temp_triggers`, in `xl`) now work wherever SQLite
  allows them: on attached tables, on views of any database (`INSTEAD
  OF`), and on TEMP tables whose bodies read or write main and attached
  tables. A failing statement is undone in every database it wrote.
- `ALTER TABLE` RENAME TO, RENAME COLUMN, DROP COLUMN and ADD COLUMN now
  run on a table that TEMP triggers or TEMP views name, in any database,
  and rewrite their text and `tbl_name` as SQLite does. They fail where
  SQLite fails. ALTER of a main table that a TEMP view reads was refused.
- `NEW.x` / `OLD.x` values are bound as values, so text that holds a NUL
  byte or invalid UTF-8 works, and an explicit `COLLATE` on them behaves as
  in SQLite. Several TEMP triggers fire in SQLite's order, and errors in
  their bodies are found when the statement is prepared, at any depth and
  through foreign key actions.
- A `RETURNING` clause is computed after the TEMP triggers of the table, and
  a subquery in the firing statement sees what a trigger just wrote to
  another database.
- Fixes in every build with triggers: `changes()` is 0 after a statement
  that failed at the trigger depth limit inside a transaction, and such a
  statement keeps or undoes its rows as SQLite does when it names the
  table as `main.t`, calls `max(x)` or sets an INTEGER PRIMARY KEY.
- Fixes with ATTACH and TEMP: a TEMP view that reads `aux.t` works when TEMP
  has a table `t` too, a main query may read attached tables beside such a
  view, and a TEMP write that fails on a deferred foreign key returns its
  `RETURNING` rows first.

### GROUP BY and ORDER BY over `A UNION B UNION ALL C` in FROM

- A FROM subquery, view or CTE whose UNION, INTERSECT or EXCEPT is followed
  by a UNION ALL was taken to be sorted. `GROUP BY` over it returned the same
  group twice, and `ORDER BY` returned rows out of order (and the wrong ones
  under a LIMIT). It is sorted now, as in SQLite.
- In such a compound, a SELECT after the last UNION, INTERSECT or EXCEPT
  keeps the ORDER BY of its own FROM subquery, as in SQLite.

### TEMP triggers on main tables (issue #57, first part)

- New leaf feature `temp_triggers` (in `xl`, the default profile; it does
  not fit `max`'s 1 MiB budget, so `max` keeps refusing): `CREATE TEMP
  TRIGGER ... ON t` (or `ON main.t`) on a main table now runs, as SQLite
  does: it fires before main's own triggers, in creation order,
  and its body may write main, TEMP and attached tables (qualified write
  targets are allowed in TEMP triggers only, as in SQLite). A failing
  statement, RAISE(ABORT) or a constraint error is undone in every database
  the statement wrote; RAISE(FAIL) / OR FAIL keep the rows written so far in
  each; an autocommit statement that writes several files commits them
  through one super-journal. `DROP TABLE main.t` drops its TEMP triggers.
- `CREATE TEMP TRIGGER ... ON aux.t` is no longer taken for a TEMP table
  named `t` (every profile).

### Performance: index entries go into their leaf in place (issue #9)

- An index entry whose cell fits its leaf is now inserted the way SQLite's
  `insertCell` does it. The cell takes a freeblock or the top of the free
  gap (the page is defragmented first when neither is big enough, with
  SQLite's two-freeblock fast path), and the pointer array shifts by one
  slot. Before, every such insert checked every cell on the page and then
  rewrote the whole leaf in key order. The free space is now computed from
  the header and freeblock chain as SQLite computes it, and the descent
  reads only the cells its binary search visits.
- The leaves of an index that has not split are now byte-identical to the
  ones SQLite writes for the same statements (they were not before for
  keys inserted out of order, after deletes, or on a defragment). Leaves
  that a balance wrote still differ, as before.
- `examples/bolt_workload` runs 17.9% / 19.6% / 19.5% fewer instructions
  at n=500 / 1000 / 2000; `index_insert_core` runs 61% fewer
  (`docs/perf-baselines.md`). Size: full +672 B, max +592 B, xl +720 B,
  tiny unchanged.

### CI runs on `cargo xtask` (ADR 0009)

- Every CI job is now one `cargo xtask <task>` call, scripted in Rust with
  the `smop` crate (`xtask/`), so a job runs the same locally:
  `cargo xtask fmt | clippy | features | test [--vm] | examples | no-std |
  size | miri | coverage | oracle | bench smoke|full|report | flip-probe`,
  and `cargo xtask ci [--quick]` for all gates in order. The workflows only
  install the toolchain, restore caches and call a task.
- Removed `ci/local-gates.sh`, `ci/run-examples.sh`, `ci/build-oracle.sh`,
  `ci/coverage.sh`, `ci/flip_probe.sh`, `ci/size_gate.py` and
  `bench/report.py`; their tasks replace them (ADR 0009 maps each). No task
  needs Python. `ci/size-ratchet.toml` and `ci/feature-sets.txt` are
  unchanged.
- The tasks have unit tests (the ELF reader, ratchet verdicts, the
  checked-in ratchet and feature-set files, the criterion and coverage
  parsers), run by `cargo test --workspace`. The `hipp` crate is unchanged
  and keeps zero dependencies.

### FROM subqueries join in SQLite's order (issue #60, second part)

- A FROM subquery that is not flattened (an aggregate, a GROUP BY, a
  LIMIT, a DISTINCT, a UNION / INTERSECT / EXCEPT) now joins where
  SQLite puts it: the join planner places it among the tables by
  SQLite's row estimate for it (`nSelectRow`), with an automatic index
  and a Bloom filter where SQLite uses them. A join without ORDER BY
  returns its rows in SQLite's order (`SELECT p.name, top.n FROM product
  p, (SELECT product, sum(qty) n FROM orders GROUP BY product ORDER BY n
  DESC LIMIT 3) top WHERE p.id = top.product` gives the top three in
  the subquery's order, as SQLite; hipp scanned `product` first). A
  subquery read in full delivers the reader's ORDER BY when its own
  ORDER BY repeats it, so the join needs no sorter. EXPLAIN QUERY PLAN
  matches. In `xl` (`planner`). Size: max +128 B, xl +1.1 KB.
- EXPLAIN QUERY PLAN fix: an index read after a FROM subquery is
  `COVERING` when it covers the statement (hipp counted the subquery's
  own columns as the reader's).

### VALUES in FROM joins in SQLite's order (issue #60, first part)

- A multi-row `(VALUES ...)` in FROM now joins as SQLite joins it: the
  join planner places it among the tables by cost, with an automatic
  index and a Bloom filter where SQLite uses them, so a join without
  ORDER BY returns its rows in SQLite's order (`SELECT * FROM t, (VALUES
  (2),(1),(3)) v WHERE t.a = v.column1` gives 2, 1, 3, as SQLite; hipp
  gave 1, 2, 3). EXPLAIN QUERY PLAN shows SQLite's `SCAN 3-ROW VALUES
  CLAUSE` loop with no `CO-ROUTINE` line, and `SEARCH 2-ROW VALUES CLAUSE
  USING AUTOMATIC COVERING INDEX (column1=?)`. A VALUES that SQLite
  keeps as a subquery (`SCAN n CONSTANT ROWS`, after a WITH or a CAST
  in the first row), a FROM-less select, and a UNION ALL of these join
  in SQLite's order too. In `xl` (`planner`). Size: max +176 B, xl
  +1.9 KB.
- EXPLAIN QUERY PLAN fixes found on the way: a FROM subquery after a
  CROSS JOIN is `MATERIALIZE`, not `CO-ROUTINE`; a LEFT JOIN that
  changes nothing is left out when the one after it is (SQLite omits
  them innermost first); and a DISTINCT whose ORDER BY repeats its
  result list omits none. Rows are unchanged by these.

### Shell: more output modes, `.eqp`, `.version` (issue #65)

- `hipp` (the shell) renders the modes it used to refuse: `.mode html`,
  `tcl`, `c`, `jatom`, `jobject`, `qbox`, `psql`, `count` and `off`, as
  the `sqlite3` shell writes them; `-html` and `-psql` set them from the
  command line.
- When a statement fails partway, the shell writes what SQLite's shell
  writes first: the rows before the error (a box or table of them), the
  json mode's closing bracket, the count.
- `.eqp on|off` shows each statement's query plan before it runs, and
  `.version` prints the version lines.

### Benchmarks against SQLite

- New `bench/` crate (its own workspace, so the core stays
  dependency-free): criterion benchmarks running identical workloads
  (scans, sorts, index ranges, aggregates, joins, subqueries, point
  lookups, bulk inserts, CREATE INDEX, updates, deletes, file I/O) on
  hipp and on SQLite 3.54.1 through rusqlite's bundled build, with tests
  that both engines agree on every answer. `bench/report.py` prints a
  comparison table; results and how to run are in `docs/benchmarks.md`.
  A `Bench` workflow runs each benchmark once on pull requests and the
  full set on manual dispatch. Measurement only: no engine change.

### Compound merges stop at the LIMIT (issue #58)

- Fix (wrong answer: hipp failed where SQLite answers): a compound
  SELECT with an ORDER BY, or a UNION / INTERSECT / EXCEPT, under a
  LIMIT is now merged as SQLite merges it, pulling each side only as far
  as the merge needs, so a row past the LIMIT is never computed (`SELECT
  b, X FROM t UNION SELECT 9, 9 ORDER BY 1 LIMIT 1` over an index on `b`
  answers although `X` fails on a later row). A failing row ends the
  statement after the rows before it, as in SQLite.
- EXPLAIN QUERY PLAN shows SQLite's balanced merge for a chain of more
  than three cores joined by one UNION or UNION ALL.
- Size: tiny unchanged, full +6.2 KB, max +6.3 KB, xl +6.5 KB.

### One-row lookups and COVERING on expression indexes (issue #44)

- A query on one table whose rowid, or every key of a UNIQUE index, is
  fixed by `=` now takes SQLite's one-row shortcut (`whereShortCut`):
  EXPLAIN QUERY PLAN shows the loop SQLite uses, and over an index on
  an expression it is `USING INDEX`, not `USING COVERING INDEX`
  (`SELECT id FROM users WHERE lower(email) = ?`). `lower(email) = ?
  AND id = 1` is a rowid lookup, as in SQLite. In `xl` (`planner`).
  Rows are unchanged. Size: xl +928 B.

### Error messages name the object (issue #54)

- New `Connection::error_message()` (and `Statement::error_message()`),
  SQLite's `sqlite3_errmsg()`: the full message of the error the last
  `prepare` or `step` returned, with the object it names (`no such table:
  t`, `no such column: t.b`, `UNIQUE constraint failed: t.a, t.b`, `NOT
  NULL constraint failed: t.a`, `CHECK constraint failed: a>0`, `table t
  already exists`, `wrong number of arguments to function abs()`), or `not
  an error` after a call that succeeded. `full` and up. `hipp::Error`
  itself is unchanged and still carries no strings.
- New `Connection::error_offset()`, SQLite's `sqlite3_error_offset()`:
  the byte offset of a parse error's token, or of the function or column
  name `prepare` could not resolve (`no such function`, `no such column`,
  `ambiguous column name`, `wrong number of arguments to function`).
- The CLI prints these messages, as `sqlite3` does, with the
  `^--- error here` context lines under a misnamed function or column.
- Fix (every profile): `CREATE TABLE x(a, a)` now fails with `duplicate
  column name: a`. hipp created the table, which SQLite then refuses to
  load.
- Size: tiny +176 B (the fix), full +5.2 KB, max +5.3 KB, xl +5.5 KB.

### LIKE / GLOB prefix optimisation (issue #59)

- `x LIKE 'abc%'` on a NOCASE index, and `x GLOB 'abc*'` on a BINARY
  one, are now index range searches, as in SQLite: EXPLAIN QUERY PLAN
  shows `SEARCH t USING INDEX i (x>? AND x<?)`, and rows without an
  ORDER BY come in the index's order (TEXT values, then BLOBs), as
  SQLite returns them. It follows SQLite's rules: the pattern must be a
  literal with a fixed prefix (ESCAPE allowed), and a column that is not
  TEXT refuses a prefix that reads as a number. In `max` and `xl`
  (`expr_index`). Size: tiny and full unchanged, max +3,800 B, xl
  +5,392 B.

### File bytes: change counter and schema order (issue #66)

- Fix (ungated): a new file's first commit writes file change counter
  1, as SQLite does (hipp wrote 2, so bytes 24-27 and 92-95 differed
  from SQLite's file for ever after).
- Fix (ungated): a whole-database `ANALYZE` writes its `sqlite_stat1`
  rows in SQLite's order, and `PRAGMA table_list`, `integrity_check`,
  `foreign_key_check` and `optimize` list tables in SQLite's order, for
  any number of tables. hipp now replays SQLite's schema hash table; it
  used newest first, which matches only up to four tables.

### Reserved keywords are never names (issue #71)

- Fix (ungated): a reserved keyword where a name goes is a syntax error
  at that word, as on SQLite. `SELECT FROM t` is
  `near "FROM": syntax error`; it used to fail later with
  `no such column`, and `SELECT t.from FROM t` read a column named
  `from`. This covers result columns, qualifiers (`t.from`, `from.*`),
  INSERT and UPDATE column lists, `USING (...)`, CTE names and their
  columns, and table names. SQLite's fallback keywords (`key`,
  `replace`, `abort`, ...), the join keywords and `indexed` stay names,
  and quoting makes any word a name. A bare `cast` or `raise` fails at
  the token after it, as on SQLite.

### Pragmas and journal modes (issue #55)

- `PRAGMA journal_mode` takes `MEMORY`, `TRUNCATE` and `PERSIST`, and `PRAGMA locking_mode` takes `EXCLUSIVE`, with
  SQLite's files and rollback rules. Both come with the new
  `journal_modes` leaf (in `max` and `xl`). PERSIST keeps the journal
  with a zeroed header, and a later transaction marks the end of its
  records, so a crash never replays a stale tail. `OFF` is read as a
  query that answers the current mode, as in the pin's shell, which
  runs in defensive mode. An in-memory database takes MEMORY only.
- New pragmas under `sql` (full and up):
  - `query_only` refuses writes (`SchemaKind::ReadOnlyDatabase`,
    `SQLITE_READONLY`, "attempt to write a readonly database").
  - `max_page_count` caps the file (`SchemaKind::DatabaseFull`).
  - `secure_delete` zeroes freed pages.
  - `data_version`.
  - `analysis_limit` makes `ANALYZE` sample, as SQLite does.
  - `optimize` follows SQLite 3.46+'s rules.
- `cache_size`, `temp_store`, `mmap_size` and `cell_size_check` are
  stored and read back as SQLite's. They change nothing else in hipp
  (the profile pages say so). `cache_size` now reads `-2000`. Changing
  `temp_store` drops the TEMP database, and inside a transaction it is
  `SchemaKind::TempStoreInTransaction`, as on SQLite.
- `function_list`, `module_list`, `pragma_list` and `compile_options`
  describe the build. They come with the new `pragma_lists` leaf (in
  `max` and `xl`).
- Fix (ungated): `ANALYZE` on a table whose indexes are all partial
  now writes the table's row count. An empty partial index now gets
  its `sqlite_stat1` row, as on SQLite.
- Size: tiny unchanged, full +5,788 B, max +17,368 B, xl +13,784 B.

### SQL: chained upsert and the last missing scalar functions

- An INSERT takes several `ON CONFLICT` clauses, as in SQLite 3.35+
  (#45). Only the last may omit its target (an `ON` after an
  untargeted clause is a parse error, as on the pin). The conflicts are
  checked in SQLite's order (the indexes the targeted clauses name, in
  clause order, then the rest; the rowid first, unless the first clause
  targets an index, then after the clause before the rowid's) and the
  first one decides: the first clause that names its constraint, else
  the untargeted last clause, else the statement's conflict action. A
  repeated target never fires. EXPLAIN QUERY PLAN shows each DO UPDATE
  once per conflict check it is coded for, in the pin's code order;
  this also fixes a single untargeted `DO UPDATE`, which was shown once
  where the pin shows it per check.
- New functions (#56): `unistr(X)` (the pin's `\XXXX`, `\uXXXX`,
  `\+XXXXXX`, `\UXXXXXXXX` and `\\` escapes, "invalid Unicode
  escape" otherwise: `SchemaKind::UnicodeEscape`), `unistr_quote(X)`,
  `sqlite_source_id()` (the pinned release's id, beside
  `sqlite_version()`'s `3.54.1`), and `sqlite_compileoption_used(X)` /
  `sqlite_compileoption_get(N)` over the options hipp's own build
  claims (`THREADSAFE=0`, `ENABLE_PERCENTILE`, and per Cargo feature
  `ENABLE_*` / `OMIT_*`). `sqlite_offset()` stays unknown, as on the
  pin, whose build leaves it out.
- Size: full +3,744 B, max +4,744 B, xl +5,064 B, tiny unchanged
  (`STATUS.md`, upsert_chain).

### SQLite result codes and error messages

- Every `hipp::Error` now says what SQLite 3.54.1 reports for the same
  failure. `Error::result_code()` returns the extended result code as a
  new `hipp::ResultCode` (`.get()` 2067, `.primary()` 19, `.name()`
  `SQLITE_CONSTRAINT_UNIQUE`, `.description()`). `Error::message()` and
  the new `Display` impl give SQLite's `sqlite3_errmsg()` text (`no such
  table`, `UNIQUE constraint failed`, `integer overflow`).
  `Error::message_in(sql)` renders a parse error exactly as SQLite does
  (`near ";": syntax error`, `unrecognized token: "'abc"`, `incomplete
  input`), and `Error::error_offset(sql)` is SQLite's
  `sqlite3_error_offset()`. `Error` implements `core::error::Error`.
  `ParseKind` is re-exported at the crate root. hipp's errors still carry
  no strings, so where SQLite's message names an object (`no such table:
  t`) hipp's leaves the name out. The text is linked only into programs
  that print it: no profile grows.
- The CLI prints an SQL error as `sqlite3` does: `Parse error` (at
  prepare) or `Error` (while stepping), where the SQL came from (`in 2nd
  command line argument`, `near line 3`, `near line 3 of f.sql`), the
  message, for a prepare error the primary result code above 1, and a
  parse error's `^--- error here` context lines. It printed hipp's debug text before (`Error:
  Schema { kind: UnknownTable }`). A trigger's `RAISE()` prints its
  message. Opening a file that cannot be opened prints the pin's
  `unable to open database "x": unable to open database file`.
- A nested `BEGIN` now prepares and fails when stepped, as in SQLite
  (the CLI reports it as `Error near line N:`). It failed at prepare
  before. Size: tiny -20 B, full -40 B, max -40 B, xl -8 B.
- `hipp-runtimes`' `try_rows` / `rows` errors are the message text
  (`no such table`), not the debug text.

### API: result column names and declared types

- `Statement::column_name(i)` and `Statement::column_decltype(i)` (feature
  `sql`, so `full` and up) are SQLite's `sqlite3_column_name` and
  `sqlite3_column_decltype`, as 3.54.1 gives them: an `AS` alias, else a
  column reference's column as its table, view, subquery or CTE names it
  (`rowid` or the INTEGER PRIMARY KEY's name for a rowid), else the
  expression's text as written; `column1`, ... for VALUES; a PRAGMA's
  columns; RETURNING over its table. The declared type follows a column
  reference through views, subqueries and CTEs (a compound's rightmost
  core, as on the pin) and is `None` for any other expression. Both
  return `Option<&[u8]>` and are worked out on the first call, so a
  statement that never asks pays nothing (#53).
- The `hipp` shell's `.headers on` and its json, line and insert modes
  take their names from the library. Its own copy of the naming rules
  (`hipp-cli/src/names.rs`) is gone; the shell's headers are unchanged
  on every probed query.

### Performance: no expansion pass for plain statements

- A SELECT or INSERT with no view, CTE, subquery, compound or window
  clause, reading only tables of main, skips the view and CTE expansion
  pass (`expand_ast`), which used to clone the statement and walk it
  twice without changing it. A prepared statement with parameters is
  planned again on every execution, so this cost was paid on every
  `step` after a bind or reset. The answers are unchanged. On
  `examples/bolt_lookup` the change runs 12.6% / 12.2% / 12.2% fewer
  instructions at n=500 / 1000 / 2000, with 15.6% fewer allocations
  (`docs/perf-baselines.md`). Size: full +808 B, max +816 B,
  xl +832 B, tiny unchanged.

### Performance: one seek per rowid probe

- A join or lookup that probes a table by rowid equality (`ON t.id =
  u.t_id`, `WHERE id IN (...)` on an access path) reads each row with
  the seek that finds it. Before, `access_walk` seeked once to check
  that the row exists and `access_rows` seeked again to read it. The
  answers are unchanged. The join statements of the new
  `examples/bolt_lookup` profiling workload run 19.8% fewer
  instructions, and the whole workload runs 2.9% fewer at n=2000
  (`docs/perf-baselines.md`). Size: max +224 B, xl +256 B, tiny and
  full unchanged.

### Performance: cheaper index leaf inserts

- An index insert whose cell fits its leaf rebuilds the leaf image by
  copying runs of cells that already sit back to back as one copy, and
  zeroes only the free gap instead of the whole page
  (`btree::write_index_leaf_inserted`). The page bytes are unchanged.
  On `examples/bolt_workload` the change runs 6.1% / 6.6% / 6.5% fewer
  instructions at n=500 / 1000 / 2000 (`docs/perf-baselines.md`).
  Size: full +280 B, max +224 B, xl +224 B, tiny unchanged.

### Performance: fewer row copies on the read path

- Index entries, table rows read through an index, and the join's scan
  rows are decoded straight into their owned value list, instead of
  being decoded into a borrowed list and then copied
  (`record::decode_record_each`). Rows read through an index have the
  rowid alias and REAL forcing applied in place (`rules::eval_vals`),
  without a second copy of the row. Answers are unchanged. On
  `examples/bolt_workload` at n=2000 the change makes 11.4% fewer
  heap allocations and runs 2.4% fewer instructions
  (`docs/perf-baselines.md`). Size: full +680 B, max +696 B, xl +584 B,
  tiny unchanged.

### Examples: tokio, smol and embassy

- New workspace crate `runtimes/` (`hipp-runtimes`, unpublished) with
  three examples. It is a crate of its own so the core keeps zero
  dependencies, dev-dependencies included.
  - `tokio.rs`: `TokioFile`, a `Storage` over `tokio::fs`. Tasks share a
    connection on a `LocalSet`, and a database thread serves a
    multi-threaded runtime through a `Send + Clone` handle.
  - `smol.rs`: `UnblockFile`, a `Storage` over `std::fs` on smol's
    blocking pool. Tasks share a connection on a `LocalExecutor`.
  - `embassy.rs`: a simulated DMA flash `Storage`, with sensor and
    database tasks on embassy's executor (std platform).
- `ci/run-examples.sh` runs them (profile `runtimes`, part of the CI
  `examples` job). `ci/coverage.sh` leaves the crate out of the core's
  coverage figure.
- `docs/GUIDE.md` §9 now has a per-runtime table, `runtimes/README.md` is
  new, and the README and `examples/README.md` link to them.

### Documentation: a real README, a usage guide, and tested per-profile examples

- `README.md` rewritten as a front page: what hipp is, a quick start, the
  profile table, limits, and a documentation map. The per-version
  "What vX does" notes moved verbatim to `docs/HISTORY.md`.
- New `docs/GUIDE.md`: the library from start to finish (storage,
  statements, parameters, transactions and crash safety, errors,
  configuration and memory, async and cancellation, implementing `Storage`,
  embedded targets, clocks / VACUUM INTO / ATTACH hooks, introspection,
  interoperability, recipes).
- New `docs/profiles/` (`tiny`, `full`, `max`, `xl`): every capability of
  each profile with SQL and its exact output, plus a capability matrix.
- New self-checking examples `examples/{tiny,full,max,xl}.rs`, plus
  `custom_storage.rs` (a power-loss `Storage` cutting a commit at every
  point) and `file_db.rs` (`FileStorage`). `examples/README.md` indexes them.
- CI: a new `examples` job (`ci/run-examples.sh`, also in
  `ci/local-gates.sh`) runs every example in its own profile and in every
  larger one, so the documented outputs are tested. Examples that need
  features declare `required-features`.
- New `docs/ARCHITECTURE.md` (module map and Mermaid layer diagram),
  `CONTRIBUTING.md`, `hipp-cli/README.md` and `CLAUDE.md`. Historical
  banners added to `docs/SPEC.md` and `docs/RISKS.md`. The crate-level
  rustdoc is a quick start (a doctest), and `cargo doc` is warning-free.
- Corrected: the README claimed the tiny profile filters on
  `WHERE col = literal`. Tiny filters only on the rowid (or its INTEGER
  PRIMARY KEY alias), and other columns need `full` (or `indexes` for an
  indexed column).

### Review fixes: ORDER BY / LIMIT answers and plan lines (wave 21, unit `order_eqp`)

- Regression fix (`planner`): a row-value IN whose field the reader's
  index or rowid serves is the pin's vector IN loop, which runs the
  subquery, its ORDER BY included, unless the loop's fields read an
  index unique over them; hipp read the subquery's index and answered
  where the pin fails.
- A row value naming the subquery table's rowid (or INTEGER PRIMARY
  KEY) matches the trailing rowid of its indexes: the index is read and
  the ORDER BY never runs, as on the pin.
- A window FROM subquery whose ORDER BY starts its window's sort has
  none on the pin (`sqlite3WindowRewrite`): its reader keeps its sorter
  (EXPLAIN QUERY PLAN showed none after a WHERE-fixed column).
- A DISTINCT ordered by its result columns is the pin's GROUP BY only
  with default NULLS placements: `ORDER BY b NULLS LAST, 2` now stops
  at the LIMIT's distinct rows and shows its sorter line.
- A DISTINCT repeat no longer computes its ORDER BY key (the pin drops
  it first): `SELECT DISTINCT b FROM t ORDER BY <failing expr>` answers
  when the failing row repeats an earlier one, in every executor path.
- Sizes: tiny 76,928 (Δ 0); full 496,508 (-184); max 1,001,212 (+8);
  xl 1,105,472 (+824). Ratchets set to the measured figures.

### Review fixes: reads across databases (wave 21, unit `stmt_txn`)

- A table-valued pragma function (or dbstat) in a statement naming an
  attached table is answered by the database the pin finds its object
  in: a query main answers runs on main; an attached / TEMP write that
  another database answers is refused (it read the attached file's
  table of the same name).
- `IN` lists, `IN (SELECT ...)` and ORs of `=` on the
  `pragma_integrity_check` / `pragma_quick_check` and generate_series
  arguments run one filter per distinct, sorted value, as the pin's IN
  loop (no rows / the list ignored before); EXPLAIN QUERY PLAN shows a
  table-valued function's argument subqueries.
- The check tables: `sqlite_master` found in every database and the
  temp schema's names only in temp, TEMP / attached views `ok`, the TEMP
  database opened by an unqualified check, EXISTS / scalar readers of a
  corrupt check answered before its error.
- hipp-cli names the columns of TEMP views the temp database cannot
  plan from their text (headers were `column1`, ...).
- Fix (`sql`): a view over `pragma_table_list` no longer recurses
  until the stack overflows.
- Sizes: tiny 76,928 (Δ 0); full 496,692 (+8); max 1,001,204 (+3,896);
  xl 1,104,648 (+3,856). Ratchets raised to the measured figures
  (owner approval pending).

### ORDER BY / LIMIT wrong answers and EXPLAIN QUERY PLAN differences (wave 21, unit `order_eqp`)

- DISTINCT under an ORDER BY an index delivers in part stops after the
  LIMIT's distinct rows, as the pin's sorter does; a DISTINCT whose
  ORDER BY repeats its result columns sorts every row (the pin's GROUP
  BY rewrite). `same_expr` compares CASE and LIKE.
- `x IN (SELECT col FROM tbl ORDER BY ...)` where the rowid or an
  index serves `col` no longer runs the subquery's ORDER BY (`planner`;
  an index loop's probes need a UNIQUE index, as on the pin).
- A signed `LIMIT +1` in a scalar / EXISTS subquery takes no
  UNION-with-LIMIT-1 shortcut. A scalar / EXISTS subquery is planned
  for its implicit LIMIT 1 or a bare written 1, any other LIMIT as
  none (the pin's `X <> 0`); an EXISTS is planned with no ORDER BY.
- A lone FROM subquery delivers ORDER BY columns its reader's WHERE
  fixes (`=`, `IS`, one-item `IN`, `IS NULL`), then its own order.
- EXPLAIN QUERY PLAN: the IN operator's `CREATE BLOOM FILTER` lines
  per compound arm, merge output and VALUES chain row, none under a
  sorter, before a DISTINCT's temp b-tree; a merged VALUES core's
  sorter; `SCAN 1 CONSTANT ROW` for a chain under a scalar / EXISTS.
- Sizes: tiny 76,928 (Δ 0); full 496,684 (+1,376); max 997,308 (+2,040); xl 1,100,792 (+2,104). Ratchets raised to the measured figures (no offsetting saving found); the tiny profile holds none of this code.

### Reads across databases: pragma_integrity_check, views in attached writes, WITHOUT ROWID seeks (wave 21, unit `stmt_txn`)

- `pragma_integrity_check` / `pragma_quick_check` as table-valued
  functions (leaf `attach` with `vtab`): the pin's eponymous pragma
  virtual tables, with its argument forms ("no such table: 2", the
  `schema` argument, "unknown database"), hidden columns `arg` and
  `schema`, `SCAN pragma_integrity_check VIRTUAL TABLE INDEX 0:`, and
  the corruption error after the check's rows. Statements reading one
  run on main whatever else they name.
- A write of an attached or TEMP table reading another database's view,
  or a TEMP view over other databases' tables, runs (it was refused):
  the views are written in as common table expressions, their table
  names bound to their own database.
- WITHOUT ROWID tables of attached databases and of the TEMP database
  are searched by their PRIMARY KEY and indexes from main's statements
  (they were read whole; a TEMP one was refused in a mixed statement).
- Fix (`planner`, every database): a WHERE over a subquery or view that
  reads a LIMITed one through another merged body filtered before the
  LIMIT, or merged an ORDER BY / aggregate over it; the flattener now
  checks the pin's restrictions (8), (9), (16) and (19) against the
  merged body.
- Sizes: tiny 76,928 (Δ 0); full 495,308 (-152); max 995,268 (+5,532);
  xl 1,098,688 (+5,444). Not built: the statement transaction spanning
  databases and TEMP triggers across databases (design in STATUS.md).

### The pin shell's dot-commands, output modes and `.dump` options (wave 20, unit `shell`)

- hipp-cli only (no library or size change): `.mode` list, csv,
  column, line, box, markdown, table, quote, json, tabs, insert and
  ascii, `.headers`, `.separator`, `.nullvalue`, `.width`, byte for
  byte as the pin's shell writes them (`render.rs`), with the column
  names its titles show (`names.rs`); `.help` (the pin's text for the
  commands hipp has), `.show`, `.print`, `.echo`, `.bail`, `.changes`,
  `.timer`, `.output`, `.once`, `.read`, `.limit`, `.indexes`,
  `.fullschema`; the pin's argument parsing, command prefixes, usage
  lines and caret errors (`shell.rs`).
- `.tables` (and `.indexes`) print the pin's sorted column grid
  (hipp printed one name per line) and take its LIKE pattern.
- `.dump --data-only`, `--nosys`, `--preserve-rowids`, `--newlines`
  (ignored, as by the pin), `unknown option` for any other.
- A new database file stays at 0 bytes until it is written, as the
  pin leaves it (`lazy.rs`: the shell's storage holds the pager's
  first page until a real write).
- `-version` prints the pin's layout with hipp's name in the source
  id's place: `3.54.1 2026-10-16 14:45:20 hipp-0.16.0 (64-bit)`.
- `.parameter` with an unknown subcommand prints its help, as the pin.
- Tests: `hipp-cli/tests/cli_v17_shell.rs`; `cli_diff.rs` and
  `cli_v04.rs` compare `.tables` with the pin's grid.
- Review fixes: `.schema --indent` (the pin's pretty layout), `--nosys`,
  LIKE / GLOB patterns on the table name, the usage and unknown-option
  errors (they printed nothing); a text ending in a comment completed
  as the pin does (`.schema`, `.fullschema`, `.dump`), `*/` in a view
  comment written `**`; `\r\n` breaks a columnar cell's line, stays
  raw in the display modes, and line mode cuts its names as the pin
  does (controls, ANSI CSI sequences); a script line loses one `\r`,
  not two; `BEGIN IMMEDIATE; COMMIT;`, `PRAGMA incremental_vacuum` and
  `schema_version = N` write a fresh file's page 1; `.tables`,
  `.indexes`, `.limit`, `.databases`, `.fullschema` and `.open` on a
  file that is not a database behave as the pin's lazy open; `.dump`
  keeps `sqlite_sequence` last beside virtual tables; a line of only
  `.` is nothing; a `\0` escape ends an argument; the `.read` nesting
  limit counts standard input; `.mode column` (box, table, markdown,
  json, insert) keeps the separators `.show` shows; the command-line
  options `-csv`, `-box`, ..., `-header`, `-separator`, `-newline`,
  `-nullvalue`, `-cmd`, `-bail`, `-echo`, `-batch`, `-noinit`; LIKE
  `_` and GLOB `?` match one UTF-8 character.

### Index and rowid access into attached and TEMP tables (wave 20, unit `attach_access`)

- `attach` leaf: a statement of main plans a rowid table of an
  attached database or of the TEMP database with that database's
  catalog (indexes, NOT NULL columns, `sqlite_stat1`) and reads it
  through that database's pager (`Connection::owner` / `pager_of`):
  rowid and index seeks, ranges, IN lists, covering, partial and
  expression indexes, ORDER BY from an index, `INDEXED BY` / `NOT
  INDEXED` (an unknown index is "no such index"), MULTI-INDEX OR,
  automatic indexes, Bloom filters, EXISTS-to-join and the join order;
  EXPLAIN QUERY PLAN names that database's indexes. Before, such a
  table was read whole and scanned per outer row in FROM order.
- A statement of main that reads an attached table locks it against
  DETACH from its first step, even when its seeks read no row.
- Review fixes (ungated planner fixes, on main tables too): a LEFT
  JOIN's ON term proves only its own right side's partial index (the
  pin's `whereUsablePartialIndex`; `FROM aux.t LEFT JOIN m ON t.a = 5`
  scanned `t` through a `WHERE a IS NOT NULL` index and lost rows);
  reading a generated column marks every column read (the pin's
  `sqlite3ExprColUsed`), so EXPLAIN QUERY PLAN says `USING INDEX`, not
  `COVERING INDEX`, and the planner's covering-scan choices follow.
- Still open: WITHOUT ROWID tables of another database, writes of an
  attached / TEMP table reading other databases, TEMP triggers across
  databases, views of another database read by such writes,
  `pragma_integrity_check` as a table-valued function (STATUS.md).
- Tests: `tests/attach_access_v17.rs`,
  `hipp-cli/tests/cli_v17_attach_access.rs`.

### Result-level gaps of wave 18 (wave 19, unit `result_gaps`)

- Fixes (ungated): the pin's top-N sorter — under an ORDER BY the loop
  does not deliver, with a LIMIT and no DISTINCT, a row's ORDER BY key
  is computed first and a row whose key is not below the largest of
  the OFFSET + LIMIT rows held is skipped with no result column
  computed (top level, streamed rows, FROM / IN subqueries, views and
  CTEs read once, groups, windows, joins, each UNION ALL core of a
  compound's merge; not a scalar subquery, an INSERT's SELECT, a
  materialized CTE or an ORDER BY an index delivers in part). Every
  projection computes the ORDER BY key before the result columns and
  takes a column the key repeats from it.
- A WITHOUT ROWID table read in its own order keeps its delivering
  loop, so `ORDER BY k, abs(-9223372036854775808)` answers.
- A lone FROM subquery's order delivers its reader's GROUP BY (either
  direction): groups in its order, a group ending at the next key.
- A subquery's ORDER BY ordinal or alias under COLLATE is that result
  column for its reader (`SubPlan::ob_refs`).
- An EXISTS computes no result column, ORDER BY or DISTINCT of its
  UNION / UNION ALL cores; its aggregates, HAVING and windows still run.
- A TEMP CREATE TABLE ... AS reading main keeps a FLEXNUM column's REAL.
- A CTE reference counts one toward the "nested too deep" limit, plus
  one per view or FROM subquery that expanded references
  (`count_selects` removed).
- The statement arena: the routers' token copies are rewound when a
  statement stays on main, and an arena's last chunk takes its whole
  remaining budget (was one exact chunk per allocation), so a VALUES
  list of 3,400 non-constant rows reads under the default 64 KiB.
- Without `sql`, the synchronous executor skips the OFFSET's rows and
  the top-N sorter's before their columns.
- Found on the way: a derived table's fifth equal column name is `:4`, as
  on the pin (hipp refused it).
- Sizes: tiny unchanged; full +3,896 B, max +4,460 B, xl +3,452 B.
- Review fixes (ungated): an EXISTS over a UNION with a LIMIT other
  than 1 or an OFFSET merges and deduplicates as on the pin (the unit
  had made every UNION there a UNION ALL); the pin's
  UNION-with-LIMIT-1 shortcut is now one parser rule
  (`union_limit_one`: the trailing run of UNION / UNION ALL operators,
  written `LIMIT 1` with any signs, the implicit or bare-`1` LIMIT of
  a scalar / EXISTS subquery), replacing three executor and EQP
  special cases; a co-routine's collated order that delivers the GROUP
  BY also delivers an equal ORDER BY; a partly index-delivered ORDER
  BY under a LIMIT ends its loop at the first row of the prefix group
  past OFFSET + LIMIT (`TopN::part`); lexer names and unescaped string
  literals are handles into the statement's stored text
  (`Arena::handle_or_copy`), so the default 64 KiB arena holds a
  statement of nearly its size; the CTE "nested too deep" limit counts
  the pin's cursors (`count_from`, `target_cursors`).

### ATTACH parity (wave 19, unit `attach`, leaf `attach`)

- A string literal is a name where the pin's grammar takes one
  (`'aux'.t`, `aux.'t'`, `'aux'.'t'.c`, `INSERT INTO 'aux'.t`, `PRAGMA
  'aux'.x`, `FROM 't'`, `t AS 'x'`).
- An unqualified `PRAGMA integrity_check` / `quick_check` checks main,
  the TEMP database and every attached database in order under one
  error limit, `ok` only when none reports anything; a B-tree message
  of an attached database names it (`*** in database aux ***`).
- An attached database's view is read on main with its names bound to
  its own database (beside main's tables, in joins, subqueries, CTEs,
  compounds, INSERT ... SELECT into main; `SELECT * FROM v, aux.v`).
  Fix: `aux.v` beside a main table read main's view `v` when main had
  one.
- A TEMP UPDATE / DELETE / INSERT VALUES (RETURNING, upsert, UPDATE ...
  FROM) reading main or attached tables runs (on the TEMP database,
  the tables handed over as external sources).
- A write of an attached table reads another database's same-named
  table by an unqualified name (`UPDATE aux.m SET y = (SELECT y FROM
  m)`), other databases' tables by three-part names (`main.m.y`), and
  `UPDATE aux.m ... FROM main.m` is no repeat of its target.
- Still refused: TEMP triggers on main or attached tables or writing
  another database, a write of an attached / TEMP table reading
  another database's view; attached and TEMP tables have no index
  access paths yet.
- Sizes: tiny and full unchanged; max +5,008 B, xl +7,216 B.
- Review fixes: a WITH-prefixed INSERT / UPDATE / DELETE is routed by
  its target, not by the first table its CTEs read (it wrote a
  same-named table of temp or an attached database, or failed with "no
  such table"); a WITH-prefixed, upsert or RETURNING TEMP INSERT ...
  SELECT reads main; `PRAGMA aux.integrity_check` prints its report
  before the error; an unqualified integrity check opens the TEMP
  database (`database_list` lists it); string names in CTE, trigger,
  `UPDATE OF`, SET and constraint column positions. Sizes: tiny and
  full unchanged; max -688 B, xl +432 B.

### VALUES chains, lazy collations, inert aggregates (wave 18, unit `values_chain`)

- Fixes (ungated): a multi-row VALUES is parsed as the pin's
  `sqlite3MultiValues` builds it, row by row — a co-routine, or a
  UNION ALL chain of one-row selects after a WITH clause, in a view's
  or a trigger's text, for a non-constant row (a column, a subquery,
  a non-deterministic or aggregate / window call) or after a one-row
  select that is not constant or has an affinity, a later constant row
  starting a co-routine again; a later chain is the pin's `SELECT *
  FROM (chain)`. A reader's WHERE term is pushed into each chained
  row with its own affinity, into a later chain's wrapper with the
  chain's column affinity (whose REAL column reads every integer as a
  real), never into a chain of one-row selects throughout; plans show
  `SCAN CONSTANT ROW`, `SCAN n CONSTANT ROWS`, `0-ROW VALUES CLAUSE`
  and a FROM-less core's WHERE subqueries. A VALUES column a first-row
  column reference fills is named by that column (`(VALUES (t.r),
  (2))` has `r`). An unknown collation (`Coll::Unknown`) is looked up
  only where the pin does — comparisons, an IN list's left operand,
  min / max / nullif, ORDER BY / GROUP BY / DISTINCT / merge / window
  / aggregate keys, a FROM subquery's or CREATE TABLE AS's columns —
  so `SELECT 1 COLLATE bogus` runs and a CHECK naming one fails only
  the write that codes it. An enclosing query's aggregate in a dropped
  ORDER BY or an EXISTS result list steps in its aggregate owner; a
  nested window query's ORDER BY inside a dropped term raises no
  code-generation error; a view column read through a compound FROM
  subquery takes its type from the rightmost core (`INT`, `REAL`,
  `NUM`); a result alias in a WHERE term is pushed down as the item it
  names (`planner`).
- Review fixes (ungated): a later VALUES arm is the pin's `SELECT *
  FROM (chain)` again, so a correlated chain's named column (`(t.i)`)
  no longer fails as "no such column", and a pushed WHERE term reaches
  a `SELECT * FROM (...)` arm by column name; a WHERE term reaches a
  compound through a merged `SELECT ... FROM (compound)` subquery or
  view (a view's VALUES chain included), each arm comparing with its
  own affinity; a trigger's `new.rowid` keeps its INTEGER affinity as a
  result item; a VALUES co-routine begun after 500+ chained rows is
  exempt from the compound limit and a CTE's chained rows count as one
  SELECT; `SELECT count(*) FROM (compound)` of 1,000+ arms fails as
  "Expression tree is too large" (the pin's `countOfViewOptimization`);
  a CHECK under an unknown collation fails ADD COLUMN when it verifies
  the rows, an UPDATE only when it reads a changed column, a foreign
  key action only when it reads the child key, and `integrity_check`;
  PRAGMA table_info and ALTER TABLE resolve views without coding them
  (only a view's column collations are looked up, by table_info);
  CREATE TABLE ... AS keeps a REAL in a FLEXNUM (`NUM`) column.
- Tests: `tests/values_chain_v17.rs` (rows and plans against the live
  pin, generated corpora; one suite on the frozen VM under `vm`),
  `hipp-cli/tests/cli_v17_values_chain.rs`.
- Size: tiny 0, full +3,100 B, max +3,564 B, xl +3,516 B (ratchets
  raised to the measured figures); review fixes: full +2,992 B, max +184 B, xl +3,008 B.

### ORDER BY / OFFSET parity (wave 18, unit `order_offset`)

- Fixes (ungated): the OFFSET skips a row before its result columns
  are computed — FROM-less cores, subqueries, views, CTEs, UNION ALL
  chains (whose plain cores also stop at the LIMIT), window queries,
  aggregates (their aggregates still step) and delivered ORDER BYs —
  as the pin's `selectInnerLoop` does; an ORDER BY whose loop makes the
  rows distinct (the rowid, a UNIQUE NOT NULL key, a NOT NULL WITHOUT
  ROWID key, a join's distinct loops) delivers its later
  table-reading or constant terms uncomputed (`isOrderDistinct`), and
  any other later term sorts the whole ORDER BY; a FROM subquery's
  ORDER BY is dropped where the pin's `SQLITE_OmitOrderBy` drops it
  (kept under a LIMIT, an order-sensitive aggregate, a window or a
  MATERIALIZED CTE); a lone co-routine's ORDER BY or compound merge key
  delivers the reader's ORDER BY by column number
  (`SQLITE_OrderBySubq`); a DISTINCT subquery under a LIMIT stops at
  it; a UNION ALL compound's ORDER BY keeps ties in core order.
- Review fixes (ungated): an ORDER BY the loop delivers under a
  COLLATE or with later plain columns (`ORDER BY rowid, b`, an INTEGER
  PRIMARY KEY `a COLLATE NOCASE`) skips its OFFSET and stops at its
  LIMIT, in correlated subqueries too, where an enclosing query's
  rowid no longer reads as the subquery's own order; isOrderDistinct
  counts an IN equality as `=` and walks a WITHOUT ROWID index's
  columns past its key (NOT NULL each) — rows and EXPLAIN QUERY PLAN
  as the pin's; a single-row aggregate's DISTINCT / ORDER BY no longer
  makes its OFFSET row computed; window queries, DISTINCT UNION ALL
  cores and DISTINCT groupings stop at their LIMIT; a DISTINCT
  subquery under a LIMIT deduplicates once (back to base speed).
- Tests: `tests/order_offset_v17.rs` (rows and EQP against the live
  pin, generated corpora), `hipp-cli/tests/cli_v17_order_offset.rs`.
- Size: tiny 0, full +2,720 B, max +3,504 B, xl +3,456 B (ratchets
  raised to the measured figures); review fixes: tiny 0, full +520 B,
  max +968 B, xl +936 B.

### Planner and CLI parity (wave 17, unit `gaps_plan_cli`)

- Fixes (ungated): `INDEXED BY` an index of another table (or of a
  TEMP / attached table, or no index) is "no such index" on the plain
  single-table scan path too (it was accepted when the table had no
  index); WHERE and inner-join ON terms are simplified as the pin's
  `whereClauseInsert` does (`x OR 1` constrains nothing and keeps the
  FROM join order; `x OR 0` is `x`, which an index serves); a merged
  compound member is planned for the merge key's collation, so `x
  COLLATE NOCASE UNION x` keeps the pin's row of a NOCASE-equal group
  (a silent wrong answer); compound column types read through COLLATE
  and unary plus; `x IS NULL` on a never-NULL column is a constant in a
  lone table's planning, an ORDER BY constant must be a column, `x IS
  NOT NULL` is a range only on a bare column, and a merged aggregate
  member without GROUP BY shows no sort.
- `planner`: WHERE push-down into compound FROM subqueries whose arms
  differ in affinity (each arm compares with its own: the v0.16 honest
  gap) and into UNION / INTERSECT / EXCEPT arms with BINARY columns; a
  term constant propagation rewrites is left in the reader; the pushed
  copy carries the leftmost arm's collation where the pin adds one.
- hipp-cli: the pin shell's command line — `-help` / `--help` (usage on
  stderr), `-version` / `--version`, the pin's "unknown option" error
  (exit 1), `--` / `-`, every argument after the database an SQL text,
  `:memory:` when none is named; the database is opened only when
  input needs it (`--help` made a file named `--help`). `.dump` is the
  pin's byte for byte: `PRAGMA foreign_keys=OFF;` first, reals as
  `%.16g`, text with control characters as `unistr('...')`, names
  quoted as the pin's `quoteChar` (a table named `"we ird"` failed the
  dump), `sqlite_sequence` re-created, `sqlite_stat1` as `ANALYZE
  sqlite_schema;`.
- Tests: `tests/plan_gaps_v17.rs`, `hipp-cli/tests/cli_v17_plan_cli.rs`.
- Size: tiny 0, full +32 B, max +772 B, xl +1,328 B (ratchets raised).
- Review fixes (ungated unless named): a compound's column type reads
  a multi-row VALUES arm as the pin does (an untyped co-routine; after
  a WITH clause, in a view or with a CAST first a chain of one-row
  selects) and a window or LIKE arm as a function, so `WITH q(x) AS
  (VALUES (3), (4) UNION ALL SELECT s FROM t) ... WHERE x = 2` no
  longer matches `'2'` and a REAL column's VALUES / window rows stay
  integers; `planner` push-down reaches the other arms of a compound
  with VALUES arms (a one-row VALUES arm takes the term too); `x OR 0`
  is simplified after constant propagation, sources after a CROSS JOIN
  keep its prerequisites and a LEFT JOIN's constant ON term counts
  against its table (join order and unordered row order as the pin's);
  `x AND 0` is the literal 0 as the pin's parser writes it (`SELECT
  nosuch AND 0` reads; `GROUP BY y AND 0` is out of range). hipp-cli:
  `.quit` / `.exit` open no database (no file, a non-database file not
  read), `.exit N` exits N, a one-shot `.` argument is one command, a
  dot-command must start the line (`  .tables` is SQL), `#` lines are
  skipped, an unknown command and `-help` print the pin's texts.
  Review-fix sizes: tiny 0, full +820 B, max +912 B, xl +2,100 B
  (ratchets raised; `compound_affinity` out of line as the offset).

### Evaluator and statement-level parity (wave 17, unit `gaps_eval`)

- Fixes (ungated, every profile with the evaluator): `hex(NULL)` is
  `''`; `substr` of an empty BLOB is NULL; a FROM-less core never
  computes its ORDER BY terms (`SELECT 1 ORDER BY
  abs(-9223372036854775808)` is 1, DISTINCT and nested cores too, an
  aggregate there is no misuse); LIMIT 0 computes nothing else (its
  OFFSET, the result columns, WHERE, compound cores, subqueries); the
  WHERE clause's constant propagation covers the rowid and its
  INTEGER PRIMARY KEY alias, constants other than literals, one-item
  IN lists and IN / BETWEEN / LIKE / CASE / COLLATE operands (`WHERE
  a = 5 AND a < 5 AND <failing constant>` is no row); AND / OR drop a
  neutral operand as the pin does (`x AND (0 OR 0)` is 0 without
  computing `x`).
- Empty statements (`sql`): `;`, `;;`, blanks and comments prepare to
  a statement that does nothing, a statement may end in several `;`,
  and the CLI skips empty statements in scripts as the pin's shell
  does.
- Sizes: tiny 76,904 (0), full 479,332 (+776), max 965,876 (+680), xl
  1,062,520 (+656). Tests: `tests/eval_gaps_v17.rs`,
  `hipp-cli/tests/cli_v17_eval_gaps.rs`.
- Review fixes (ungated): an enclosing query's aggregate in a dropped
  ORDER BY still makes that query an aggregate one (`SELECT (SELECT 1
  ORDER BY sum(t.a)) FROM t` is one row again; no misuse in a WHERE);
  `5 IN (b)` no longer fixes `b` in the constant propagation, a
  one-item `x IN (CAST(c AS T))` fixes `x` and `x NOT IN (c)` makes
  `x` an `=` operand; a group computes every aggregate a result term
  may skip (an AND / OR, CASE or IN-list operand, a later coalesce /
  iif / likely argument) before its terms, so `SELECT
  sum(<overflow>) AND (0 OR 0)` fails as on the pin (the VM too); a
  dropped ORDER BY raises none of the pin's code-generation errors
  (`SELECT 1 ORDER BY (1,2)`, `ORDER BY raise(ignore)`, `SELECT
  count(*) FROM t ORDER BY (SELECT 1, 2)` answer). Sizes: tiny 0,
  full +864 B, max +888 B, xl +752 B (ratchets raised).

### The bytecode VM migration stopped (owner decision, 2026-11-15)

- ADR 0005 Stages 2-4 are not adopted and ADR 0007 is rejected: the
  VM was measured three times (the Stage 2 flip, the combined Stage
  2 + 3 flip, a redesigned smaller VM) and never fitted the size
  ratchets. The tree-walking executors stay. The Stage 2 VM stays
  frozen behind the hidden `vm` feature, which no profile enables;
  new SQL shapes fall back to today's executor under it. No code,
  behaviour or size change.

### A smaller VM: measured design, verdict stop (wave 16, unit `slim_design`)

- ADR 0007 "A smaller VM" (proposed): the four levers of a smaller
  VM prototyped in scratch builds and measured on the flip and s3
  probes. A sync step alone saves nothing; INSERT VALUES as coarse
  write ops over today's per-row cores costs 0.94-1.04x the INSERT
  executor it replaces; routing index access through one coarse op
  over the shared access core saves 10.4 / 12.0 KB (max / xl);
  outlining rare opcodes is noise.
- Verdict: stop in full, max and xl. The projected flip stays +22.1 /
  +43.6 / +49.2 KB over the go target (ratchet − 4 KB; +18.6 / +24.9
  / +28.9 KB optimistic), so `slim_core` does not start. STATUS.md
  ("A smaller VM: slim_design") has the figures and the method.
- No behaviour or shipped size change: tiny 76,952, full 478,212, max
  964,684, xl 1,061,344.

### Table-valued functions beside TEMP tables (wave 15, `sync_readers` review fix)

- The sync source readers (unit `sync_readers`) were not built:
  `s3_probe`'s verdict is stop.
- Fix (ungated, `sql`; `generate_series` / `dbstat` with `vtab`): a
  TEMP write (INSERT ... SELECT, UPDATE / DELETE / INSERT VALUES with a
  subquery, CREATE TEMP TABLE ... AS, a CTE feeding the INSERT), a
  query over temp tables or a TEMP view reading `generate_series`
  failed with `UnknownFunction` (`dbstat`: `UnknownTable`); one
  reading a pragma function that names a main table
  (`pragma_table_info('m')`) read nothing. The temp database now
  computes `generate_series`; `dbstat` and pragma functions are
  main's (but for a pragma function whose lone argument names a temp
  object). A temp UPDATE / DELETE / INSERT VALUES reading `dbstat` or
  such a pragma function is refused (`Unsupported`), as one reading
  main tables is.
- Sizes: tiny 76,952 (0), full 478,212 (-8), max 964,684 (-24), xl
  1,061,344 (-88); ratchets lowered.

### The bytecode VM: Stage 3 measured first, verdict stop (wave 15, unit `s3_probe`)

- `ci/flip_probe.sh --s3` (`--cfg hipp_s3_probe` with the hidden `vm`
  feature; build-only, not in CI) measures the combined Stage 2 + 3
  flip's best case: the write executors, trigger and FK runners and
  the VM's async source readers cut, the B-tree write primitives kept:
  full 461,824 / max 868,732 / xl 962,336 B; `--s3=<category>` for
  the per-category inventory.
- Verdict: stop. With the replacement at Stage 2's measured ratio
  (1.9x) the flip projects +43.3 / +115.9 / +127.1 KB over the full /
  max / xl ratchets; going needs a VM write path at about 0.3x the
  code it replaces (STATUS.md, ADR 0005 amendment).
- No behaviour or shipped size change: tiny 76,952, full 478,220, max
  964,708, xl 1,061,432.

### The bytecode VM: the flip retry, not taken; REAL affinity through subqueries (wave 14, unit `vm_flip` retry)

- The flip (the VM as the only SELECT path) was not taken: the flip
  probe is still over every ratchet (full +16,548, max +46,668, xl
  +53,060 B), so nothing of the legacy executors or the `vm` feature
  changed (STATUS.md).
- Fix (ungated, `sql`; both executors): a FROM subquery, view or CTE
  column whose compound affinity is REAL reads another core's
  integers as reals, as the pin's `OP_RealAffinity` does (`SELECT x
  FROM (SELECT real_c x FROM t UNION ALL SELECT 1)` is `1.0`); a
  recursive CTE's queue reads alike; a plain subquery the pin does not
  flatten too (with `planner`).
- Fix: a compound column's affinity comes from the first core whose
  item has one (`SELECT 1 x UNION SELECT real_c ...` is REAL), in
  derived tables, CREATE TABLE ... AS, recursive CTEs and PRAGMA
  table_info of a view.
- Fix: a scalar subquery's affinity in CREATE TABLE ... AS and PRAGMA
  table_info is its rightmost core's, as the pin's (and hipp's own
  comparisons') — hipp read the leftmost.
- Tests: `tests/compound_affinity_v17.rs` (repros, shapes, 240
  generated compounds, each engine), `hipp-cli/tests/cli_v17_compound_affinity.rs`.
- Sizes: tiny +0, full +232 B (478,020), max +608 B (964,684), xl
  +272 B (1,061,416); ratchets raised to the measured figures.

### The bytecode VM: shrinking it before the flip (unit `vm_shrink`, hidden feature `vm`)

- A reproducible flip probe: `ci/flip_probe.sh` builds full / max /
  xl with `vm` and `--cfg hipp_flip_probe`, which cuts today's read
  executor off where wave 13's measurement did, and prints each size
  next to its ratchet (build-only; not part of CI). STATUS.md records
  the starting figures and the largest VM, driver and legacy symbols.
- The expression evaluator is compiled once (for `Error<()>`) in
  every build with `vm`, as it already was with `window`: the full
  probe −14,476 B.
- One code generator for query plans: `vm_core`'s single-table
  generator is gone, the join generator compiles every SELECT plan
  (it now also leaves a FROM-less statement's ORDER BY terms
  uncomputed, as the pin does and the removed generator did; today's
  executor computes them and fails where a term does). With a
  subquery anywhere in such a statement the VM now answers as the
  pin, where base 5b67982's VM raised the term's error (vm-only;
  tests in `tests/vm_v17.rs`). The builder's
  common calls stay out of line; the driver awaits its row-list
  readers through one boxed future. The probe: full 512,764 →
  494,336 B, max 1,017,176 → 1,010,744 B, xl 1,121,556 → 1,114,204
  B — still 16.5 / 46.7 / 53.1 KB over the ratchets, so the flip
  stays out of reach (STATUS.md has the gap per profile).
- Plain EXPLAIN (with `vm`) lists the join generator's program for a
  single-table SELECT.
- Sizes: every shipped profile unchanged.

### The bytecode VM: review fixes of unit `vm_rest` (hidden feature `vm`)

- A window query whose only source is a view, a CTE, a FROM subquery
  or a table-valued source (json_each, generate_series, fts5 ...)
  computed its windows over only the rows its LIMIT + OFFSET kept
  (`SELECT value, count(*) OVER () FROM json_each('[1,2,3,4]') LIMIT
  2` gave 2 for 4), and inside a scalar subquery over one row: the
  reader's bound no longer reaches the source of a window query, as
  in today's executor.
- `Config::max_vtab_rows` again bounds a generate_series cursor
  wherever today's executor holds its rows: a materialised CTE, a
  compound's cores, an IN list, a FROM subquery, a scalar or EXISTS
  subquery, a RIGHT / FULL join, a window query, a trigger program.
  The VM read such a cursor row by row, uncounted, and its memory grew
  with the series; it now reads it whole under the bound, as today's
  executor does, and fails with `VtabTooManyRows` where it fails.
- Sizes: every profile unchanged (no profile enables `vm`).

### The bytecode VM flip (ADR 0005 Stage 2, unit `vm_flip`): measured, not taken; review fixes

- The flip was not made: with the VM as the only SELECT path and the
  legacy read executors deleted, every profile measured larger than
  its ratchet (best case: full +19,252 B, max +51,500 B, xl +58,540
  B), and the unit's rule is to stop rather than let a profile grow.
  The hidden `vm` feature and today's executors stay; STATUS.md has
  the measurements.
- Fix (max, xl): an enclosing query's aggregate that a nested
  aggregate query uses as an index or rowid bound (`SELECT (SELECT
  count(*) FROM u WHERE u.k <= max(t.a)) FROM t` with an index on
  `u.k`, `w.id <= max(t.a)` on an INTEGER PRIMARY KEY) is answered
  like the pin; it failed with `MisusedAggregate`. The folded value
  now reaches the nested plan's access path too.
- Fix (every profile with `query`): a repeated min() / max() no
  longer decides the bare columns (`SELECT max(a), min(a), max(a), a
  FROM t` read the max() row; the pin reads the min() row, its
  aggregate list holding each aggregate once).
- Under the hidden `vm`: such a bound now runs on the VM; one in the
  arguments of a table-valued, virtual or WITHOUT ROWID source falls
  back to today's executor (it read as NULL on the VM).
- Sizes: tiny 76,952 B (unchanged), full 477,788 B (+304), max
  964,076 B (+504), xl 1,061,144 B (+648).

### The bytecode VM: windows, virtual sources, the rest of SELECT and EXPLAIN (ADR 0005 Stage 2, unit `vm_rest`)

- Under the hidden feature `vm`, every SELECT now runs on the VM:
  window functions (today's frame engine, `window::compute`, over the
  kept rows or groups, units output in window order), virtual and
  table-valued sources (generate_series, dbstat, rtree, fts5,
  fts5vocab, json_each / json_tree, the `pragma_*` functions) as
  driver-awaited opcodes over today's readers with the streamed
  semantics (`Config::max_vtab_rows`, side-table release, an inner
  virtual table filtered again per outer row), `sqlite_schema`,
  WITHOUT ROWID tables, TEMP and attached tables, and the SELECTs of
  trigger programs and foreign-key actions. The one shape still
  handed to today's executor is one it refuses itself (an enclosing
  query's aggregate over a subquery argument); a strict run of the
  whole workspace suite (`RUSTFLAGS="--cfg hipp_vm_strict"`) passes.
- Plain `EXPLAIN <statement>` (with `explain` and `vm`) lists hipp's
  own program in the pin's eight columns (`addr`, `opcode`, `p1` ..
  `p5`, `comment`); without `vm` it is still refused. EXPLAIN QUERY
  PLAN is unchanged. No profile enables `vm`: every profile's size is
  unchanged.

### The bytecode VM: review fixes of unit `vm_subqueries` (hidden feature `vm`)

- min() / max() over a subquery argument or FILTER (the group's
  bare columns from its extremum row) and the query's own aggregates
  inside its subqueries (`SELECT (SELECT sum(t.a) FROM u) FROM t`,
  `HAVING (SELECT s) > 1`) now run on the VM; they fell back whole.
- An uncorrelated subquery's code is shared by every use of it
  (`Gosub` / `Return`) and code generation stops at an instruction
  budget: nested ORDER BY / GROUP BY / HAVING aliases of a subquery
  made the program grow exponentially, and a 749-byte statement ran
  the process out of memory before it fell back.
- Recorded as intended: on the VM a scalar or EXISTS subquery stops at
  its first row, as on the pin, where today's executor still tests
  every candidate row's WHERE (an error there, `random()` draws and
  `subquery_executions` differ). Every profile's size is unchanged.

### GROUP BY with ORDER BY and LIMIT: the right groups (review fix of unit `vm_joins`, every profile with `query`)

- A grouped query with a LIMIT stopped after the LIMIT's groups in
  GROUP BY order even when its ORDER BY sorted them again, so it
  returned the wrong groups: `GROUP BY b ORDER BY b NULLS LAST LIMIT
  2` kept the NULL group, and `GROUP BY b ORDER BY b DESC LIMIT 2`
  over an index on `b` kept the two smallest. hipp now stops early
  only where the pin does: the ORDER BY is the GROUP BY (either
  direction, the default NULLs placement) and the groups come in its
  order — sorted, or from an index read the way that delivers it.
- As on the pin, such an index (or the rowid) is now read backwards
  for `ORDER BY ... DESC`, so each group's rows come in that order
  too (`group_concat`), later groups' aggregates are not finalized
  (no error from them), and EXPLAIN QUERY PLAN shows a `USE TEMP
  B-TREE FOR ORDER BY` where the index does not deliver the ORDER BY
  (mixed directions). The VM (hidden feature `vm`) follows the same
  rule. Sizes: tiny unchanged, full +16 B, max +328 B, xl +760 B.

### The bytecode VM: subqueries, compounds, CTEs (ADR 0005 Stage 2, unit `vm_subqueries`)

- Under the hidden feature `vm`, the VM now runs scalar, IN and
  EXISTS subqueries (correlated and uncorrelated; in result columns,
  WHERE, ON, ORDER BY, HAVING, LIMIT / OFFSET, index probes and
  aggregate arguments), FROM subqueries, views and CTEs the flattener
  leaves, UNION / UNION ALL / INTERSECT / EXCEPT and VALUES, and
  recursive CTEs, as inline code in one program: today's evaluation
  order and laziness, an uncorrelated subquery once per statement, a
  failing subquery's error raised only where its value is read, and
  `Connection::subquery_executions` counting as today (except that a
  scalar or EXISTS subquery stops at its first row, as on the pin; see
  the review fixes above).
- On the VM a UNION ALL chain streams its rows (those before a failing
  row are returned, a LIMIT stops it, OFFSET rows are not computed),
  as the pin does; today's executor materialises compounds. Still no
  profile
  enables `vm`: every profile's size is unchanged.

### The bytecode VM: joins, index access, aggregates (ADR 0005 Stage 2, unit `vm_joins`)

- Under the hidden feature `vm`, the VM now runs SELECTs over any
  number of rowid tables joined in the planner's order (inner, LEFT,
  RIGHT, FULL, CROSS, NATURAL / USING, semi-joins), reading each
  through its access path — sync, restartable index cursors for
  equality, range and IN lookups, covering, expression and partial
  indexes, MULTI-INDEX OR, skip-scans, the min() / max() early-out,
  automatic indexes and Bloom filters — then aggregates (the streamed
  fold or GROUP BY groups, HAVING), DISTINCT, ORDER BY and LIMIT /
  OFFSET, with today's executor's rows, order and bare columns.
- On the VM, a RIGHT / FULL JOIN and a GROUP BY return the rows before
  a failing one, as the pin does (today's executor returns none), and
  HAVING terms the pin moves into the WHERE clause are tested per
  row. Still no profile enables `vm`: every profile's size is
  unchanged.

### The bytecode VM, behind a hidden feature (ADR 0005 Stage 2, unit `vm_core`)

- A register VM in `src/vm/` (16-byte `p1`-`p5` instructions with a
  side table, a builder with labels and an `Init` prologue, table and
  sorter cursors, the dispatch loop) runs SELECTs over one rowid
  table or none: WHERE, any subquery-free expression (one `Eval`
  opcode over `query::eval`), ORDER BY, LIMIT / OFFSET, full scans
  and rowid equality / range access. Its page reads are synchronous
  and restartable (`PagerCore`: a miss changes nothing; the driver in
  `Statement::step` reads the page and runs the opcode again), so a
  dropped step future is safe.
- Behind the hidden feature `vm`, which no profile enables: every
  profile's size is unchanged. Under `vm`, every other statement
  runs on today's executor; `Config::vm_strict` makes a SELECT the
  VM does not cover an error (`Error::VmFallback`) for tests.
- On the VM, three no-FROM SELECTs match the pin where today's
  executor errors: an OFFSET skipping an erroring row, an erroring
  ORDER BY term (the pin never computes it), and LIMIT 0 (nothing,
  not even the WHERE or OFFSET, is computed); so does `LIMIT 0 OFFSET
  <error>` over a table.
- Review fixes: the VM no longer needs a page-cache frame per B-tree
  level. A miss copies the pages the opcode had read, so a SELECT on
  the VM runs at every cache size today's executor runs at (one
  frame included) instead of failing with `CacheExhausted` on trees
  taller than the cache, and index keys with overflow chains longer
  than the cache read too. Asking `Statement::runs_on_vm` before the
  first step no longer turns `Config::vm_strict` off for that
  statement.

### Breaking: feature renames

Cargo features are named for what they enable, not for the milestone
that added them (ADR 0006, `docs/adr/0006-features-name-capabilities.md`).
The profiles keep their names and contents: builds that use `default`,
`full`, `max` or `xl` are unaffected; builds that enable an old name
directly must switch to the new one (Cargo refuses the old names).

| old feature | new feature | enables |
|---|---|---|
| `v04` | `query` | joins, aggregates + GROUP BY, the expression evaluator, CHECK / DEFAULT / generated columns / STRICT, ALTER TABLE ADD COLUMN, inert views |
| `v05` | `write` | UPDATE, DELETE, DROP TABLE (implies `query`) |
| `v06`, `v07`, `v08`, `v09`, `v10`, `v16` | `sql` | subqueries; conflict clauses, UPDATE FROM, RETURNING, upsert; INSERT ... SELECT; compounds and derived tables; subqueries in aggregate arguments; the v0.16 core-dialect completion (implies `write`) |
| `join_order`, `multi_index`, `flatten` | `planner` | the pin's join planner, index strategies and query flattener (in `xl`; implies `sql`, `expr_index`) |

- `indexes`, `params`, `math`, `std` and every other leaf keep their
  names; every leaf that required `v16` requires `sql`.
- `cfg` predicates were rewritten under the new names and simplified
  (`any(feature = "v05", feature = "indexes")` -> `any(feature =
  "write", feature = "indexes")`, `all(feature = "v07", feature =
  "foreign_keys")` -> `feature = "foreign_keys"`, ...). Code no
  surviving feature combination compiles was deleted: the IN-cost
  rule for `join_order` without `multi_index` (`xplan`), the empty
  compound merge key for `expr_index` without `v09` and the
  derived-source fallback for `v09` without `v16` (`session`), a
  `v06` subquery check inside the `not(v16)` executor, a `not(v16)`
  derived-table read inside a `v09` block, the pre-`flatten` /
  pre-`multi_index` fallbacks inside the planner modules (`xjoin`,
  `session::join`), a `not(v07)` RETURNING fallback inside the `v16`
  INSERT ... DEFAULT VALUES, a NOT NULL argument
  and two assertions of the tiny profile's code that a `v07` gate kept
  out of every build; attributes that repeat the gate of the block
  they sit in were dropped.
- `ci/feature-sets.txt`: `query`, `write`, `sql`, `indexes,query`,
  `indexes,write`, `query,math`, `sql,<leaf>` for each leaf and one
  `sql,indexes,expr_index,planner` line.
- No behaviour change and no compiled-code change: the tree links to the same
  sections as a purely mechanical rename of the previous tree (`.text`
  and `.rodata` byte-identical for `query`, `write`, `max`, `xl`).
  tiny 76,124 B and full 476,476 B are unchanged; max 962,300 B (+8)
  and xl 1,058,824 B (+16) differ by inter-function alignment padding
  only (every symbol's size is unchanged), because a feature's name
  enters the crate's metadata hash, hence every mangled symbol and
  rustc's item order; the `[max]` / `[xl]` ratchets take those
  values. Sizes per feature set in STATUS.md.

### Size: sync islands out of async bodies

- Mostly-sync async bodies keep only their I/O; the code between the
  awaits runs in `#[inline(never)]` sync functions: the schema load
  (`collect_schema_row` / `catalog_from_rows`, tiny's catalog rebuild
  too), the integrity check's per-table setup and per-row checks,
  `stream_open`'s plan and setup, one statement-undo site in
  `trigger_failed`, the ORDER BY window shared by `exec_subplan_inner`
  and `finish_produced`, and `prepare_params`, `plan_inner`,
  `nest_may_abort`, `json::tvf_rows` and `before_update_loaded` out of
  their futures. tiny −136 B (76,124), full −664 B (476,516), max
  −1,608 B (962,708), xl −1,400 B (1,059,216); ratchets lowered;
  futures' drop glue smaller in every profile. Splits that measured
  larger in any profile (vacuum, integrity's preamble, stat_decode,
  dbstat, fk_actions, eval_group_sub, and others) were reverted. No
  observable change.
- Review fixes in the integrity check (ungated, `tests/integrity_v17.rs`
  live against the pin): "row N missing from index X" names the broken
  index (the plans were reversed twice, so a table with two or more
  indexes named another one, and a WITHOUT ROWID table's broken index
  came out as its `sqlite_autoindex`); a partial index gets no "wrong #
  of entries" line (the pin keeps no such count); a non-STRICT column's
  stored type is checked against its affinity, as the pin does ("NUMERIC
  value in t.c" for a number in a TEXT column, "TEXT value in t.c" for
  convertible text in a numeric one; hipp said `ok`). With them the unit
  ends at full 476,476 B, max 962,292 B, xl 1,058,808 B (tiny 76,124 B);
  ratchets lowered again.
- ADR 0005 (`docs/adr/0005-code-size-sync-core-and-vm.md`) is accepted
  for Stage 1 with its measured results: tiny −836 B, full −31,116 B,
  max −68,780 B, xl −83,320 B over the three size units; Stages 2–4
  (the VM) stay proposed.

### Size: monomorphic glue

- The evaluator's remaining duplicate instantiations are gone:
  `walk_aggs_mut` / `walk_plan_aggs_mut` are monomorphic, the compound
  ORDER BY matcher shares the resolver's instantiation, and under
  `window` `cond_is` re-types one `Error<()>` body as `eval` does, with
  the evaluator's own helpers calling the bodies directly. full
  −1,844 B (479,396), max −2,036 B (966,348), xl −2,044 B (1,063,136),
  tiny unchanged; ratchets lowered. No observable change
  (`tests/size_v17.rs`).
- `btree::distribute` / `distribute_insert` compute their group sizes
  in the monomorphic `split_counts` / `insert_counts`; only the copy
  into groups stays per cell type. tiny −700 B (76,260), full −960 B
  (478,436), max −960 B (965,388), xl −992 B (1,062,144); page images
  unchanged (`insert_balance_v15`, `delete_balance_v14` vs the pin).
- Plans are no longer deep-copied per execution: `Plan::Query`,
  `Plan::Pragma` and `Plan::Instead` hold an `Rc`, the executors and
  the streamed cursor borrow or share it, and `exec_subplan_inner` (a
  subquery's every run — per outer row when correlated) no longer
  clones its plan. full −1,256 B (477,180), max −1,072 B (964,316), xl
  −1,528 B (1,060,616), tiny unchanged.
- Measured and not kept: a hand-written type-erased `AVec` growth core
  (+460 to +2,024 B; `alloc`'s `RawVecInner` already shares the growth
  path) and an out-of-line `AVec::push` (−88 to −1,968 B, +17.7%
  instructions on the bolt workload).

### Size: one shared stable sort

- Every `sort` / `sort_by` / `sort_by_key` / `sort_unstable*` in `src/`
  (31 call sites, plus `agg::sort_stable`) now goes through
  `arena::sort_perm`, one non-generic stable bottom-up merge sort over
  an index permutation, with a per-type `arena::sort_by` adapter: no
  `core::slice::sort` code is left in any profile. full −26,352 B
  (481,240), max −62,688 B (968,384), xl −76,948 B (1,065,180), tiny
  unchanged; ratchets lowered. Output is unchanged for every total
  order (`tests/size_v17.rs`).
- Fix (ungated): the fts5 rank sorter treated a NaN bm25 score as equal
  to every score; it now sorts as the pin's NULL (first ascending, last
  descending, ties in rowid order). The old comparator was not an
  order: with finite ranks among NaN ones it also returned the finite
  ranks out of order, so no total order could keep 0.16's output; this
  is a deliberate, pin-matching change in an otherwise pure refactor.

### Size: one copy of the expression evaluator

- With `window`, `query::eval` is compiled once (for `Error<()>`) instead
  of once per error type: max −17,924 B, xl −17,900 B, tiny and full
  unchanged (first item of the ADR 0005 size pass; it makes room for
  `main`'s index-insert speed-up, which had taken `max` past 1 MiB).

### Query flattening (leaf `flatten`, in `xl`)

- The query flattener (`sqlite3FlattenSubquery`): a view, CTE or
  FROM subquery the pin merges into its reader is planned without
  access paths and spliced into the reader's FROM clause (its WHERE
  into the reader's or the LEFT JOIN's ON clause, its columns
  substituted through nested subqueries, a LEFT JOIN's merged
  expressions guarded by the NULL row, its LIMIT and ORDER BY moving
  out), so the merged tables join the join planner's order. Views keep
  their pre-flattening column names.
- WHERE push-down (`pushDownWhereTerms`) into the subqueries that stay
  co-routines or materialisations (every arm of a UNION ALL; HAVING
  for an aggregate's non-GROUP BY terms).
- The result columns a co-routine or materialisation's reader never
  reads are not computed (DISTINCT, aggregate, windowed, MATERIALIZED,
  shared and non-UNION ALL compound bodies excepted, and columns their
  ORDER BY names): `SELECT a FROM v` answers where `v.b` overflows.
- EXISTS-to-join (`existsToJoin`): `SEARCH t EXISTS` semi-join loops,
  ordered after the sources they read, in both executors.
- EXPLAIN QUERY PLAN prints the foreign-key child scans of a parent
  DELETE / UPDATE.
- Fixed in the flattener model the shared materialisations follow: a
  FULL JOIN's right side is never flattened, a LEFT JOIN's right side
  is refused under DISTINCT (not GROUP BY).
- Tests: `tests/flatten_v17.rs`, `hipp-cli/tests/cli_v17_flatten.rs`;
  `tests/eqp_v16.rs`'s flattened-view and EXISTS differences now match
  the pin. Size: tiny 0, full −16 B, max −8 B, xl +15,688 B.
- Review fixes: a CTE's reference and a correlated FROM subquery
  compute every column (the omission raised no error where the pin
  does); a merge past 64 sources is "at most 64 tables in a join" (the
  source masks overflowed); the LEFT JOIN simplification runs before
  any merge, push-down or EXISTS-to-join (an EXISTS made a LEFT JOIN
  inner); UPDATE ... FROM omits unread subquery / view columns; a
  view's copies share a materialisation only while none lost a column,
  a NOT MATERIALIZED CTE read twice in one FROM clause is shared, a CTE
  inside an IN counts twice (the pin's CO-ROUTINE / MATERIALIZE
  choice); an uncorrelated EXISTS's own term is checked at its loop
  (it was quadratic); FK child scans follow the parent key's affinity
  and collation, show the covering read correctly, and INSERT on a
  parent prints its rounds; a row value beside an EXISTS no longer
  stops the conversion. Ungated: a MULTI-INDEX OR under a kept
  subquery's loop found only the first outer row's matches (rows
  lost); a LIMITed plain FROM subquery computed columns of rows past
  its LIMIT; a probe's scalar subquery is shown with its loop in
  EXPLAIN QUERY PLAN; a nested subquery's IN-operator index is found
  past a merge. Tests: review regressions, a subquery corpus in
  `tests/eqp_v16.rs` (none may differ), views / FROM subqueries /
  EXISTS in `tests/join_order_v17.rs` under limits of their own,
  overflowing columns and tighter limits (7% / 45%) in the flatten
  corpus. Size: tiny 0, full +72 B, max +168 B, xl +2,400 B.

### Index strategies (leaf `multi_index`, in `xl`)

- The MULTI-INDEX OR (`whereLoopAddOr`): an OR term whose every branch
  has an index or rowid loop is a loop of its own, costed as the pin
  costs it (the branches may use the WHERE clause's other terms); when
  chosen each branch is planned again with the WHERE's pushed terms,
  read in turn, a row returned at the first branch it satisfies — the
  pin's rows, in its order, each once. One table, a join loop (the
  commuted copies' `INDEX 3`), LEFT JOIN, UPDATE and DELETE. EXPLAIN
  QUERY PLAN prints `MULTI-INDEX OR` / `INDEX n` trees.
- min() / max(): a lone `min(x)` / `max(x)` (no GROUP BY, HAVING or
  FILTER) is planned for x's order (NULLs last for min) and stops at
  the first row passing the WHERE, so the bare columns are the pin's;
  every loop prints `SEARCH`, a `f(DISTINCT)` the order delivers sorts
  nothing.
- Skip-scans of an index's leading columns when `sqlite_stat1` says
  each value repeats 18 or more times (`ANY(a) AND b=?`); the IN
  operator's statistics rule (an IN that costs more than the scan it
  saves is a filter); whereLoopInsert / whereLoopAdjustCost for one
  table's loops (`b = 2 AND c = 1` over an index on (b, c) uses both);
  whereCombineDisjuncts (`x < 5 OR x = 5` is also `x <= 5`); the pin's
  OR-to-IN rule (the first branch's column, then the commuted copies').
- EXPLAIN QUERY PLAN (ungated, `explain`): an uncorrelated IN
  subquery used as a filter shows its `CREATE BLOOM FILTER`; an
  aggregate query's DISTINCT shows its temp B-tree. With `join_order`:
  a join's WHERE subqueries are shown after the loop that computes
  them.
- Fixed (ungated, `expr_index`): an OR of equalities on one column
  became an IN probe even when the values' affinity differs from the
  column's (`x.c0 = y.c1 OR x.c0 = y.c2` with a TEXT `c0` and a REAL
  `c1` lost rows); the pin's `okToChngToIN` check is applied.
- Tests: `tests/multi_index_v17.rs`, `hipp-cli/tests/cli_v17_multi_index.rs`;
  `tests/eqp_v16.rs` and `tests/join_order_v17.rs` generate OR terms,
  IN subqueries and min() / max() and their limits are tighter.
  Size: xl +20,648 B (1,135,004 B); max +168 B; full 0; tiny 0.
- Review fixes: an OR term holding an explicit COLLATE (outside a
  subquery) is no MULTI-INDEX OR, IN or combined term, as on the pin
  (ungated for the IN); `x IN (v)` on a constant is the pin's `x = +v`
  equality (ungated); OR-to-IN and MULTI-INDEX OR branches take
  indexed expressions as keys (`a*2=14 OR a*2=4`, `t.a*2 = r.j`); the
  IN operator's Bloom filter is shown only for BINARY comparisons
  (ungated) and its own index or rowids read in place of the subquery
  print `USING INDEX i FOR IN-OPERATOR` / `USING ROWID SEARCH ON TABLE
  t FOR IN-OPERATOR`; every min() / max() loop prints SEARCH (FROM
  subqueries, CTEs, virtual tables; max() offers generate_series its
  DESC order) and `min(a+1)` is covered by an index on `a+1`;
  `sqlite_stat1`'s `unordered`, `sz=N` and `noskipscan` are read; a
  min() / max() over an IN probe on its argument folds every row forward (the pin's
  bare columns). Fixed on the way (ungated): `a = 'y' COLLATE NOCASE
  ORDER BY a` treated `a` as constant and returned rows out of order.
  Size: xl +6,040 B (1,156,732 B); max +816 B (1,047,868 B); full 0;
  tiny 0.

### Join ordering and automatic indexes (leaf `join_order`, in `xl`)

- Joins of tables, virtual tables and JSON table-valued functions are
  planned as the pin's `where.c` plans them (loop costs with
  prerequisites, the N-best path solver, sorting costs, LEFT / CROSS
  JOIN constraints, LEFT JOIN simplification, constant propagation):
  rows without ORDER BY come in the pin's order and EXPLAIN QUERY
  PLAN prints the pin's loops.
- Automatic indexes (PARTIAL when a term reads the table alone),
  built once per statement, and Bloom filters, built and consulted:
  before every automatic index and, with `sqlite_stat1`, before
  lookups that run more often than their table has rows.
- `sqlite_stat1` is read back at schema load and after ANALYZE.
- `FROM t, m WHERE t MATCH m.q`, `FROM generate_series(1, t.n), t` and
  `FROM json_each(t.j), t` run (they were refused).
- Fixed (ungated): the commuted copy of a join term kept the wrong
  collation, so a lookup through an index on the other column could
  lose rows under a NOCASE comparison; `,` in FROM is a plain inner
  join, not a CROSS JOIN.
- Tests: `tests/join_order_v17.rs`, `hipp-cli/tests/cli_v17_join_order.rs`.
  Size: xl +48,032 B (1,103,060 B); max +128 B; full +48 B; tiny 0.
- Review fixes: a GROUP BY a join (or a rowid scan) delivers in
  another column order emits its groups in loop order, as the pin's
  plan says; likely() / unlikely() / likelihood() and COLLATE around a
  WHERE term no longer hide it from the planner, and their probability
  is the pin's `truthProb`; the LEFT JOIN simplification sees through
  them and takes `x IS DISTINCT FROM NULL` as NOTNULL; the statistics
  held in a connection follow DDL as the pin's (DROP INDEX keeps the
  table's estimate, ALTER / VACUUM / a rolled-back schema change
  reload) and stat rows are decoded as `analysisLoader` does; UPDATE
  ... FROM is planned as a join (the pin's final table when several
  FROM rows match, automatic indexes); 64-source joins are planned;
  expression indexes cover SELECTs that read only their expressions,
  and BETWEEN with column bounds probes the bounds' table (the latter
  under `expr_index`);
  a table-valued argument past a CROSS JOIN is left out of the call as
  on the pin instead of being refused. Size: xl +11,400 B (1,114,356 B);
  max +448 B (1,046,892 B); full +192 B (506,672 B); tiny 0.

### FTS5 delete writes (leaf `fts5_delete`, in `xl`)

- `contentless_delete=1` tables: DELETE, UPDATE (every indexed
  column; UNINDEXED-only is a no-op, a subset is the pin's error)
  and INSERT OR REPLACE write tombstone hash pages and the
  structure's `nEntryTombstone` / `nPgTombstone` as the pin does
  (written at a hash rebuild and at the flush; tombstones count as
  automerge work and drive `deletemerge`).
- `secure-delete=1`: DELETE, UPDATE, OR REPLACE and the 'delete'
  command remove entries from the segments in place, byte for byte
  with the pin (`version` 5 and the cookie at the first one).
- Fixes on claimed fts5 paths (ungated, `fts5`): a row with no
  tokens counts into the next segment's `nEntry` across commits;
  `rowid IN (x)` is a one-row write (no statement-journal flush);
  `integrity-check` checks an external table's content only with
  rank 1; a bm25 of `0 / 0` is NULL; bm25 / snippet / ORDER BY
  rank on a row without `%_docsize`, or a table whose totals count
  no row, are the pin's corruption error; an UPDATE to a NULL
  rowid is "datatype mismatch".
- Review fixes: under secure-delete an entry a tombstone hides stays
  in place (the pin's iterator skips tombstoned rowids); a
  rolled-back `secure-delete` setting is forgotten when the pin would
  reparse its schema (ALTER TABLE, VACUUM, a rollback undoing a
  schema change, `writable_schema = RESET`); a contentless UPDATE
  with `rowid = '1'` on row 1 is not a move (and with
  `rowid = NULL` on row 0 is the pin's "datatype mismatch"); tombstone and
  secure-delete writes are linear in the rows a statement deletes
  (were quadratic); OR FAIL keeps an fts5 write's rows before the
  conflict and OR ROLLBACK ends the transaction (ungated, `fts5`:
  both acted as ABORT).
- `link.x`: the sizing demo's FLASH region is 2 MiB so `xl` links.
- Sizes: tiny 76,960 B (0), full 505,416 B (0), max 1,044,172 B
  (+832, the ungated fixes), xl 1,053,532 B (+10,192: the leaf,
  9,360 B, does not fit `max`'s remaining 4,404 B).

### Streamed rows (ungated, `v16` executor; cursors with `vtab`)

- A top-level SELECT returns its rows one `step` at a time: a
  statement failing on row N returns rows 1..N-1 first (as the pin
  and its shell do), LIMIT stops reading (`generate_series(1) LIMIT
  3` answers at once), OFFSET rows are not projected, LIMIT 0 reads
  nothing.
- Virtual-table cursors drive the join row by row
  (generate_series, the R*Tree search); an inner virtual table is
  filtered again per outer row. dbstat / fts5 / fts5vocab hand out
  the rows their filter computed.
- count / sum / total / avg / min / max without GROUP BY fold in
  constant memory: `count(*) FROM generate_series(1)` is 4294967295.
- `Config::max_vtab_rows` bounds only rows a statement holds
  (DISTINCT, GROUP BY, ORDER BY without LIMIT, and the materialising
  paths: subqueries, derived tables, compounds, RIGHT / FULL joins,
  window queries, write-statement sources); an ORDER BY with a LIMIT
  keeps only the rows it may return.
- Under `v16` the synchronous v0.4 query executor is retired (the
  async executor serves every top-level query).
- Sizes: tiny 76,960 B (0), full 505,416 B (+4,464), max 1,043,340 B
  (+7,824), xl 1,043,292 B (+7,776).
- Review fixes: an ORDER BY naming a result column (alias, ordinal,
  same expression) sorts on the returned value, so a `random()`
  column comes out sorted (every executor, ungated); an aggregate
  without GROUP BY drops its ORDER BY as the pin does (only its
  aggregates still run); recursive CTEs stream (an endless one read
  through a WHERE or join under a LIMIT with a doubling bound); a
  streamed join frees the JSON documents and full-text rows of each
  finished inner loop and row, and computes an inner fts5 / dbstat
  source that reads nothing to its left once; hipp-cli exits 1 after
  a stdin script with a failed statement or dot-command and skips
  the rest of the failing input chunk. Sizes on top of the FTS5
  delete unit: tiny 0, full 506,432 B (+1,016), max 1,045,676 B
  (+1,504), xl 1,055,028 B (+1,496); every ratchet at its measured
  figure.

## 0.16.0 — the SQLite-parity push (2026-11-05)

Closes as much of the gap with the pinned SQLite 3.54.1 as the size
budgets allow, under ADR 0001 (silent wrong answers fixed ungated, new
surface behind the `v16` rung or a leaf feature, the tiny profile never
grows) and ADR 0002 / 0003 (the `max` profile for the heavyweight
leaves). Every item is differential-tested against the live pin.

### Profiles

| profile | features | thumbv7em size | budget |
|---|---|---|---|
| tiny | `--no-default-features` | 76,960 B | 128 KiB |
| full | `full`: every rung + `params`, `math` | 500,952 B | 512 KiB |
| max | `max` = `full` + the leaves below | 1,035,516 B | 1 MiB |

`default = ["std", "max"]`, so the CLI and the tests build everything.

### New: the `v16` rung (in `full`)

- Query shape: LIMIT / OFFSET expressions, result-column aliases in
  WHERE / ON / GROUP BY / HAVING / ORDER BY, `x IN table`.
- `expr COLLATE name`, GLOB, LIKE ... ESCAPE, like() / glob().
- Bitwise operators, IS [NOT] DISTINCT FROM, postfix NOT NULL, row
  values.
- The scalar function library (printf / format, quote, char, unicode,
  zeroblob, randomblob, random, changes / last_insert_rowid, concat,
  concat_ws, octet_length, unhex, iif / if, sqlite_version, ...).
- Aggregates: string_agg, aggregate ORDER BY, FILTER, median and the
  percentile family.
- PRAGMA statements, `sqlite_schema` as a table, `pragma_*` table-valued
  functions.
- Executed views; WITH [RECURSIVE] CTEs before every statement and in
  subqueries.
- SAVEPOINT / RELEASE / ROLLBACK TO, VACUUM [INTO], REINDEX, ANALYZE.
- ALTER TABLE RENAME / RENAME COLUMN / DROP COLUMN, AUTOINCREMENT, TEMP
  tables / views / indexes, CREATE TABLE ... AS.
- The pin's parser and evaluator depth limits.
- INDEXED BY / NOT INDEXED, three-part column names, statements across
  TEMP and main.

### New: leaf features

- `params` (in `full`): bound parameters and the Statement bind API.
- `math` (in `full`): the SQL math functions over an in-crate libm.
- `window`: window functions, named windows, every frame kind.
- `triggers`: CREATE / DROP TRIGGER, the pin's firing order, INSTEAD OF.
- `foreign_keys`: enforcement, deferred keys, every action,
  `foreign_key_check`.
- `json`: the JSON / JSONB functions, `->` / `->>`, json_each / json_tree.
- `expr_index`: expression and partial indexes, and index-aware planning
  in the pin's row order.
- `without_rowid`: WITHOUT ROWID tables, byte-compatible.
- `utf16`: UTF-16 databases.
- `wal`: write-ahead logging (single process).
- `datetime`: the date and time functions over a `Config::clock` hook.
- `attach`: ATTACH / DETACH and super-journal commits.
- `autovacuum`: auto-vacuum and incremental-vacuum files.
- `vtab`: virtual tables, generate_series, dbstat.
- `rtree`: the R*Tree module.
- `fts5`: FTS5 full-text search, byte-compatible shadow tables.
- `explain`: EXPLAIN QUERY PLAN with the pin's rows and the CLI tree.

### Fixed (ungated: claimed paths that were silently wrong)

- RIGHT / FULL / NATURAL / USING joins (RIGHT used to parse as an alias),
  NULLS FIRST / LAST, ordinal / alias term rules, `NULL IN ()`.
- CHECK constraints, expression DEFAULTs, generated columns, STRICT,
  column COLLATE (all parsed and ignored before).
- Collations in comparisons, indexes, ORDER BY, GROUP BY, DISTINCT,
  compounds and min / max.
- Operator precedence, IS TRUE / FALSE, hex and digit-separator
  literals, aggregate scoping into subqueries.
- round() digits, lazy coalesce / iif, text functions; sum() overflow,
  compensated REAL sums, group_concat separators, DISTINCT argument
  counts.
- REAL-to-text rendering fitted to the pin; the UNION-with-LIMIT-1
  shortcut; `sqlite_*` names refused in CREATE; the shared table / view /
  index namespace; constraint-level ON CONFLICT clauses.
- Access-path choices that ordered rows unlike the pin (window functions,
  compound members, GROUP BY / DISTINCT over a permuted index, DISTINCT
  over the rowid, rowid IN lists, `IS NULL` on NOT NULL keys). The window
  and compound-member changes first introduced two wrong answers, fixed
  in the same release: a window query's outer ORDER BY on a column it
  does not select was ignored (the loop's index was taken as covering
  without that column), and a UNION read through the LIMIT 1 first-row
  shortcut (written, or a scalar / EXISTS subquery's own) returned
  another first row than the pin.

### Not included

No `sqlite3_*` C ABI (D3), no multi-process locking or shared `-shm`, no
query flattening, join reordering or automatic indexes in the planner
(EXPLAIN QUERY PLAN says so), no plain EXPLAIN bytecode listing, no
loadable extensions or application-defined SQL functions.
