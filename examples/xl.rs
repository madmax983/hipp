//! Everything the **xl** profile adds over max
//! (`--no-default-features --features xl`, ≤ 1.25 MiB of code on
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
//! - `temp_triggers`: TEMP triggers on main tables, whose bodies may
//!   write main, TEMP and attached tables, undone together.
//! - `pragma_tables`: the `pragma_*` functions as table sources, joined
//!   to other tables.
//! - `pragma_settings`: `trusted_schema`, `count_changes`,
//!   `reverse_unordered_selects` and the other settings pragmas.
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

use common::{check, exec, exec_all, fails, plan, section};
use hipp::storage::{AttachTarget, block_on};
use hipp::{Config, Connection, MemStorage};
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
        automatic_index(&mut db).await;
        values_join(&mut db).await;
        subquery_join(&mut db).await;
        or_and_minmax(&mut db).await;
        statistics(&mut db).await;
        flattening(&mut db).await;
        one_row(&mut db).await;
        compound_merge(&mut db).await;
        fts5_delete(&mut db).await;
        temp_triggers(&mut db).await;
        pragmas(&mut db).await;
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

async fn temp_triggers(db: &mut Db) {
    section("TEMP triggers on main tables (feature `temp_triggers`)");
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
    exec(db, "DETACH archive").await;
    // The attached file holds what the trigger wrote.
    let image = files.borrow()[&b"archive.db"[..]].snapshot();
    let mut other = Connection::open(MemStorage::from_bytes(image), Config::default())
        .await
        .expect("open archive");
    check(&mut other, "SELECT item FROM gone", &["pen", "ink"]).await;
}

async fn pragmas(db: &mut Db) {
    section("Pragma functions as tables (feature `pragma_tables`)");
    exec_all(
        db,
        &[
            "CREATE TABLE author (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE book (id INTEGER PRIMARY KEY, title TEXT, author REFERENCES author)",
            "INSERT INTO book VALUES (1, 'Dune', 9)",
        ],
    )
    .await;
    check(
        db,
        "SELECT m.name, group_concat(c.name) FROM sqlite_schema m JOIN pragma_table_info(m.name) c
          WHERE m.name IN ('author', 'book') GROUP BY m.name",
        &["author|id,name", "book|id,title,author"],
    )
    .await;
    check(
        db,
        "SELECT name FROM pragma_table_info WHERE arg = 'author'",
        &["id", "name"],
    )
    .await;
    check(
        db,
        "SELECT \"table\", parent FROM pragma_foreign_key_check",
        &["book|author"],
    )
    .await;
    section("Settings pragmas (feature `pragma_settings`)");
    exec(
        db,
        "CREATE VIEW author_columns AS SELECT name FROM pragma_table_info('author')",
    )
    .await;
    check(db, "SELECT * FROM author_columns", &["id", "name"]).await;
    exec(db, "PRAGMA trusted_schema = OFF").await;
    fails(db, "SELECT * FROM author_columns").await;
    exec(db, "PRAGMA trusted_schema = ON").await;
    exec(db, "PRAGMA count_changes = ON").await;
    check(
        db,
        "INSERT INTO author VALUES (1, 'Ann'), (2, 'Bob')",
        &["2"],
    )
    .await;
    exec(db, "PRAGMA count_changes = OFF").await;
    exec(db, "PRAGMA reverse_unordered_selects = ON").await;
    check(db, "SELECT name FROM author", &["Bob", "Ann"]).await;
    exec(db, "PRAGMA reverse_unordered_selects = OFF").await;
}
