//! Everything the **xl** profile adds over max
//! (`--no-default-features --features xl`, ≤ 1.5 MiB of code on
//! thumbv7em; the default features are `std` + `xl`): the leaves past
//! `max`'s budget (ADR 0004).
//!
//! - `planner`: SQLite's query planner past single-table access
//!   paths: join ordering by cost, automatic indexes, Bloom filters,
//!   `sqlite_stat1` estimates, MULTI-INDEX OR, the min() / max()
//!   lookup, skip-scans, the subquery flattener, WHERE push-down and
//!   EXISTS-to-join.
//! - `fts5_delete`: FTS5 deletes on `contentless_delete=1` tables
//!   (tombstones) and `secure-delete`.
//! - `fts4`: FTS3 and FTS4 full-text search, `fts4aux` and
//!   `fts3tokenize`.
//! - `temp_triggers`: TEMP triggers on tables of any database, whose
//!   bodies may write main, TEMP and attached tables, undone together,
//!   and which ALTER TABLE rewrites.
//! - `json_constraints`: `FROM json_each WHERE json = ...`, the call's
//!   arguments given by constraints on its hidden columns.
//! - `nested_from`: parenthesised joins in a FROM clause, and UPDATE ...
//!   FROM whose values aggregate.
//! - `pragma_tables`: the `pragma_*` functions as table sources, joined
//!   to other tables.
//! - `pragma_settings`: `trusted_schema`, `count_changes`,
//!   `reverse_unordered_selects` and the other settings pragmas.
//! - `attach_index`: writes of attached and TEMP tables that read
//!   other databases through their indexes.
//! - `error_text`: SQLite's full message for every error.
//! - `functions`: SQL functions the application defines: scalar,
//!   aggregate and window ones, the REGEXP operator, collations.
//! - `locking`: several connections on one database at once, held
//!   apart by SQLite's own file locks.
//! - `alter_constraints`: ALTER TABLE adding and dropping NOT NULL and
//!   CHECK constraints.
//!
//! The planner changes how fast a query runs, never what it returns:
//! a `max` build answers every query here identically, in FROM order.
//! So this example shows each strategy through EXPLAIN QUERY PLAN.
//!
//! ```text
//! cargo run --example xl --no-default-features --features xl
//! ```
//!
//! `docs/profiles/xl.md` walks through it section by section.

mod common;

use common::{check, exec, exec_all, fails, fails_as, plan, section};
use hipp::storage::{AttachTarget, block_on};
use hipp::{
    Aggregate, Config, Connection, Context, FunctionError, FunctionFlags, MemStorage, OwnedValue,
    WindowAggregate,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

type Db = Connection<MemStorage>;

fn main() {
    block_on(async {
        let mut db = Connection::open(MemStorage::new(), Config::default())
            .await
            .expect("open");
        setup(&mut db).await;
        join_order(&mut db).await;
        right_join(&mut db).await;
        one_table(&mut db).await;
        automatic_index(&mut db).await;
        values_join(&mut db).await;
        subquery_join(&mut db).await;
        or_and_minmax(&mut db).await;
        statistics(&mut db).await;
        flattening(&mut db).await;
        one_row(&mut db).await;
        compound_merge(&mut db).await;
        nested_joins(&mut db).await;
        fts5_delete(&mut db).await;
        fts4(&mut db).await;
        fts5_options(&mut db).await;
        vtab_databases(&mut db).await;
        temp_triggers(&mut db).await;
        json_constraints(&mut db).await;
        pragmas(&mut db).await;
        attach_index(&mut db).await;
        error_text(&mut db).await;
        functions(&mut db).await;
        several_connections().await;
        alter_constraints(&mut db).await;
    });
    println!("\nxl: ok");
}

async fn setup(db: &mut Db) {
    section("A small star schema");
    exec_all(
        db,
        &[
            "CREATE TABLE customer (id INTEGER PRIMARY KEY, name TEXT, country TEXT)",
            "CREATE TABLE product (id INTEGER PRIMARY KEY, name TEXT, price INTEGER)",
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, product INTEGER, qty INTEGER, day TEXT)",
            "CREATE INDEX orders_customer ON orders(customer)",
            "CREATE INDEX orders_day ON orders(day)",
            "CREATE INDEX customer_country ON customer(country)",
            "INSERT INTO customer (name, country)
                SELECT 'c' || value, CASE value % 4 WHEN 0 THEN 'no' WHEN 1 THEN 'se' WHEN 2 THEN 'dk' ELSE 'fi' END
                FROM generate_series(1, 200)",
            "INSERT INTO product (name, price) SELECT 'p' || value, value * 10 FROM generate_series(1, 50)",
            "INSERT INTO orders (customer, product, qty, day)
                SELECT 1 + value % 200, 1 + value % 50, 1 + value % 5, '2026-01-' || printf('%02d', 1 + value % 28)
                FROM generate_series(1, 2000)",
        ],
    )
    .await;
    check(db, "SELECT count(*) FROM orders", &["2000"]).await;
}

async fn join_order(db: &mut Db) {
    section("Join ordering (feature `planner`)");
    // FROM order is product, orders, customer, but the selective
    // filter is on customer.country: the planner starts there and
    // reaches orders through its index on `customer`.
    plan(
        db,
        "SELECT p.name, sum(o.qty) FROM product p, orders o, customer c
         WHERE o.product = p.id AND o.customer = c.id AND c.country = 'no'
         GROUP BY p.name",
        &[
            "SEARCH c USING COVERING INDEX customer_country (country=?)",
            "SEARCH o USING INDEX orders_customer (customer=?)",
            "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
            "USE TEMP B-TREE FOR GROUP BY",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*), sum(o.qty) FROM product p, orders o, customer c
         WHERE o.product = p.id AND o.customer = c.id AND c.country = 'no'",
        &["500|1500"],
    )
    .await;
    // Here the planner reverses FROM order: scanning orders once and
    // looking each product up by its rowid beats probing orders
    // (which has no index on `product`) for every product.
    plan(
        db,
        "SELECT p.name, o.qty FROM product p JOIN orders o ON o.product = p.id WHERE p.price > 480",
        &["SCAN o", "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)"],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM product p JOIN orders o ON o.product = p.id WHERE p.price > 480",
        &["80"],
    )
    .await;
}

async fn right_join(db: &mut Db) {
    section("RIGHT and FULL joins");
    // The matched rows come through customer's rowid; the customers no
    // order matched come last, through the WHERE clause's index.
    plan(
        db,
        "SELECT c.name, o.id FROM orders o RIGHT JOIN customer c
         ON o.customer = c.id AND o.qty > 4 WHERE c.country = 'no'",
        &[
            "SCAN o",
            "SEARCH c USING INTEGER PRIMARY KEY (rowid=?)",
            "RIGHT-JOIN customer",
            "SEARCH c USING INDEX customer_country (country=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*), count(o.id) FROM orders o RIGHT JOIN customer c
         ON o.customer = c.id AND o.qty > 4 WHERE c.country = 'no'",
        &["140|100"],
    )
    .await;
    // The WHERE rejects the rows without an order: an inner join.
    plan(
        db,
        "SELECT o.id, c.name FROM orders o RIGHT JOIN customer c
         ON o.customer = c.id WHERE o.day = '2026-01-05'",
        &[
            "SEARCH o USING INDEX orders_day (day=?)",
            "SEARCH c USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    )
    .await;
}

async fn one_table(db: &mut Db) {
    section("Index choices on one table");
    // A WITHOUT ROWID table's index ends with the PRIMARY KEY columns:
    // the search goes on through them.
    exec_all(
        db,
        &[
            "CREATE TABLE tag (label TEXT, product INTEGER, weight INTEGER,
                PRIMARY KEY (product, label)) WITHOUT ROWID",
            "CREATE INDEX tag_weight ON tag(weight)",
            "INSERT INTO tag
                SELECT 'l' || (value % 7), 1 + value % 50, value % 5 FROM generate_series(1, 300)",
        ],
    )
    .await;
    plan(
        db,
        "SELECT label FROM tag WHERE weight = 3 AND product > 40",
        &["SEARCH tag USING COVERING INDEX tag_weight (weight=? AND product>?)"],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM tag WHERE weight = 3 AND product > 40",
        &["12"],
    )
    .await;
    // customer equals product, and product is 7: customer's index serves.
    plan(
        db,
        "SELECT id FROM orders WHERE product = 7 AND customer = product",
        &["SEARCH orders USING INDEX orders_customer (customer=?)"],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM orders WHERE product = 7 AND customer = product",
        &["10"],
    )
    .await;
}

async fn automatic_index(db: &mut Db) {
    section("Automatic indexes and Bloom filters");
    // CROSS JOIN pins the order (product first), as on SQLite. With
    // no index on orders.product, the planner builds a temporary
    // covering index for the statement, plus a Bloom filter that
    // skips probes that cannot match.
    plan(
        db,
        "SELECT count(*) FROM product p CROSS JOIN orders o WHERE o.product = p.id",
        &[
            "SCAN p",
            "BLOOM FILTER ON o (product=?)",
            "SEARCH o USING AUTOMATIC COVERING INDEX (product=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM product p CROSS JOIN orders o WHERE o.product = p.id",
        &["2000"],
    )
    .await;
}

async fn values_join(db: &mut Db) {
    section("A VALUES list in a join");
    // A multi-row VALUES in FROM is SQLite's `N-ROW VALUES CLAUSE`: the
    // planner places it among the tables by cost (issue #60). Here it
    // drives the join, so the rows come in the list's order, as on
    // SQLite.
    plan(
        db,
        "SELECT p.name, p.price FROM product p, (VALUES (7),(3),(5)) AS pick WHERE p.id = pick.column1",
        &[
            "SCAN 3-ROW VALUES CLAUSE",
            "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT p.name, p.price FROM product p, (VALUES (7),(3),(5)) AS pick WHERE p.id = pick.column1",
        &["p7|70", "p3|30", "p5|50"],
    )
    .await;
    // With no index on orders.qty, each VALUES row probes an automatic
    // one.
    plan(
        db,
        "SELECT count(*) FROM orders o, (VALUES (2),(4)) AS pick WHERE o.qty = pick.column1",
        &[
            "SCAN 2-ROW VALUES CLAUSE",
            "BLOOM FILTER ON o (qty=?)",
            "SEARCH o USING AUTOMATIC COVERING INDEX (qty=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM orders o, (VALUES (2),(4)) AS pick WHERE o.qty = pick.column1",
        &["800"],
    )
    .await;
}

async fn subquery_join(db: &mut Db) {
    section("A FROM subquery in a join");
    // A FROM subquery joins at the place its row estimate earns it, as
    // on SQLite (issue #60): the top three products by quantity (an
    // estimate of 3 rows, from the LIMIT) drive the join, so the rows
    // come in the subquery's order.
    let q = "SELECT p.name, top.n FROM product p,
             (SELECT product, sum(qty) AS n FROM orders GROUP BY product ORDER BY n DESC, product LIMIT 3) AS top
             WHERE p.id = top.product";
    plan(
        db,
        q,
        &[
            "CO-ROUTINE top",
            "SCAN orders",
            "USE TEMP B-TREE FOR GROUP BY",
            "USE TEMP B-TREE FOR ORDER BY",
            "SCAN top",
            "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    )
    .await;
    check(db, q, &["p5|200", "p10|200", "p15|200"]).await;
}

async fn or_and_minmax(db: &mut Db) {
    section("MULTI-INDEX OR, the min() / max() lookup");
    plan(
        db,
        "SELECT id FROM orders WHERE customer = 7 OR day = '2026-01-05'",
        &[
            "MULTI-INDEX OR",
            "INDEX 1",
            "SEARCH orders USING INDEX orders_customer (customer=?)",
            "INDEX 2",
            "SEARCH orders USING INDEX orders_day (day=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM orders WHERE customer = 7 OR day = '2026-01-05'",
        &["82"],
    )
    .await;
    // A lone max(x) reads the last entry of x's index.
    plan(
        db,
        "SELECT max(day) FROM orders",
        &["SEARCH orders USING COVERING INDEX orders_day"],
    )
    .await;
    check(
        db,
        "SELECT min(day), max(day) FROM orders",
        &["2026-01-01|2026-01-28"],
    )
    .await;
}

async fn statistics(db: &mut Db) {
    section("ANALYZE statistics and skip-scans");
    // A two-column index whose first column has few values: after
    // ANALYZE, sqlite_stat1 tells the planner a skip-scan pays off.
    exec_all(
        db,
        &[
            "CREATE TABLE reading (sensor INTEGER, at INTEGER, v REAL)",
            "CREATE INDEX reading_sensor_at ON reading(sensor, at)",
            "INSERT INTO reading SELECT value % 3, value, value * 0.5 FROM generate_series(1, 3000)",
            "ANALYZE",
        ],
    )
    .await;
    check(
        db,
        "SELECT stat FROM sqlite_stat1 WHERE idx = 'reading_sensor_at'",
        &["3000 1000 1"],
    )
    .await;
    plan(
        db,
        "SELECT v FROM reading WHERE at = 1500",
        &["SEARCH reading USING INDEX reading_sensor_at (ANY(sensor) AND at=?)"],
    )
    .await;
    check(db, "SELECT v FROM reading WHERE at = 1500", &["750.0"]).await;
}

async fn flattening(db: &mut Db) {
    section("Subquery flattening, WHERE push-down, EXISTS-to-join");
    // A FROM subquery (or view, or CTE) is merged into its reader, so
    // the outer WHERE reaches the base table's index.
    exec(
        db,
        "CREATE VIEW big_orders AS SELECT * FROM orders WHERE qty >= 4",
    )
    .await;
    plan(
        db,
        "SELECT id FROM big_orders WHERE customer = 9",
        &["SEARCH orders USING INDEX orders_customer (customer=?)"],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM big_orders WHERE customer = 9",
        &["10"],
    )
    .await;
    // A UNION ALL is merged too: its reader runs once per arm, each
    // with its own access path.
    exec(
        db,
        "CREATE VIEW names AS SELECT id, name FROM customer UNION ALL SELECT id, name FROM product",
    )
    .await;
    let q = "SELECT name FROM names WHERE id = 7";
    plan(
        db,
        q,
        &[
            "COMPOUND QUERY",
            "LEFT-MOST SUBQUERY",
            "SEARCH customer USING INTEGER PRIMARY KEY (rowid=?)",
            "UNION ALL",
            "SEARCH product USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    )
    .await;
    check(db, q, &["c7", "p7"]).await;
    // A materialized subquery is read backwards for the reverse of its
    // own ORDER BY: no sorter.
    let q = "WITH early AS MATERIALIZED (SELECT id, day FROM orders ORDER BY id LIMIT 3) SELECT id FROM early ORDER BY id DESC";
    plan(db, q, &["MATERIALIZE early", "SCAN orders", "SCAN early"]).await;
    check(db, q, &["3", "2", "1"]).await;
    // An aggregate subquery cannot be merged; the WHERE term is
    // pushed down into it instead, before its GROUP BY.
    plan(
        db,
        "SELECT * FROM (SELECT customer, sum(qty) AS n FROM orders GROUP BY customer) WHERE customer = 9",
        &[
            "CO-ROUTINE (subquery-1)",
            "SEARCH orders USING INDEX orders_customer (customer=?)",
            "SCAN (subquery-1)",
        ],
    )
    .await;
    check(
        db,
        "SELECT * FROM (SELECT customer, sum(qty) AS n FROM orders GROUP BY customer) WHERE customer = 9",
        &["9|40"],
    )
    .await;
    // A correlated EXISTS runs as a semi-join loop: the inner search
    // stops at its first match.
    plan(
        db,
        "SELECT name FROM customer c WHERE country = 'se' AND EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id AND o.qty = 5)",
        &[
            "SEARCH c USING INDEX customer_country (country=?)",
            "SEARCH o EXISTS USING INDEX orders_customer (customer=?)",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM customer c WHERE country = 'se' AND EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id AND o.qty = 5)",
        &["10"],
    )
    .await;
}

async fn one_row(db: &mut Db) {
    section("One-row lookups on an expression index");
    exec_all(
        db,
        &[
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT)",
            "INSERT INTO users (email) VALUES ('Ann@X.io'), ('bob@y.io'), ('CAT@z.io')",
            "CREATE UNIQUE INDEX users_email_lower ON users(lower(email))",
        ],
    )
    .await;
    // Every key of a UNIQUE index fixed by `=`: SQLite's one-row
    // shortcut, which reads the table row (no COVERING) ...
    plan(
        db,
        "SELECT id FROM users WHERE lower(email) = 'cat@z.io'",
        &["SEARCH users USING INDEX users_email_lower (<expr>=?)"],
    )
    .await;
    check(
        db,
        "SELECT id FROM users WHERE lower(email) = 'cat@z.io'",
        &["3"],
    )
    .await;
    // ... while a range on the same index is answered from it.
    plan(
        db,
        "SELECT id FROM users WHERE lower(email) > 'b'",
        &["SEARCH users USING COVERING INDEX users_email_lower (<expr>>?)"],
    )
    .await;
}

async fn compound_merge(db: &mut Db) {
    section("Compound merges stop at the LIMIT");
    exec_all(
        db,
        &[
            "CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT)",
            "INSERT INTO people (email) VALUES ('Ann@X.io'), ('bob@y.io'), ('CAT@z.io')",
            "CREATE UNIQUE INDEX people_email_lower ON people(lower(email))",
        ],
    )
    .await;
    // Each side is read in the order that serves the ORDER BY, and the
    // merge stops at the LIMIT: CAT's row, which would overflow, is
    // never computed.
    plan(
        db,
        "SELECT lower(email), abs(-9223372036854775805 - id) FROM people
            UNION SELECT 'zz', 0 ORDER BY 1 LIMIT 1",
        &[
            "MERGE (UNION)",
            "LEFT",
            "SCAN people USING COVERING INDEX people_email_lower",
            "USE TEMP B-TREE FOR LAST TERM OF ORDER BY",
            "RIGHT",
            "SCAN CONSTANT ROW",
        ],
    )
    .await;
    check(
        db,
        "SELECT lower(email), abs(-9223372036854775805 - id) FROM people
            UNION SELECT 'zz', 0 ORDER BY 1 LIMIT 1",
        &["ann@x.io|9223372036854775806"],
    )
    .await;
}

async fn fts5_delete(db: &mut Db) {
    section("FTS5 contentless-delete and secure-delete (feature `fts5_delete`)");
    // A contentless table stores only the index, not the text, and
    // with contentless_delete=1 its rows can still be deleted.
    exec_all(
        db,
        &[
            "CREATE VIRTUAL TABLE notes USING fts5(body, content = '', contentless_delete = 1)",
            "INSERT INTO notes (rowid, body) VALUES (1, 'buy milk'), (2, 'call mum'), (3, 'buy stamps')",
            "DELETE FROM notes WHERE rowid = 1",
        ],
    )
    .await;
    check(
        db,
        "SELECT rowid FROM notes WHERE notes MATCH 'buy'",
        &["3"],
    )
    .await;
    // secure-delete removes a deleted row's entries from the index
    // itself, so nothing of it is left in the file.
    exec_all(
        db,
        &[
            "CREATE VIRTUAL TABLE secrets USING fts5(body)",
            "INSERT INTO secrets(secrets, rank) VALUES ('secure-delete', 1)",
            "INSERT INTO secrets (rowid, body) VALUES (1, 'password hunter2'), (2, 'nothing here')",
            "DELETE FROM secrets WHERE rowid = 1",
        ],
    )
    .await;
    check(
        db,
        "SELECT count(*) FROM secrets WHERE secrets MATCH 'hunter2'",
        &["0"],
    )
    .await;
    exec(
        db,
        "INSERT INTO secrets(secrets) VALUES ('integrity-check')",
    )
    .await;
    check(db, "PRAGMA integrity_check", &["ok"]).await;
}

async fn fts4(db: &mut Db) {
    section("FTS3 and FTS4 full-text search (feature `fts4`)");
    exec_all(
        db,
        &[
            "CREATE VIRTUAL TABLE mail USING fts4(subject, body, tokenize=porter)",
            "INSERT INTO mail (docid, subject, body) VALUES
                (1, 'database software', 'installing the new database'),
                (2, 'lunch', 'the database people are eating'),
                (3, 'release notes', 'a new release of the software')",
        ],
    )
    .await;
    check(
        db,
        "SELECT docid, subject FROM mail WHERE mail MATCH 'install* OR subject:lunch'",
        &["1|database software", "2|lunch"],
    )
    .await;
    check(
        db,
        "SELECT docid, snippet(mail, '[', ']', '...') FROM mail WHERE mail MATCH 'new NEAR/2 releases'",
        &["3|a [new] [release] of the software"],
    )
    .await;
    check(
        db,
        "SELECT docid, offsets(mail), hex(matchinfo(mail, 'pcn')) FROM mail WHERE mail MATCH 'lunch'",
        &["2|0 0 0 5|010000000200000003000000"],
    )
    .await;
    // The terms of an index, and a tokenizer on its own.
    exec(db, "CREATE VIRTUAL TABLE terms USING fts4aux(mail)").await;
    check(
        db,
        "SELECT term, documents, occurrences FROM terms WHERE col = '*' AND term BETWEEN 'd' AND 'l'",
        &["databas|2|3", "eat|1|1", "instal|1|1"],
    )
    .await;
    check(
        db,
        "SELECT token, start, end FROM fts3tokenize WHERE input = 'Full text'",
        &["full|0|4", "text|5|9"],
    )
    .await;
    exec(db, "INSERT INTO mail(mail) VALUES ('integrity-check')").await;
}

async fn nested_joins(db: &mut Db) {
    section("Parenthesised joins (feature `nested_from`)");
    exec_all(
        db,
        &[
            "CREATE TABLE shipment (order_id INTEGER PRIMARY KEY, carrier TEXT)",
            "INSERT INTO shipment VALUES (199, 'post'), (399, 'rail'), (1, 'post')",
        ],
    )
    .await;
    // The join inside runs first, so a customer without a shipped order
    // keeps its row.
    check(
        db,
        "SELECT c.name, o.id, s.carrier FROM customer c
         LEFT JOIN (orders o JOIN shipment s ON s.order_id = o.id) ON o.customer = c.id
         WHERE c.id IN (2, 3, 200) ORDER BY c.id, o.id",
        &["c2|1|post", "c3||", "c200|199|post", "c200|399|rail"],
    )
    .await;
    // `*` shows every column of the tables inside.
    check(
        db,
        "SELECT * FROM (shipment s JOIN orders o ON o.id = s.order_id) AS q WHERE q.carrier = 'rail'",
        &["399|rail|399|200|50|5|2026-01-08"],
    )
    .await;
    // UPDATE ... FROM whose value aggregates the joined rows: one row,
    // the maximum's.
    exec_all(
        db,
        &["UPDATE shipment SET carrier = 'latest, ' || max(o.id) FROM orders o WHERE o.id = order_id"],
    )
    .await;
    check(
        db,
        "SELECT * FROM shipment",
        &["1|post", "199|post", "399|latest, 399"],
    )
    .await;
}

async fn alter_constraints(db: &mut Db) {
    section("Adding and dropping constraints (feature `alter_constraints`)");
    exec_all(
        db,
        &[
            "CREATE TABLE stock (item TEXT, n INT)",
            "INSERT INTO stock VALUES ('pen', 3), ('ink', 0)",
            "ALTER TABLE stock ALTER COLUMN item SET NOT NULL",
            "ALTER TABLE stock ADD CONSTRAINT has_n CHECK (n >= 0)",
        ],
    )
    .await;
    fails_as(
        db,
        "INSERT INTO stock VALUES ('map', -1)",
        275,
        "CHECK constraint failed: has_n",
    )
    .await;
    // A row breaks the new constraint.
    fails_as(
        db,
        "ALTER TABLE stock ADD CHECK (n > 0)",
        19,
        "constraint failed",
    )
    .await;
    exec(db, "ALTER TABLE stock DROP CONSTRAINT has_n").await;
    check(
        db,
        "SELECT sql FROM sqlite_schema WHERE name = 'stock'",
        &["CREATE TABLE stock (item TEXT NOT NULL, n INT)"],
    )
    .await;
    // Old rows read an oversized hex DEFAULT as its text.
    exec(
        db,
        "ALTER TABLE stock ADD COLUMN big DEFAULT 0x10000000000000000",
    )
    .await;
    check(
        db,
        "SELECT item, big FROM stock",
        &["pen|0x10000000000000000", "ink|0x10000000000000000"],
    )
    .await;
    fails(db, "INSERT INTO stock (item, n) VALUES ('map', 1)").await;
}

async fn fts5_options(db: &mut Db) {
    section("FTS5 options (features `fts5_options`, `vtab_alter`)");
    // Each value may carry the locale its tokenizer is to use.
    exec_all(
        db,
        &[
            "CREATE VIRTUAL TABLE pages USING fts5(title, locale=1)",
            "INSERT INTO pages VALUES (fts5_locale('en_US', 'hello world')), ('bonjour')",
        ],
    )
    .await;
    check(
        db,
        "SELECT title, fts5_get_locale(pages, 0) FROM pages WHERE pages MATCH 'hello'",
        &["hello world|en_US"],
    )
    .await;
    // A contentless table that keeps its UNINDEXED columns.
    exec_all(
        db,
        &[
            "CREATE VIRTUAL TABLE feed USING fts5(body, url UNINDEXED, content='', contentless_unindexed=1)",
            "INSERT INTO feed (rowid, body, url) VALUES (1, 'new release', 'https://example.org/1')",
        ],
    )
    .await;
    check(
        db,
        "SELECT url, body IS NULL FROM feed WHERE feed MATCH 'release'",
        &["https://example.org/1|1"],
    )
    .await;
    // A rename rewrites the views that name the table.
    exec_all(
        db,
        &[
            "CREATE VIEW titles AS SELECT title FROM pages",
            "ALTER TABLE pages RENAME TO articles",
        ],
    )
    .await;
    check(
        db,
        "SELECT sql FROM sqlite_schema WHERE name = 'titles'",
        &["CREATE VIEW titles AS SELECT title FROM \"articles\""],
    )
    .await;
}

async fn vtab_databases(db: &mut Db) {
    section("Virtual tables in TEMP and attached databases (feature `vtab_db`)");
    db.set_attach_hook(|_| Some(MemStorage::memory_db()));
    exec_all(
        db,
        &[
            "ATTACH DATABASE ':memory:' AS shelf",
            "CREATE VIRTUAL TABLE shelf.memos USING fts5(body)",
            "INSERT INTO shelf.memos VALUES ('buy milk'), ('call mum')",
            "CREATE VIRTUAL TABLE temp.spots USING rtree(id, x0, x1)",
            "INSERT INTO temp.spots VALUES (1, 0, 5), (2, 6, 9)",
        ],
    )
    .await;
    check(
        db,
        "SELECT body FROM shelf.memos WHERE memos MATCH 'milk'",
        &["buy milk"],
    )
    .await;
    check(
        db,
        "SELECT m.body FROM spots s JOIN shelf.memos m ON m.rowid = s.id WHERE s.x1 >= 6",
        &["call mum"],
    )
    .await;
    // fts5vocab in TEMP reads another database's table.
    exec(
        db,
        "CREATE VIRTUAL TABLE temp.words USING fts5vocab(shelf, memos, row)",
    )
    .await;
    check(
        db,
        "SELECT term, doc FROM words WHERE term < 'd'",
        &["buy|1", "call|1"],
    )
    .await;
    exec_all(
        db,
        &[
            "DROP TABLE temp.words",
            "DROP TABLE temp.spots",
            "DETACH shelf",
        ],
    )
    .await;
}

async fn temp_triggers(db: &mut Db) {
    section("TEMP triggers across databases (feature `temp_triggers`)");
    // Without std there is no file system: the attach hook maps the
    // names ATTACH gives to storage. Here, shared in-memory "files".
    let files: Rc<RefCell<HashMap<Vec<u8>, MemStorage>>> = Rc::default();
    let hook_files = files.clone();
    db.set_attach_hook(move |target| match target {
        AttachTarget::File(name) => Some(
            hook_files
                .borrow_mut()
                .entry(name.to_vec())
                .or_default()
                .clone(),
        ),
        AttachTarget::Memory => Some(MemStorage::memory_db()),
        AttachTarget::Temporary => Some(MemStorage::new()),
    });
    // A TEMP trigger on a main table may write the attached file; a
    // failing statement is undone in both files.
    exec_all(
        db,
        &[
            "ATTACH DATABASE 'archive.db' AS archive",
            "CREATE TABLE todo (id INTEGER PRIMARY KEY, item TEXT)",
            "INSERT INTO todo (item) VALUES ('pen'), ('ink'), ('map')",
            "CREATE TABLE archive.gone (item TEXT)",
            "CREATE TEMP TRIGGER keep_gone AFTER DELETE ON todo BEGIN
                INSERT INTO archive.gone VALUES (OLD.item);
                SELECT RAISE(ABORT, 'maps stay') WHERE OLD.item = 'map'; END",
            "DELETE FROM todo WHERE item <> 'map'",
        ],
    )
    .await;
    check(db, "SELECT item FROM archive.gone", &["pen", "ink"]).await;
    fails(db, "DELETE FROM todo").await;
    check(
        db,
        "SELECT (SELECT count(*) FROM todo), (SELECT count(*) FROM archive.gone)",
        &["1|2"],
    )
    .await;
    // ALTER TABLE rewrites it, and one on the attached table writes main.
    exec_all(
        db,
        &[
            "ALTER TABLE todo RENAME TO tasks",
            "ALTER TABLE archive.gone RENAME COLUMN item TO label",
            "CREATE TEMP TRIGGER put_back AFTER DELETE ON archive.gone BEGIN
                INSERT INTO main.tasks (item) VALUES (OLD.label); END",
            "DELETE FROM archive.gone WHERE label = 'ink'",
            "DELETE FROM tasks WHERE item = 'pen'",
        ],
    )
    .await;
    check(db, "SELECT item FROM tasks", &["map", "ink"]).await;
    check(db, "SELECT label FROM archive.gone", &["pen"]).await;
    check(
        db,
        "SELECT tbl_name FROM sqlite_temp_master",
        &["tasks", "gone"],
    )
    .await;
    // (One whose table is gone would fail any later ALTER TABLE.)
    exec(db, "DROP TRIGGER put_back").await;
    exec(db, "DROP TRIGGER keep_gone").await;
    exec(db, "DETACH archive").await;
    // The attached file holds what the trigger wrote.
    let image = files.borrow()[&b"archive.db"[..]].snapshot();
    let mut other = Connection::open(MemStorage::from_bytes(image), Config::default())
        .await
        .expect("open archive");
    check(&mut other, "SELECT label FROM gone", &["pen"]).await;
}

async fn json_constraints(db: &mut Db) {
    section("Hidden columns of json_each (feature `json_constraints`)");
    exec_all(
        db,
        &[
            "CREATE TABLE note (id INTEGER PRIMARY KEY, tags TEXT)",
            "INSERT INTO note (tags) VALUES ('[\"red\",\"big\"]'), ('[\"blue\"]')",
        ],
    )
    .await;
    check(
        db,
        "SELECT note.id, value FROM note JOIN json_each ON json = tags",
        &["1|red", "1|big", "2|blue"],
    )
    .await;
    check(
        db,
        "SELECT fullkey, value FROM json_each WHERE json = '{\"a\":[5,6]}' AND root = '$.a'",
        &["$.a[0]|5", "$.a[1]|6"],
    )
    .await;
}

async fn attach_index(db: &mut Db) {
    section("Index access across databases (feature `attach_index`)");
    exec_all(
        db,
        &[
            "CREATE TABLE price (sku INTEGER PRIMARY KEY, name TEXT, cents INT)",
            "CREATE INDEX price_name ON price(name)",
            "INSERT INTO price VALUES (1, 'pen', 120), (2, 'ink', 450), (3, 'map', 900)",
            // (Storage by the attach hook of the section above.)
            "ATTACH DATABASE 'orders.db' AS sales",
            "CREATE TABLE sales.line (id INTEGER PRIMARY KEY, item TEXT, cents INT)",
            "INSERT INTO sales.line (item) VALUES ('map'), ('pen')",
        ],
    )
    .await;
    // The write runs on the attached database; its read of main seeks
    // by main's index.
    let update = "UPDATE sales.line SET cents = (SELECT cents FROM price WHERE name = line.item)";
    plan(
        db,
        update,
        &[
            "SCAN sales.line",
            "CORRELATED SCALAR SUBQUERY 1",
            "SEARCH price USING INDEX price_name (name=?)",
        ],
    )
    .await;
    exec(db, update).await;
    check(
        db,
        "SELECT item, cents FROM sales.line",
        &["map|900", "pen|120"],
    )
    .await;
}

async fn error_text(db: &mut Db) {
    section("SQLite's error messages (feature `error_text`)");
    exec_all(
        db,
        &[
            "CREATE TABLE pair (a INT, b INT) STRICT",
            "CREATE VIEW pairs AS SELECT a FROM pair",
        ],
    )
    .await;
    for (sql, code, message) in [
        (
            "INSERT INTO pair VALUES (1)",
            1,
            "table pair has 2 columns but 1 values were supplied",
        ),
        (
            "INSERT INTO pair VALUES ('x', 2)",
            3091,
            "cannot store TEXT value in INT column pair.a",
        ),
        (
            "SELECT * FROM main.missing",
            1,
            "no such table: main.missing",
        ),
        (
            "SELECT a, b FROM pair ORDER BY 3",
            1,
            "1st ORDER BY term out of range - should be between 1 and 2",
        ),
        (
            "SELECT sum(count(*)) FROM pair",
            1,
            "misuse of aggregate function count()",
        ),
        (
            "ALTER TABLE pair DROP COLUMN a",
            1,
            "error in view pairs after drop column: no such column: a",
        ),
    ] {
        fails_as(db, sql, code, message).await;
    }
}

/// `product(x)`: the product of the values in a group or a frame.
#[derive(Default)]
struct Product(Vec<i64>);

impl Aggregate for Product {
    fn step(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        self.0.push(c.int(0));
        Ok(())
    }
    fn finish(mut self, c: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.value(c)
    }
}

impl WindowAggregate for Product {
    fn inverse(&mut self, _: &Context<'_>) -> Result<(), FunctionError> {
        self.0.remove(0); // the oldest row leaves the frame first
        Ok(())
    }
    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        let p = self.0.iter().try_fold(1_i64, |p, x| p.checked_mul(*x));
        Ok(p.ok_or("product too large")?.into())
    }
}

async fn functions(db: &mut Db) {
    section("Application-defined functions (feature `functions`)");
    // Deterministic: an index may hold its results.
    db.create_scalar_function("initials", 1, FunctionFlags::DETERMINISTIC, |c| {
        Ok(c.text(0).map(|t| {
            t.split_whitespace()
                .filter_map(|w| w.chars().next())
                .collect::<String>()
        }))
    })
    .expect("define initials");
    exec_all(
        db,
        &[
            "CREATE TABLE author (id INTEGER PRIMARY KEY, name TEXT, books INTEGER)",
            "INSERT INTO author (name, books) VALUES ('Ursula Le Guin', 3), ('Iain Banks', 5), ('Octavia Butler', 4)",
            "CREATE INDEX author_initials ON author(initials(name))",
        ],
    )
    .await;
    check(
        db,
        "SELECT initials(name) FROM author ORDER BY id",
        &["ULG", "IB", "OB"],
    )
    .await;
    plan(
        db,
        "SELECT name FROM author WHERE initials(name) = 'IB'",
        &["SEARCH author USING INDEX author_initials (<expr>=?)"],
    )
    .await;
    check(
        db,
        "SELECT name FROM author WHERE initials(name) = 'IB'",
        &["Iain Banks"],
    )
    .await;
    // `x REGEXP p` calls `regexp(p, x)`, which SQLite leaves to the
    // application too. This one knows `^` alone.
    db.create_scalar_function("regexp", 2, FunctionFlags::DETERMINISTIC, |c| {
        let (Some(p), Some(x)) = (c.text(0), c.text(1)) else {
            return Ok(None);
        };
        Ok(Some(match p.strip_prefix('^') {
            Some(p) => x.starts_with(p),
            None => x.contains(&p),
        }))
    })
    .expect("define regexp");
    check(
        db,
        "SELECT name FROM author WHERE name REGEXP '^O'",
        &["Octavia Butler"],
    )
    .await;
    // An aggregate that also takes an OVER clause.
    db.create_window_function("product", 1, FunctionFlags::DETERMINISTIC, Product::default)
        .expect("define product");
    check(db, "SELECT product(books) FROM author", &["60"]).await;
    check(
        db,
        "SELECT product(books) OVER (ORDER BY id ROWS 1 PRECEDING) FROM author",
        &["3", "15", "20"],
    )
    .await;
    // Its error ends the statement.
    fails(db, "SELECT product(id * 4611686018427387904) FROM author").await;
    // A collating sequence: the digits of a tag, as a number.
    let number = |s: &[u8]| {
        s.iter().filter(|c| c.is_ascii_digit()).fold(0_u64, |n, c| {
            n.saturating_mul(10).saturating_add(u64::from(c - b'0'))
        })
    };
    db.create_collation("by_number", move |a, b| {
        number(a).cmp(&number(b)).then(a.cmp(b))
    })
    .expect("define by_number");
    exec_all(
        db,
        &[
            "CREATE TABLE release (tag TEXT COLLATE by_number UNIQUE)",
            "INSERT INTO release VALUES ('v10'), ('v9'), ('v100')",
        ],
    )
    .await;
    check(
        db,
        "SELECT tag FROM release ORDER BY tag",
        &["v9", "v10", "v100"],
    )
    .await;
    check(
        db,
        "SELECT tag FROM release WHERE tag > 'v9'",
        &["v10", "v100"],
    )
    .await;
    // Without it the table can still be read, but not compared by it.
    db.remove_collation("by_number").expect("remove by_number");
    check(db, "SELECT tag FROM release", &["v10", "v9", "v100"]).await;
    fails(db, "SELECT tag FROM release ORDER BY tag").await;
}

async fn pragmas(db: &mut Db) {
    section("Pragma functions as tables (feature `pragma_tables`)");
    exec_all(
        db,
        &[
            "CREATE TABLE writer (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE book (id INTEGER PRIMARY KEY, title TEXT, writer REFERENCES writer)",
            "INSERT INTO book VALUES (1, 'Dune', 9)",
        ],
    )
    .await;
    check(
        db,
        "SELECT m.name, group_concat(c.name) FROM sqlite_schema m JOIN pragma_table_info(m.name) c
          WHERE m.name IN ('writer', 'book') GROUP BY m.name",
        &["book|id,title,writer", "writer|id,name"],
    )
    .await;
    check(
        db,
        "SELECT name FROM pragma_table_info WHERE arg = 'writer'",
        &["id", "name"],
    )
    .await;
    check(
        db,
        "SELECT \"table\", parent FROM pragma_foreign_key_check",
        &["book|writer"],
    )
    .await;
    // A write of another database reads them from main.
    exec_all(
        db,
        &[
            "CREATE TEMP TABLE width (tab TEXT, n INT)",
            "INSERT INTO width (tab) VALUES ('writer'), ('book')",
            "UPDATE width SET n = (SELECT count(*) FROM pragma_table_info(width.tab))",
        ],
    )
    .await;
    check(db, "SELECT * FROM width", &["writer|2", "book|3"]).await;
    exec(db, "DROP TABLE width").await;
    section("Settings pragmas (feature `pragma_settings`)");
    exec(
        db,
        "CREATE VIEW writer_columns AS SELECT name FROM pragma_table_info('writer')",
    )
    .await;
    check(db, "SELECT * FROM writer_columns", &["id", "name"]).await;
    exec(db, "PRAGMA trusted_schema = OFF").await;
    fails(db, "SELECT * FROM writer_columns").await;
    exec(db, "PRAGMA trusted_schema = ON").await;
    exec(db, "PRAGMA count_changes = ON").await;
    check(
        db,
        "INSERT INTO writer VALUES (1, 'Ann'), (2, 'Bob')",
        &["2"],
    )
    .await;
    exec(db, "PRAGMA count_changes = OFF").await;
    exec(db, "PRAGMA reverse_unordered_selects = ON").await;
    check(db, "SELECT name FROM writer", &["Bob", "Ann"]).await;
    exec(db, "PRAGMA reverse_unordered_selects = OFF").await;
}

async fn several_connections() {
    section("Several connections on one database (feature `locking`)");
    // Two openings of one file, each with its own locks. With
    // `FileStorage` the second could as well be another process, or
    // SQLite itself.
    let file = MemStorage::new();
    let mut a = Connection::open(file.connect(), Config::default())
        .await
        .expect("open a");
    let mut b = Connection::open(file.connect(), Config::default())
        .await
        .expect("open b");
    exec(&mut a, "CREATE TABLE stock (item TEXT, n INTEGER)").await;
    exec(&mut a, "INSERT INTO stock VALUES ('pen', 5)").await;
    check(&mut b, "SELECT n FROM stock", &["5"]).await;
    // One writer at a time; readers see the last commit.
    exec(&mut a, "BEGIN IMMEDIATE").await;
    exec(&mut a, "UPDATE stock SET n = 4").await;
    check(&mut b, "SELECT n FROM stock", &["5"]).await;
    assert_eq!(
        fails(&mut b, "UPDATE stock SET n = 0").await,
        "DatabaseBusy"
    );
    exec(&mut a, "COMMIT").await;
    check(&mut b, "SELECT n FROM stock", &["4"]).await;
    // In WAL mode a reader keeps its snapshot while others commit.
    check(&mut a, "PRAGMA journal_mode = WAL", &["wal"]).await;
    exec(&mut b, "BEGIN").await;
    check(&mut b, "SELECT n FROM stock", &["4"]).await;
    exec(&mut a, "UPDATE stock SET n = 3").await;
    check(&mut b, "SELECT n FROM stock", &["4"]).await;
    exec(&mut b, "COMMIT").await;
    check(&mut b, "SELECT n FROM stock", &["3"]).await;
}
