# The xl profile

```toml
hipp = { git = "https://github.com/madmax983/hipp" }   # default features: std + xl
# no_std:
hipp = { git = "https://github.com/madmax983/hipp", default-features = false, features = ["xl"] }
```

**Budget:** 1.5 MiB of code on thumbv7em (ratchet 1,555,732 B). `no_std`.
It is the default profile.
**Example:** [`examples/xl.rs`](../../examples/xl.rs).

```bash
cargo run --example xl --no-default-features --features xl
```

xl is [max](max.md) plus the leaves that do not fit max's 1 MiB
(ADR 0004):

| feature | adds |
|---|---|
| `planner` | SQLite's query planner past single-table access paths: cost-based join order (`wherePathSolver`), automatic indexes and Bloom filters, `sqlite_stat1` estimates, MULTI-INDEX OR, the min() / max() lookup, skip-scans, the IN operator's statistics rules, the subquery flattener, WHERE push-down, unused-column removal, EXISTS-to-join |
| `fts5_delete` | FTS5 deletes on `contentless_delete=1` tables (tombstone pages) and `secure-delete` |
| `fts5_options` | FTS5's `locale`, `tokendata` and `contentless_unindexed` table options, `fts5_locale()`, `fts5_get_locale()`, `fts5_insttoken()` |
| `fts4` | FTS3 and FTS4 full-text search, with SQLite's shadow tables, plus the `fts4aux` and `fts3tokenize` modules |
| `temp_triggers` | TEMP triggers on tables and views of any database: bodies that write main, TEMP and attached tables, undone together, committed through one super-journal; `ALTER TABLE` rewrites TEMP triggers and views |
| `attach_index` | index and rowid access into other databases from a write of an attached or TEMP table |
| `pragma_tables` | the `pragma_*` functions as table sources: joined to other tables, `arg` and `schema` as hidden columns, `pragma_foreign_key_check` and `temp.pragma_*` |
| `pragma_settings` | the settings pragmas max refuses: `trusted_schema`, `count_changes`, `reverse_unordered_selects`, `automatic_index`, `legacy_alter_table`, `full_column_names` / `short_column_names`, `default_cache_size` and the stored-only ones |
| `nested_from` | parenthesised joins in a FROM clause: `a LEFT JOIN (b JOIN c USING (id)) ON ...`, `(a, b)`, `(t) AS x`, nested to any depth; aggregates and window calls in `UPDATE ... FROM` values |
| `json_constraints` | `FROM json_each WHERE json = X`: the JSON table-valued functions take their arguments from constraints on their hidden columns |
| `error_text` | SQLite's full error messages and error offsets, for every error (max names only missing and duplicate objects and failed constraints) |
| `functions` | SQL functions the application defines: scalar, aggregate and window ones, in place of a built-in one if it likes, the REGEXP operator, and collating sequences |
| `locking` | several connections on one database file at once, in one process or many, SQLite's included: its file locks, its shared `-shm` wal-index, busy timeout and handler |
| `alter_constraints` | `ALTER TABLE` adding and dropping NOT NULL and CHECK constraints |
| `vtab_db` | virtual tables (R*Tree, FTS, dbstat, vocabularies) in the TEMP database and in attached ones |
| `vtab_alter` | renaming a virtual table that views or triggers name |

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

## RIGHT and FULL joins

Their tables are ordered and indexed too, under SQLite's rules: a table
left of the join, or on its right side, is searched by its own ON terms.
The rows of the right side that matched nothing are read last, in a loop
of their own that uses the WHERE clause's index:

```text
sqlite> EXPLAIN QUERY PLAN SELECT c.name, o.id FROM orders o RIGHT JOIN customer c ON o.customer = c.id AND o.qty > 4 WHERE c.country = 'no'
`--SCAN o
`--SEARCH c USING INTEGER PRIMARY KEY (rowid=?)
`--RIGHT-JOIN customer
   `--SEARCH c USING INDEX customer_country (country=?)
```

A WHERE term that rejects the NULL rows makes the join an inner one (a
FULL JOIN a LEFT, RIGHT or inner one), which frees its order:

```text
sqlite> EXPLAIN QUERY PLAN SELECT o.id, c.name FROM orders o RIGHT JOIN customer c ON o.customer = c.id WHERE o.day = '2026-01-05'
`--SEARCH o USING INDEX orders_day (day=?)
`--SEARCH c USING INTEGER PRIMARY KEY (rowid=?)
```

A FROM subquery or view left of the join, or after it, is merged as below;
one that is the right side is materialized.

## Index choices on one table

A WITHOUT ROWID table's secondary index ends with the PRIMARY KEY columns,
and a search goes on through them. `tag` has `PRIMARY KEY (product, label)`
and an index on `weight` alone:

```text
sqlite> EXPLAIN QUERY PLAN SELECT label FROM tag WHERE weight = 3 AND product > 40
`--SEARCH tag USING COVERING INDEX tag_weight (weight=? AND product>?)
sqlite> SELECT count(*) FROM tag WHERE weight = 3 AND product > 40
12
```

A column that equals a searched one is searched too, in UPDATE and DELETE
as well. `orders` has no index on `product`:

```text
sqlite> EXPLAIN QUERY PLAN SELECT id FROM orders WHERE product = 7 AND customer = product
`--SEARCH orders USING INDEX orders_customer (customer=?)
sqlite> SELECT count(*) FROM orders WHERE product = 7 AND customer = product
10
```

A DISTINCT over rows that a UNIQUE key already tells apart needs no
temporary b-tree.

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

A UNION ALL subquery, view or CTE is merged too: the query that reads it
runs once per arm, each arm with its own access path (SQLite's flattening
rule 17):

```sql
CREATE VIEW names AS SELECT id, name FROM customer UNION ALL SELECT id, name FROM product;
```

```text
sqlite> EXPLAIN QUERY PLAN SELECT name FROM names WHERE id = 7
`--COMPOUND QUERY
`--LEFT-MOST SUBQUERY
`--SEARCH customer USING INTEGER PRIMARY KEY (rowid=?)
`--UNION ALL
`--SEARCH product USING INTEGER PRIMARY KEY (rowid=?)
sqlite> SELECT name FROM names WHERE id = 7
c7
p7
```

A materialized subquery is stored in its own ORDER BY, and is read
backwards when the reader wants the reverse, with no sorter:

```text
sqlite> EXPLAIN QUERY PLAN WITH early AS MATERIALIZED (SELECT id, day FROM orders ORDER BY id LIMIT 3) SELECT id FROM early ORDER BY id DESC
|--MATERIALIZE early
|  `--SCAN orders
`--SCAN early
sqlite> WITH early AS MATERIALIZED (SELECT id, day FROM orders ORDER BY id LIMIT 3) SELECT id FROM early ORDER BY id DESC
3
2
1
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

## FTS5 options (`fts5_options`)

With `locale=1`, a value may carry the locale its tokenizer is to use
(SQLite's own tokenizers ignore it, but it is stored and read back). A
contentless table with `contentless_unindexed=1` keeps the values of its
UNINDEXED columns:

```sql
CREATE VIRTUAL TABLE pages USING fts5(title, locale=1);
INSERT INTO pages VALUES (fts5_locale('en_US', 'hello world')), ('bonjour');
CREATE VIRTUAL TABLE feed USING fts5(body, url UNINDEXED, content='', contentless_unindexed=1);
INSERT INTO feed (rowid, body, url) VALUES (1, 'new release', 'https://example.org/1');
```

```text
sqlite> SELECT title, fts5_get_locale(pages, 0) FROM pages WHERE pages MATCH 'hello'
hello world|en_US
sqlite> SELECT url, body IS NULL FROM feed WHERE feed MATCH 'release'
https://example.org/1|1
```

`tokendata=1` and `fts5_insttoken()` are accepted too, for files and
queries that use them. Without `fts5_options`, such a table's options are
refused.

## Renaming virtual tables (`vtab_alter`)

`ALTER TABLE ... RENAME TO` on an R*Tree or FTS table rewrites the views,
triggers and foreign keys that name it, as for an ordinary table:

```sql
CREATE VIEW titles AS SELECT title FROM pages;
ALTER TABLE pages RENAME TO articles;
```

```text
sqlite> SELECT sql FROM sqlite_schema WHERE name = 'titles'
CREATE VIEW titles AS SELECT title FROM "articles"
```

Without `vtab_alter` (in max), the rename is refused while the schema has
any view or trigger. TEMP views and triggers are rewritten too.

## Virtual tables in TEMP and attached databases (`vtab_db`)

Every module works in every database, and one statement may join them:

```sql
ATTACH DATABASE ':memory:' AS shelf;
CREATE VIRTUAL TABLE shelf.memos USING fts5(body);
INSERT INTO shelf.memos VALUES ('buy milk'), ('call mum');
CREATE VIRTUAL TABLE temp.spots USING rtree(id, x0, x1);
INSERT INTO temp.spots VALUES (1, 0, 5), (2, 6, 9);
```

```text
sqlite> SELECT body FROM shelf.memos WHERE memos MATCH 'milk'
buy milk
sqlite> SELECT m.body FROM spots s JOIN shelf.memos m ON m.rowid = s.id WHERE s.x1 >= 6
call mum
```

A TEMP `fts5vocab` or `fts4aux` table can name a table of another database
(`fts5vocab(shelf, memos, row)`). Without `vtab_db`, `CREATE VIRTUAL TABLE`
outside main is refused.

## FTS3 and FTS4 full-text search (`fts4`)

The older full-text modules, for files that already use them (new tables
are better served by [FTS5](max.md#fts5-full-text-search-fts5)):

```sql
CREATE VIRTUAL TABLE mail USING fts4(subject, body, tokenize=porter);
INSERT INTO mail (docid, subject, body) VALUES
  (1, 'database software', 'installing the new database'),
  (2, 'lunch', 'the database people are eating'),
  (3, 'release notes', 'a new release of the software');
```

```text
sqlite> SELECT docid, subject FROM mail WHERE mail MATCH 'install* OR subject:lunch'
1|database software
2|lunch
sqlite> SELECT docid, snippet(mail, '[', ']', '...') FROM mail WHERE mail MATCH 'new NEAR/2 releases'
3|a [new] [release] of the software
sqlite> SELECT docid, offsets(mail), hex(matchinfo(mail, 'pcn')) FROM mail WHERE mail MATCH 'lunch'
2|0 0 0 5|010000000200000003000000
```

`docid` is the rowid. The table options are `tokenize=` (`simple`,
`porter`, `unicode61`), `prefix=`, `order=`, `content=` (an external table,
or empty for none), `languageid=`, `notindexed=`, `matchinfo=fts3` and
`compress=` / `uncompress=`. Queries take the enhanced syntax (phrases,
`prefix*`, `^`, `column:`, `NEAR/n`, AND / OR / NOT, parentheses).
`snippet()`, `offsets()`, `matchinfo()` and `optimize()` work, and so do the
special INSERT commands (`'optimize'`, `'rebuild'`, `'integrity-check'`,
`'merge=X,Y'`, `'automerge=N'`).

`fts4aux` lists an index's terms, and `fts3tokenize` runs a tokenizer:

```text
sqlite> CREATE VIRTUAL TABLE terms USING fts4aux(mail)
sqlite> SELECT term, documents, occurrences FROM terms WHERE col = '*' AND term BETWEEN 'd' AND 'l'
databas|2|3
eat|1|1
instal|1|1
sqlite> SELECT token, start, end FROM fts3tokenize WHERE input = 'Full text'
full|0|4
text|5|9
```

The shadow tables are byte-compatible with SQLite's, so either engine can
write the same file in turn. Not built: the `icu` tokenizer (the pinned
SQLite lacks it too) and custom tokenizers registered from C. Without `fts4`, a file holding such a table opens, and statements
that touch the table are refused ("no such module").

## TEMP triggers across databases (`temp_triggers`)

A TEMP trigger may be on a table or view of any database, and its body may
read and write every database. This one is on a main table and writes an
attached file (here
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

`ALTER TABLE` rewrites the TEMP triggers and TEMP views that name the
table, in whichever database it is, as SQLite does. A trigger on the
attached table fires there too:

```sql
ALTER TABLE todo RENAME TO tasks;
ALTER TABLE archive.gone RENAME COLUMN item TO label;
CREATE TEMP TRIGGER put_back AFTER DELETE ON archive.gone BEGIN
  INSERT INTO main.tasks (item) VALUES (OLD.label); END;
DELETE FROM archive.gone WHERE label = 'ink';
DELETE FROM tasks WHERE item = 'pen';
```

```text
sqlite> SELECT item FROM tasks
map
ink
sqlite> SELECT label FROM archive.gone
pen
sqlite> SELECT tbl_name FROM sqlite_temp_master
tasks
gone
```

The rules are SQLite's:

- TEMP triggers fire before the table's own triggers. With a few of them
  that is creation order; from the fifth on it follows SQLite's hash
  table.
- A `RETURNING` clause is computed after the TEMP triggers and before the
  table's own.
- Only TEMP triggers may name a schema-qualified write target.
- An autocommit statement whose trigger writes several files commits them
  through one super-journal.
- `ALTER TABLE ... RENAME` fails when a TEMP trigger's statement writes a
  table of the same name in another database, and most renames of a TEMP
  table's column fail while a TEMP trigger reads it.

Without `temp_triggers` (in max), a TEMP trigger that is on, or writes,
another database's table is refused (`Error::Unsupported`).

## Hidden columns of `json_each` (`json_constraints`)

`json_each`, `json_tree` and their `jsonb_` forms have two hidden columns,
`json` and `root`. An equality (or `IN` list) on one of them in WHERE, ON or
USING gives the call the argument it left out:

```sql
CREATE TABLE note (id INTEGER PRIMARY KEY, tags TEXT);
INSERT INTO note (tags) VALUES ('["red","big"]'), ('["blue"]');
```

```text
sqlite> SELECT note.id, value FROM note JOIN json_each ON json = tags
1|red
1|big
2|blue
sqlite> SELECT fullkey, value FROM json_each WHERE json = '{"a":[5,6]}' AND root = '$.a'
$.a[0]|5
$.a[1]|6
```

Without a constraint on `json` there are no rows, as on SQLite. Still
refused (`Error::Unsupported`), where SQLite answers: a constraint on the
hidden columns of a FROM subquery or view that shows them (`SELECT value
FROM (SELECT json, value FROM json_each) WHERE json = X`), and a `root`
constraint in the ON clause of a RIGHT or FULL join whose call has its JSON
argument. Without `json_constraints` (in max) all of them are refused.

## Parenthesised joins (`nested_from`)

Parentheses in a FROM clause join what is inside them first. Here the
LEFT JOIN keeps a customer without a shipped order, which `customer LEFT
JOIN orders ... JOIN shipment ...` would drop:

```sql
CREATE TABLE shipment (order_id INTEGER PRIMARY KEY, carrier TEXT);
INSERT INTO shipment VALUES (199, 'post'), (399, 'rail'), (1, 'post');
```

```text
sqlite> SELECT c.name, o.id, s.carrier FROM customer c
         LEFT JOIN (orders o JOIN shipment s ON s.order_id = o.id) ON o.customer = c.id
         WHERE c.id IN (2, 3, 200) ORDER BY c.id, o.id
c2|1|post
c3||
c200|199|post
c200|399|rail
sqlite> SELECT * FROM (shipment s JOIN orders o ON o.id = s.order_id) AS q WHERE q.carrier = 'rail'
399|rail|399|200|50|5|2026-01-08
```

The tables inside stay reachable by their own names (`o.id`), and by the
alias after the parentheses when there is one (`q.carrier`, though not
`q.*`, which SQLite refuses too). `*` shows their columns, and a USING or NATURAL column once, as without the
parentheses. Without `nested_from` (in max) a parenthesis in a FROM clause
may hold only a SELECT, VALUES or WITH; a join in one is a parse error.

The same feature lets the values of an `UPDATE ... FROM` aggregate. The
joined rows then make one row, as in a SELECT without GROUP BY, so one row
of the table changes: the one the maximum (or minimum) came from, or the
last one read for the other aggregates:

```text
sqlite> UPDATE shipment SET carrier = 'latest, ' || max(o.id) FROM orders o WHERE o.id = order_id
sqlite> SELECT * FROM shipment
1|post
199|post
399|latest, 399
```

Without `nested_from` that is "misuse of aggregate", as it is in every
profile without a FROM clause.

## Pragma functions as tables (`pragma_tables`)

A `pragma_*` function reads its argument from another table of the query,
from a call argument, or from a term on its hidden `arg` column:

```sql
CREATE TABLE writer (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE book (id INTEGER PRIMARY KEY, title TEXT, writer REFERENCES writer);
INSERT INTO book VALUES (1, 'Dune', 9);
```

```text
sqlite> SELECT m.name, group_concat(c.name) FROM sqlite_schema m JOIN pragma_table_info(m.name) c WHERE m.name IN ('writer', 'book') GROUP BY m.name
book|id,title,writer
writer|id,name
sqlite> SELECT name FROM pragma_table_info WHERE arg = 'writer'
id
name
sqlite> SELECT "table", parent FROM pragma_foreign_key_check
book|writer
```

A write of an attached or TEMP table may read them too, and `dbstat` (leaf
`temp_triggers`). They answer for the whole connection, not for the
database written:

```sql
CREATE TEMP TABLE width (tab TEXT, n INT);
INSERT INTO width (tab) VALUES ('writer'), ('book');
UPDATE width SET n = (SELECT count(*) FROM pragma_table_info(width.tab));
```

```text
sqlite> SELECT * FROM width
writer|2
book|3
```

Without `pragma_tables` (in max) a pragma function takes constant arguments
only, and such a write refuses one that another database answers.

## Settings pragmas (`pragma_settings`)

`trusted_schema` off refuses a view, trigger, CHECK or DEFAULT that uses a
function or virtual table SQLite does not mark innocuous, or an
application's function registered without `INNOCUOUS`. `dbstat` is
refused there whatever the setting. The library starts with it on and the
CLI with it off, as SQLite's do:

```sql
CREATE VIEW writer_columns AS SELECT name FROM pragma_table_info('writer');
```

```text
sqlite> SELECT * FROM writer_columns
id
name
sqlite> PRAGMA trusted_schema = OFF
sqlite> SELECT * FROM writer_columns
Error: Schema { kind: UnsafeVirtualTable }
```

`count_changes` makes a top-level INSERT, UPDATE or DELETE return its row
count, and `reverse_unordered_selects` turns every loop round that no ORDER
BY fixes, to find queries that rely on an order they never asked for:

```text
sqlite> PRAGMA count_changes = ON
sqlite> INSERT INTO writer VALUES (1, 'Ann'), (2, 'Bob')
2
sqlite> PRAGMA count_changes = OFF
sqlite> PRAGMA reverse_unordered_selects = ON
sqlite> SELECT name FROM writer
Bob
Ann
```

`automatic_index` off plans no automatic index. `legacy_alter_table` leaves
other objects' text alone when a table is renamed. `full_column_names` and
`short_column_names` name result columns. `default_cache_size` is stored in
the file header.

These are stored and reported as SQLite reports them, but change nothing in
hipp: `cache_spill`, `checkpoint_fullfsync`, `empty_result_callbacks`,
`fullfsync`, `hard_heap_limit`, `read_uncommitted`, `soft_heap_limit`,
`temp_store_directory` (TEMP databases are in memory) and `threads`
(always 0). The heap limits do not limit the heap: use the limits in
`Config`. They are per connection here, and per process in SQLite.

## Index access across databases (`attach_index`)

A write of an attached or TEMP table may read main (or any other attached
database). xl plans that read with the indexes, rowids and statistics of
the database it is in, as SQLite does, and reads only the pages the plan
visits:

```sql
CREATE TABLE price (sku INTEGER PRIMARY KEY, name TEXT, cents INT);
CREATE INDEX price_name ON price(name);
INSERT INTO price VALUES (1, 'pen', 120), (2, 'ink', 450), (3, 'map', 900);
ATTACH DATABASE 'orders.db' AS sales;
CREATE TABLE sales.line (id INTEGER PRIMARY KEY, item TEXT, cents INT);
INSERT INTO sales.line (item) VALUES ('map'), ('pen');
```

```text
sqlite> EXPLAIN QUERY PLAN UPDATE sales.line SET cents = (SELECT cents FROM price WHERE name = line.item)
|--SCAN sales.line
`--CORRELATED SCALAR SUBQUERY 1
   `--SEARCH price USING INDEX price_name (name=?)
sqlite> UPDATE sales.line SET cents = (SELECT cents FROM price WHERE name = line.item)
sqlite> SELECT item, cents FROM sales.line
map|900
pen|120
```

Without `attach_index` (in max) each such table is read whole, in rowid or
key order, before the write runs. The values are the same, but an
`INSERT ... SELECT` without ORDER BY can give its rows rowids in another
order than SQLite, and `EXPLAIN QUERY PLAN` shows a SCAN. Queries that only
read (`SELECT ... FROM sales.line`) seek into other databases in both
profiles.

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

The application can also define a collating sequence. Here `by_number`
compares the digits of two strings as a number:

```sql
CREATE TABLE release (tag TEXT COLLATE by_number UNIQUE);
INSERT INTO release VALUES ('v10'), ('v9'), ('v100');
```

```text
sqlite> SELECT tag FROM release ORDER BY tag
v9
v10
v100
sqlite> SELECT tag FROM release WHERE tag > 'v9'
v10
v100
```

Without `by_number` (another program opens the file, say) the table can still
be read. Only what compares by the collation fails:

```text
sqlite> SELECT tag FROM release
v10
v9
v100
sqlite> SELECT tag FROM release ORDER BY tag
Error: no such collation sequence: by_number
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

## Error messages (`error_text`)

`Connection::error_message()` and `error_offset()` answer as
`sqlite3_errmsg()` and `sqlite3_error_offset()` do. max gives the full text
for missing and duplicate names and for UNIQUE, NOT NULL and CHECK failures;
xl gives it for the rest too, and names an object's database as SQLite does.

```text
sqlite> INSERT INTO pair VALUES (1)
Error: table pair has 2 columns but 1 values were supplied (1 SQLITE_ERROR)
sqlite> INSERT INTO pair VALUES ('x', 2)
Error: cannot store TEXT value in INT column pair.a (3091 SQLITE_CONSTRAINT_DATATYPE)
sqlite> SELECT * FROM main.missing
Error: no such table: main.missing (1 SQLITE_ERROR)
sqlite> SELECT a, b FROM pair ORDER BY 3
Error: 1st ORDER BY term out of range - should be between 1 and 2 (1 SQLITE_ERROR)
sqlite> SELECT sum(count(*)) FROM pair
Error: misuse of aggregate function count() (1 SQLITE_ERROR)
sqlite> ALTER TABLE pair DROP COLUMN a
Error: error in view pairs after drop column: no such column: a (1 SQLITE_ERROR)
```

Without the feature the same errors have the same kind and result code, and
a shorter message that names nothing (`ORDER BY term out of range`).

## Adding and dropping constraints (`alter_constraints`)

`ALTER TABLE` adds or drops a NOT NULL or CHECK constraint of an existing
table:

```sql
CREATE TABLE stock (item TEXT, n INT);
INSERT INTO stock VALUES ('pen', 3), ('ink', 0);
ALTER TABLE stock ALTER COLUMN item SET NOT NULL;
ALTER TABLE stock ADD CONSTRAINT has_n CHECK (n >= 0);
```

```text
sqlite> INSERT INTO stock VALUES ('map', -1)
Error: CHECK constraint failed: has_n (275 SQLITE_CONSTRAINT_CHECK)
sqlite> ALTER TABLE stock ADD CHECK (n > 0)
Error: constraint failed (19 SQLITE_CONSTRAINT)
sqlite> ALTER TABLE stock DROP CONSTRAINT has_n
sqlite> SELECT sql FROM sqlite_schema WHERE name = 'stock'
CREATE TABLE stock (item TEXT NOT NULL, n INT)
```

- `ALTER [COLUMN] c SET NOT NULL` and `ALTER [COLUMN] c DROP NOT NULL`
  work on one column.
- `ADD [CONSTRAINT name] CHECK (...)` adds a table constraint. A row that
  breaks a new constraint makes the statement fail.
- `DROP CONSTRAINT name` drops a CHECK, NOT NULL or foreign key
  constraint. A PRIMARY KEY or UNIQUE constraint may not be dropped.

Only the stored `CREATE TABLE` text changes, as in SQLite, so no row is
rewritten. Without `alter_constraints` (in max) these are syntax errors.

The feature also lets `ADD COLUMN` take a hex DEFAULT of more than 64 bits.
SQLite can't compute such a number, so existing rows read its text, and an
INSERT that needs the default fails:

```text
sqlite> ALTER TABLE stock ADD COLUMN big DEFAULT 0x10000000000000000
sqlite> SELECT item, big FROM stock
pen|0x10000000000000000
ink|0x10000000000000000
```

## Known differences

With `locking`, `PRAGMA journal_mode` reads the file, so it answers the mode
another connection has just set, where SQLite may answer the one it last saw.
If another connection changes an *attached*
database's schema between `prepare` and the first `step`, the step fails with
`Schema { kind: SchemaChanged }` and the statement must be prepared again.
SQLite prepares it again by itself, as hipp does for main.

A deterministic function called with constants runs once per row, where
SQLite runs it once per statement. A GROUP BY term, or the argument of a
min() / max(), may be computed twice for a row. Only a function that counts
its calls can tell.

A few messages still differ: see "Parity: the rest of the error messages" in
[`STATUS.md`](../../STATUS.md).

xl's plans follow SQLite 3.54.1's planner. Remaining differences are listed
in [`STATUS.md`](../../STATUS.md) under each unit's "Still open".

A query on one table whose rowid, or every key of a UNIQUE index, is
fixed by `=` takes SQLite's one-row shortcut, as in SQLite. With an index
on an expression that loop is not covering: `SELECT id FROM users WHERE
lower(email) = ?` over a UNIQUE index on `lower(email)` prints `USING
INDEX`, while a range on that index prints `USING COVERING INDEX`.
