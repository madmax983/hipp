# The xl profile

```toml
hipp = { git = "https://github.com/madmax983/hipp" }   # default features: std + xl
# no_std:
hipp = { git = "https://github.com/madmax983/hipp", default-features = false, features = ["xl"] }
```

**Budget:** 1.25 MiB of code on thumbv7em (ratchet 1,239,608 B). `no_std`.
It is the default profile.
**Example:** [`examples/xl.rs`](../../examples/xl.rs).

```bash
cargo run --example xl --no-default-features --features xl
```

xl is [max](max.md) plus the five leaves that do not fit max's 1 MiB
(ADR 0004):

| feature | adds |
|---|---|
| `planner` | SQLite's query planner past single-table access paths: cost-based join order (`wherePathSolver`), automatic indexes and Bloom filters, `sqlite_stat1` estimates, MULTI-INDEX OR, the min() / max() lookup, skip-scans, the IN operator's statistics rules, the subquery flattener, WHERE push-down, unused-column removal, EXISTS-to-join |
| `fts5_delete` | FTS5 deletes on `contentless_delete=1` tables (tombstone pages) and `secure-delete` |
| `temp_triggers` | TEMP triggers on main tables: bodies that write main, TEMP and attached tables, undone together, committed through one super-journal |
| `functions` | SQL functions the application defines: scalar, aggregate and window ones, in place of a built-in one if it likes, and the REGEXP operator |
| `locking` | several connections on one database file at once, in one process or many, SQLite's included: its file locks, its shared `-shm` wal-index, busy timeout and handler |

**The planner changes speed, never results.** Without it (in full and max)
joins run in FROM order, each table read by its own best access path. OR
terms filter a scan, `min()` / `max()` read the whole table, and subqueries
run as co-routines. Every query returns the same rows either way, in the
same order wherever SQL defines one. So this page shows the planner through
`EXPLAIN QUERY PLAN`, and checks the answers alongside. Every plan and
answer below was checked against real SQLite (3.53.1) on the same schema and
data, and matches.

The example builds a small star schema: 200 customers in four countries, 50
products, 2,000 orders, with indexes on `orders(customer)`, `orders(day)` and
`customer(country)`. Data comes from `generate_series`:

```sql
INSERT INTO orders (customer, product, qty, day)
  SELECT 1 + value % 200, 1 + value % 50, 1 + value % 5, '2026-01-' || printf('%02d', 1 + value % 28)
  FROM generate_series(1, 2000);
```

## Join ordering

FROM order is product, orders, customer, but the selective term is on
`customer.country`. The planner starts there and reaches `orders` through
its index on `customer`:

```text
sqlite> EXPLAIN QUERY PLAN SELECT p.name, sum(o.qty) FROM product p, orders o, customer c
         WHERE o.product = p.id AND o.customer = c.id AND c.country = 'no'
         GROUP BY p.name
`--SEARCH c USING COVERING INDEX customer_country (country=?)
`--SEARCH o USING INDEX orders_customer (customer=?)
`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)
`--USE TEMP B-TREE FOR GROUP BY
sqlite> SELECT count(*), sum(o.qty) FROM product p, orders o, customer c
         WHERE o.product = p.id AND o.customer = c.id AND c.country = 'no'
500|1500
```

Here scanning `orders` once and looking each product up by rowid is cheaper
than probing the unindexed `orders.product` for every product, so the
planner reverses the FROM order:

```text
sqlite> EXPLAIN QUERY PLAN SELECT p.name, o.qty FROM product p JOIN orders o ON o.product = p.id WHERE p.price > 480
`--SCAN o
`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)
sqlite> SELECT count(*) FROM product p JOIN orders o ON o.product = p.id WHERE p.price > 480
80
```

`CROSS JOIN` and `LEFT JOIN` constrain the order as they do in SQLite, and
LEFT JOINs that cannot produce NULL rows are simplified to inner joins.
Virtual tables and JSON table-valued functions join by their `xBestIndex`
costs.

## Automatic indexes and Bloom filters

`CROSS JOIN` pins `product` first. With no index on `orders.product`, the
planner builds a temporary covering index for the statement, plus a Bloom
filter that rejects probes that cannot match:

```text
sqlite> EXPLAIN QUERY PLAN SELECT count(*) FROM product p CROSS JOIN orders o WHERE o.product = p.id
`--SCAN p
`--BLOOM FILTER ON o (product=?)
`--SEARCH o USING AUTOMATIC COVERING INDEX (product=?)
sqlite> SELECT count(*) FROM product p CROSS JOIN orders o WHERE o.product = p.id
2000
```

When the WHERE constrains that table alone, the automatic index is partial.

## A VALUES list in a join

A multi-row `VALUES` in FROM is a source like a table: the planner places
it by cost, with an automatic index and a Bloom filter on either side, as
SQLite does with its `N-ROW VALUES CLAUSE`. Without an ORDER BY the rows
come in the join's order, here the list's:

```text
sqlite> EXPLAIN QUERY PLAN SELECT p.name, p.price FROM product p, (VALUES (7),(3),(5)) AS pick WHERE p.id = pick.column1
`--SCAN 3-ROW VALUES CLAUSE
`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)
sqlite> SELECT p.name, p.price FROM product p, (VALUES (7),(3),(5)) AS pick WHERE p.id = pick.column1
p7|70
p3|30
p5|50
sqlite> EXPLAIN QUERY PLAN SELECT count(*) FROM orders o, (VALUES (2),(4)) AS pick WHERE o.qty = pick.column1
`--SCAN 2-ROW VALUES CLAUSE
`--BLOOM FILTER ON o (qty=?)
`--SEARCH o USING AUTOMATIC COVERING INDEX (qty=?)
sqlite> SELECT count(*) FROM orders o, (VALUES (2),(4)) AS pick WHERE o.qty = pick.column1
800
```

Without the planner (full, max) the VALUES list is a co-routine read in
FROM order: the same rows, here in `product`'s order.

## A FROM subquery in a join

A FROM subquery the planner cannot flatten (an aggregate, a LIMIT, a
DISTINCT, a compound) joins where its row estimate places it, as SQLite
places it: SQLite's `nSelectRow`, which a LIMIT, a GROUP BY or an
aggregate bounds. Here the LIMIT makes the subquery the small side, so
it drives the join and the rows come in its order:

```text
sqlite> EXPLAIN QUERY PLAN SELECT p.name, top.n FROM product p, (SELECT product, sum(qty) AS n FROM orders GROUP BY product ORDER BY n DESC, product LIMIT 3) AS top WHERE p.id = top.product
|--CO-ROUTINE top
|  |--SCAN orders
|  |--USE TEMP B-TREE FOR GROUP BY
|  `--USE TEMP B-TREE FOR ORDER BY
|--SCAN top
`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)
sqlite> SELECT p.name, top.n FROM product p, (SELECT product, sum(qty) AS n FROM orders GROUP BY product ORDER BY n DESC, product LIMIT 3) AS top WHERE p.id = top.product
p5|200
p10|200
p15|200
```

A subquery read in full also delivers the reader's ORDER BY when its own
ORDER BY repeats it, so the join needs no sorter. Without the planner
(full, max) a FROM subquery is read in FROM order: the same rows, in
another order where no ORDER BY fixes one.

## MULTI-INDEX OR and the min() / max() lookup

```text
sqlite> EXPLAIN QUERY PLAN SELECT id FROM orders WHERE customer = 7 OR day = '2026-01-05'
`--MULTI-INDEX OR
`--INDEX 1
`--SEARCH orders USING INDEX orders_customer (customer=?)
`--INDEX 2
`--SEARCH orders USING INDEX orders_day (day=?)
sqlite> SELECT count(*) FROM orders WHERE customer = 7 OR day = '2026-01-05'
82
sqlite> EXPLAIN QUERY PLAN SELECT max(day) FROM orders
`--SEARCH orders USING COVERING INDEX orders_day
sqlite> SELECT min(day), max(day) FROM orders
2026-01-01|2026-01-28
```

Each OR branch is read through its own index, and a row matching both
branches is returned once. A lone `max(x)` reads one entry from the end of
`x`'s index.

## ANALYZE and skip-scans

```sql
CREATE TABLE reading (sensor INTEGER, at INTEGER, v REAL);
CREATE INDEX reading_sensor_at ON reading(sensor, at);
INSERT INTO reading SELECT value % 3, value, value * 0.5 FROM generate_series(1, 3000);
ANALYZE;
```

```text
sqlite> SELECT stat FROM sqlite_stat1 WHERE idx = 'reading_sensor_at'
3000 1000 1
sqlite> EXPLAIN QUERY PLAN SELECT v FROM reading WHERE at = 1500
`--SEARCH reading USING INDEX reading_sensor_at (ANY(sensor) AND at=?)
sqlite> SELECT v FROM reading WHERE at = 1500
750.0
```

`sqlite_stat1` shows that `sensor` has only 3 values, so the planner
skip-scans the index (one seek per sensor) instead of scanning the table.
Statistics are read at schema load and again after `ANALYZE`.

## Flattening, push-down, EXISTS-to-join

A FROM subquery, view or CTE is merged into the query that reads it, so the
outer WHERE reaches the base table's index:

```sql
CREATE VIEW big_orders AS SELECT * FROM orders WHERE qty >= 4;
```

```text
sqlite> EXPLAIN QUERY PLAN SELECT id FROM big_orders WHERE customer = 9
`--SEARCH orders USING INDEX orders_customer (customer=?)
sqlite> SELECT count(*) FROM big_orders WHERE customer = 9
10
```

An aggregate subquery cannot be merged. The outer WHERE term is pushed down
into it, ahead of its GROUP BY:

```text
sqlite> EXPLAIN QUERY PLAN SELECT * FROM (SELECT customer, sum(qty) AS n FROM orders GROUP BY customer) WHERE customer = 9
`--CO-ROUTINE (subquery-1)
`--SEARCH orders USING INDEX orders_customer (customer=?)
`--SCAN (subquery-1)
sqlite> SELECT * FROM (SELECT customer, sum(qty) AS n FROM orders GROUP BY customer) WHERE customer = 9
9|40
```

A correlated EXISTS runs as a semi-join loop that stops at its first match:

```text
sqlite> EXPLAIN QUERY PLAN SELECT name FROM customer c WHERE country = 'se' AND EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id AND o.qty = 5)
`--SEARCH c USING INDEX customer_country (country=?)
`--SEARCH o EXISTS USING INDEX orders_customer (customer=?)
sqlite> SELECT count(*) FROM customer c WHERE country = 'se' AND EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id AND o.qty = 5)
10
```

Also part of `planner`: dropping a materialised subquery's result columns
that its reader never uses, and EXPLAIN QUERY PLAN's lines for foreign-key
child scans of a parent DELETE / UPDATE.

## Compound merges

A compound SELECT with an ORDER BY (or a UNION, INTERSECT or EXCEPT) is a
merge, as in SQLite: each side is read in the order that serves the ORDER
BY, and the merge stops at the LIMIT, so a row it never reaches is never
computed. A failing row ends the statement after the rows before it.

```sql
CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT);
INSERT INTO people (email) VALUES ('Ann@X.io'), ('bob@y.io'), ('CAT@z.io');
CREATE UNIQUE INDEX people_email_lower ON people(lower(email));
```

```text
sqlite> SELECT lower(email), abs(-9223372036854775805 - id) FROM people
   ...>   UNION SELECT 'zz', 0 ORDER BY 1 LIMIT 1
ann@x.io|9223372036854775806
```

CAT's row (`id` 3) would overflow; the merge stops before it. A chain of
more than three cores joined by one UNION or UNION ALL is merged as two
halves (SQLite's balanced merge), which EXPLAIN QUERY PLAN shows.

## FTS5 deletes (`fts5_delete`)

A contentless FTS5 table stores only the index, not the text. With
`contentless_delete=1`, its rows can still be deleted (as tombstone pages,
in SQLite's format):

```sql
CREATE VIRTUAL TABLE notes USING fts5(body, content = '', contentless_delete = 1);
INSERT INTO notes (rowid, body) VALUES (1, 'buy milk'), (2, 'call mum'), (3, 'buy stamps');
DELETE FROM notes WHERE rowid = 1;
```

```text
sqlite> SELECT rowid FROM notes WHERE notes MATCH 'buy'
3
```

`secure-delete` removes a deleted row's entries from the index segments in
place, so no trace of it remains in the file:

```sql
CREATE VIRTUAL TABLE secrets USING fts5(body);
INSERT INTO secrets(secrets, rank) VALUES ('secure-delete', 1);
INSERT INTO secrets (rowid, body) VALUES (1, 'password hunter2'), (2, 'nothing here');
DELETE FROM secrets WHERE rowid = 1;
INSERT INTO secrets(secrets) VALUES ('integrity-check');
```

```text
sqlite> SELECT count(*) FROM secrets WHERE secrets MATCH 'hunter2'
0
sqlite> PRAGMA integrity_check
ok
```

Without `fts5_delete`, those writes are refused.

## TEMP triggers on main tables (`temp_triggers`)

A TEMP trigger on a main table may write an attached file (here
`archive`, attached as in [max](max.md#attach--detach-attach)), main, or a
TEMP table. It runs inside the statement that fires it, so a failing
statement is undone in every file it wrote:

```sql
ATTACH DATABASE 'archive.db' AS archive;
CREATE TABLE todo (id INTEGER PRIMARY KEY, item TEXT);
INSERT INTO todo (item) VALUES ('pen'), ('ink'), ('map');
CREATE TABLE archive.gone (item TEXT);
CREATE TEMP TRIGGER keep_gone AFTER DELETE ON todo BEGIN
  INSERT INTO archive.gone VALUES (OLD.item);
  SELECT RAISE(ABORT, 'maps stay') WHERE OLD.item = 'map'; END;
DELETE FROM todo WHERE item <> 'map';
```

```text
sqlite> SELECT item FROM archive.gone
pen
ink
sqlite> DELETE FROM todo
Error: Schema { kind: RaiseAbort }
sqlite> SELECT (SELECT count(*) FROM todo), (SELECT count(*) FROM archive.gone)
1|2
```

Such a trigger fires before the table's own triggers, in creation order,
and only TEMP triggers may name a schema-qualified write target, as in
SQLite. An autocommit statement whose trigger writes several files commits
them through one super-journal.

Still refused (`Error::Unsupported`), where SQLite answers: a TEMP trigger
on an attached table or on a main view, a TEMP trigger on a TEMP table
whose body writes another database, and `ALTER TABLE` RENAME, RENAME
COLUMN or DROP COLUMN of a main table that has TEMP triggers (ADD COLUMN
works). Without `temp_triggers` (in max) any TEMP trigger on a main table
is refused.

## Application-defined functions (`functions`)

The application defines `initials(name)`, a deterministic scalar function,
`regexp(pattern, text)`, which the REGEXP operator calls, and `product(x)`, an
aggregate that also runs over a window. The
[usage guide](../GUIDE.md#your-own-sql-functions-feature-functions) shows
the Rust side:

```sql
CREATE TABLE author (id INTEGER PRIMARY KEY, name TEXT, books INTEGER);
INSERT INTO author (name, books) VALUES ('Ursula Le Guin', 3), ('Iain Banks', 5), ('Octavia Butler', 4);
CREATE INDEX author_initials ON author(initials(name));
```

```text
sqlite> SELECT initials(name) FROM author ORDER BY id
ULG
IB
OB
sqlite> EXPLAIN QUERY PLAN SELECT name FROM author WHERE initials(name) = 'IB'
`--SEARCH author USING INDEX author_initials (<expr>=?)
sqlite> SELECT name FROM author WHERE initials(name) = 'IB'
Iain Banks
sqlite> SELECT name FROM author WHERE name REGEXP '^O'
Octavia Butler
sqlite> SELECT product(books) FROM author
60
sqlite> SELECT product(books) OVER (ORDER BY id ROWS 1 PRECEDING) FROM author
3
15
20
```

Lookup, argument counts, flags and error messages follow SQLite. Without
`functions` (in max) only the built-in functions exist, and REGEXP is a
syntax error.

## Several connections on one database (`locking`)

Any number of connections may have one database open: in this process, in
others, and SQLite's own (the `sqlite3` shell, Python, an application). They
take the same locks at the same bytes SQLite does
([ADR 0012](../adr/0012-sqlite-file-locks.md)). One writes at a time, and
the others go on reading:

```text
b> SELECT n FROM stock
5
a> BEGIN IMMEDIATE
a> UPDATE stock SET n = 4
b> SELECT n FROM stock
5
b> UPDATE stock SET n = 0
Error: DatabaseBusy
a> COMMIT
b> SELECT n FROM stock
4
```

In rollback mode a commit waits until nobody reads. In WAL mode it does not,
and a reader inside a transaction keeps its snapshot:

```text
a> PRAGMA journal_mode = WAL
wal
b> BEGIN
b> SELECT n FROM stock
4
a> UPDATE stock SET n = 3
b> SELECT n FROM stock
4
b> COMMIT
b> SELECT n FROM stock
3
```

- **Waiting.** A held lock fails at once with `DatabaseBusy`, unless
  `PRAGMA busy_timeout = ms`, `Connection::set_busy_timeout` or
  `Connection::set_busy_handler` says otherwise. The waits are SQLite's (1,
  2, 5, 10 ... 100 ms). See [the guide](../GUIDE.md#sharing-a-database-feature-locking).
- **Changes elsewhere** are seen at the next statement: rows, schema, journal
  mode. `PRAGMA data_version` counts them.
- **Crashes.** A killed process loses its locks. The next connection rolls
  its journal back or recovers its log.
- **ATTACH** may name one file twice, or the main file. Each name is a
  connection of its own, as in SQLite.
- **`locking_mode = EXCLUSIVE`** really keeps the others out, and in WAL mode
  runs without a `-shm`.
- `PRAGMA wal_checkpoint` reports in its first column that somebody was in
  the way.

The storage has to offer locks (`Storage::locks`). `FileStorage` does on
Linux, Android, macOS and Windows, and `MemStorage::connect` does in memory.
Other storage, and builds without `locking`, allow one connection per file,
as in [max](max.md#write-ahead-logging-wal).

## Known differences

With `locking`, `PRAGMA journal_mode` reads the file, so it answers the mode
another connection has just set, where SQLite may answer the one it last saw.
A read transaction that cannot become a write one because its snapshot is old
fails with plain `DatabaseBusy` (`SQLITE_BUSY`, not the extended
`SQLITE_BUSY_SNAPSHOT`). If another connection changes an *attached*
database's schema between `prepare` and the first `step`, the step fails with
`Schema { kind: SchemaChanged }` and the statement must be prepared again.
SQLite prepares it again by itself, as hipp does for main.

A deterministic function called with constants runs once per row, where
SQLite runs it once per statement. A GROUP BY term, or the argument of a
min() / max(), may be computed twice for a row. Only a function that counts
its calls can tell.

xl's plans follow SQLite 3.54.1's planner. Remaining differences are listed
in [`STATUS.md`](../../STATUS.md) under each unit's "Still open".

A query on one table whose rowid, or every key of a UNIQUE index, is
fixed by `=` takes SQLite's one-row shortcut, as in SQLite. With an index
on an expression that loop is not covering: `SELECT id FROM users WHERE
lower(email) = ?` over a UNIQUE index on `lower(email)` prints `USING
INDEX`, while a range on that index prints `USING COVERING INDEX`.
