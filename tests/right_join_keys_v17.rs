//! v0.17 (leaf `planner`): beside a RIGHT / FULL JOIN a source's rows
//! are found by the key its ON clause compares (`query::on_key`)
//! instead of read whole per joined row. The rows and their order must
//! stay those of the whole read, which `(<equality>) IS 1` still makes.

#![cfg(all(feature = "planner", feature = "std"))]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, MemStorage, Step};

const SCHEMA: &str = "\
CREATE TABLE a(id INTEGER PRIMARY KEY, n INTEGER, t TEXT, c TEXT COLLATE NOCASE, b);\
CREATE TABLE d(id INTEGER PRIMARY KEY, n INTEGER, t TEXT, c TEXT COLLATE NOCASE, b);\
CREATE TABLE e(id INTEGER PRIMARY KEY, n INTEGER, t TEXT, c TEXT COLLATE NOCASE, b);\
INSERT INTO a VALUES (1,2,'2','x',2),(2,NULL,NULL,NULL,NULL),(3,7,'X','X','2'),(4,2,'x','y',2.0),(5,9,'1.0','Z',x'32');\
INSERT INTO d VALUES (1,9,'x','X','2'),(2,2,'2','q',2),(3,2,'X','x',NULL),(4,NULL,NULL,NULL,x'32'),(7,1,'1','z',1);\
INSERT INTO e VALUES (2,2,'X','X',2),(3,NULL,'2',NULL,'2'),(5,5,'x','Y',5),(9,9,'z','x',9);\
CREATE INDEX d_n ON d(n);";

async fn rows(db: &mut Connection<MemStorage>, sql: &str) -> Vec<String> {
    let mut st = db.prepare(sql).await.expect(sql);
    let mut out = Vec::new();
    while st.step().await.expect(sql) == Step::Row {
        let line: Vec<String> = (0..st.column_count())
            .map(|i| {
                st.column_bytes(i)
                    .map_or_else(String::new, |t| String::from_utf8_lossy(t).into_owned())
            })
            .collect();
        out.push(line.join("|"));
    }
    out
}

async fn open() -> Connection<MemStorage> {
    let mut db = Connection::open(MemStorage::new(), Config::default())
        .await
        .expect("open");
    for sql in SCHEMA.split_terminator(';') {
        rows(&mut db, sql).await;
    }
    db
}

/// Every pairing of affinities and collations, alone, before and after
/// another term, and in a chain, gives the whole read's rows in its
/// order, and the pin's rows.
#[test]
fn keyed_rows_are_the_whole_read_s() {
    let file = common::temp_db("right_join_keys");
    common::cli(&file, SCHEMA);
    block_on(async {
        let mut db = open().await;
        let cols = ["id", "n", "t", "c", "b", "rowid"];
        let show = "quote(a.id)||quote(d.id)";
        for join in ["FULL", "RIGHT"] {
            for l in cols {
                for r in cols {
                    for (eq, rest) in [
                        (format!("a.{l} = d.{r}"), ""),
                        (format!("d.{r} = a.{l}"), " AND a.n < d.id"),
                        (format!("a.{l} = d.{r} COLLATE NOCASE"), ""),
                    ] {
                        let q =
                            |on: &str| format!("SELECT {show} FROM a {join} JOIN d ON {on}{rest}");
                        let keyed = rows(&mut db, &q(&eq)).await;
                        let whole = rows(&mut db, &q(&format!("({eq}) IS 1"))).await;
                        assert_eq!(keyed, whole, "{join} JOIN ON {eq}{rest}");
                        let mut pin: Vec<String> = common::cli(&file, &q(&eq))
                            .lines()
                            .map(String::from)
                            .collect();
                        let mut keyed = keyed;
                        keyed.sort();
                        pin.sort();
                        assert_eq!(keyed, pin, "the pin: {join} JOIN ON {eq}{rest}");
                    }
                }
            }
        }
        // A source joined onward from another's unmatched rows; USING's
        // coalesce() of both sides as the value.
        for kinds in [["FULL", "FULL"], ["RIGHT", "LEFT"], ["INNER", "RIGHT"]] {
            for c in ["n", "t", "c"] {
                let [j, k] = kinds;
                let show = "quote(a.id)||quote(d.id)||quote(e.id)";
                let keyed =
                    format!("SELECT {show} FROM a {j} JOIN d USING ({c}) {k} JOIN e USING ({c})");
                let left = match j {
                    "FULL" => format!("coalesce(a.{c}, d.{c})"),
                    "RIGHT" => format!("d.{c}"),
                    _ => format!("a.{c}"),
                };
                let whole = format!(
                    "SELECT {show} FROM a {j} JOIN d ON (a.{c} = d.{c}) IS 1 \
                     {k} JOIN e ON ({left} = e.{c}) IS 1"
                );
                assert_eq!(
                    rows(&mut db, &keyed).await,
                    rows(&mut db, &whole).await,
                    "{keyed}"
                );
            }
        }
    });
}

/// A term that can fail is still computed for each pair ahead of the
/// equality, and only for the equal ones behind it.
#[test]
fn a_failing_term_keeps_its_place() {
    block_on(async {
        let mut db = open().await;
        let fails = "abs(d.id - 9223372036854775807 - 2)";
        let sql = |on: String| format!("SELECT a.id, d.id FROM a FULL JOIN d ON {on}");
        for (on, ok) in [
            (format!("a.n = d.n AND a.id > 90 AND {fails} > 0"), true),
            (format!("a.id = d.b AND {fails} > 0"), false),
            (format!("{fails} > 0 AND a.id = d.b"), false),
            (format!("a.id = d.id + 90 AND {fails} > 0"), true),
        ] {
            let mut st = db.prepare(&sql(on.clone())).await.expect("prepare");
            let r = loop {
                match st.step().await {
                    Ok(Step::Row) => {}
                    Ok(_) => break true,
                    Err(_) => break false,
                }
            };
            assert_eq!(r, ok, "{on}");
        }
    });
}
