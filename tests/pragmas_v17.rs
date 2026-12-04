//! v0.17 pragmas and journal modes (issue #55), checked against
//! answers probed on SQLite (Python's sqlite3, 3.53.1, and the
//! pinned 3.54.1 oracle in CI through `pin_agrees`):
//!
//! - Stored values: `cache_size`, `temp_store`, `mmap_size`,
//!   `cell_size_check` and `analysis_limit` read back as the pin's
//!   (hipp keeps no page cache budget, temp files or memory map,
//!   so the first four change nothing else; `analysis_limit`
//!   samples ANALYZE).
//! - Honoured flags: `secure_delete` (freed pages are zeroed),
//!   `query_only` (writes refused), `max_page_count` (the file
//!   stops growing: `Error::DatabaseFull`), `data_version`.
//! - `journal_mode` MEMORY / OFF / TRUNCATE / PERSIST and
//!   `locking_mode` (the `journal_modes` leaf), with the files they
//!   leave and the pin's OFF-mode rollback semantics.
//! - `optimize` and the list pragmas (`pragma_lists`).

#![cfg(feature = "sql")]

mod common;

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, FileStorage, MemStorage, Step, Storage};

/// Run `script` (statements split on `;` outside quotes), one
/// output line per row (`|`-joined) and `ERR <error>` for a failed
/// statement, which does not stop the script.
async fn run<S: Storage>(db: &mut Connection<S>, script: &str) -> Vec<String>
where
    S::Error: core::fmt::Debug,
{
    let mut out = Vec::new();
    for stmt in split(script) {
        let mut q = match db.prepare(&stmt).await {
            Ok(q) => q,
            Err(e) => {
                out.push(err(&e));
                continue;
            }
        };
        loop {
            match q.step().await {
                Ok(Step::Row) => {
                    let mut l = String::new();
                    for i in 0..q.column_count() {
                        if i > 0 {
                            l.push('|');
                        }
                        match q.column_value(i) {
                            Some(hipp::Value::Null) | None => {}
                            Some(hipp::Value::Integer(v)) => l.push_str(&v.to_string()),
                            Some(hipp::Value::Real(f)) => l.push_str(&format!("{f:?}")),
                            Some(hipp::Value::Text(b) | hipp::Value::Blob(b)) => {
                                l.push_str(&String::from_utf8_lossy(b));
                            }
                        }
                    }
                    out.push(l);
                }
                Ok(Step::Done) => break,
                Err(e) => {
                    out.push(err(&e));
                    break;
                }
            }
        }
    }
    out
}

/// `ERR <kind>`: a schema error prints its kind alone.
fn err<E: core::fmt::Debug>(e: &Error<E>) -> String {
    let s = format!("{e:?}");
    let s = s
        .strip_prefix("Schema { kind: ")
        .and_then(|k| k.strip_suffix(" }"))
        .unwrap_or(&s);
    format!("ERR {s}")
}

fn split(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q: Option<char> = None;
    for c in script.chars() {
        match q {
            Some(x) if c == x => q = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => q = Some(c),
            None if c == ';' => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                continue;
            }
            None => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

async fn open_file(path: &std::path::Path) -> Connection<FileStorage> {
    Connection::open(FileStorage::open(path).expect("fs"), Config::default())
        .await
        .expect("open")
}

fn on_file(tag: &str, script: &str) -> Vec<String> {
    let path = common::temp_db(&format!("v17pg-{tag}"));
    block_on(async { run(&mut open_file(&path).await, script).await })
}

fn on_memory(script: &str) -> Vec<String> {
    block_on(async {
        let mut db = Connection::open(MemStorage::memory_db(), Config::default())
            .await
            .expect("open");
        run(&mut db, script).await
    })
}

fn journal(path: &std::path::Path) -> Option<Vec<u8>> {
    let mut j = path.as_os_str().to_owned();
    j.push("-journal");
    std::fs::read(j).ok()
}

#[test]
fn stored_values_read_back_as_the_pins() {
    let out = on_file(
        "stored",
        "PRAGMA cache_size; PRAGMA cache_size = 500; PRAGMA cache_size; \
         PRAGMA temp_store; PRAGMA temp_store = memory; PRAGMA temp_store; \
         PRAGMA temp_store = file; PRAGMA temp_store; PRAGMA temp_store = default; PRAGMA temp_store; \
         PRAGMA mmap_size; PRAGMA mmap_size = 1099511627776; PRAGMA mmap_size = -5; \
         PRAGMA cell_size_check; PRAGMA cell_size_check = on; PRAGMA cell_size_check; \
         PRAGMA analysis_limit; PRAGMA analysis_limit = 100; PRAGMA analysis_limit; \
         PRAGMA secure_delete; PRAGMA secure_delete = fast; PRAGMA secure_delete; \
         PRAGMA data_version; CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA data_version; \
         PRAGMA max_page_count = 1; PRAGMA page_count; PRAGMA locking_mode",
    );
    let want = [
        "-2000",
        "500",
        "0",
        "2",
        "1",
        "0",
        "0",
        "2147418112",
        "0",
        "0",
        "1",
        "0",
        "100",
        "100",
        "0",
        "2",
        "2",
        "1",
        "1",
        "2",
        "2",
    ];
    let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    if cfg!(feature = "journal_modes") {
        want.push("normal".into());
    } else {
        want.push("ERR Unsupported".into());
    }
    assert_eq!(out, want);
    // An in-memory database has no memory map: no row.
    assert_eq!(
        on_memory("PRAGMA mmap_size; PRAGMA mmap_size = 4096"),
        [""; 0]
    );
}

#[test]
fn query_only_refuses_writes() {
    let out = on_file(
        "qo",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA query_only; PRAGMA query_only = 1; \
         PRAGMA query_only; INSERT INTO t VALUES (2); UPDATE t SET a = 5; DELETE FROM t; \
         CREATE TABLE u(b); BEGIN IMMEDIATE; SAVEPOINT s; RELEASE s; SELECT count(*), max(a) FROM t; \
         PRAGMA query_only = 0; INSERT INTO t VALUES (2); SELECT count(*) FROM t",
    );
    let ro = "ERR ReadOnlyDatabase";
    assert_eq!(out, ["0", "1", ro, ro, ro, ro, ro, "1|1", "2"]);
}

/// hipp is one connection per database (README), so only its own
/// switch into WAL mode moves the counter; its own commits do not,
/// as on the pin.
#[test]
fn data_version_ignores_own_commits() {
    let out = on_file(
        "dv",
        "PRAGMA data_version; CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA data_version",
    );
    assert_eq!(out, ["1", "1"]);
    #[cfg(feature = "wal")]
    assert_eq!(
        on_file("dvw", "PRAGMA journal_mode = wal; PRAGMA data_version"),
        ["wal", "2"]
    );
}

#[test]
fn temp_store_drops_the_temp_database() {
    let out = on_file(
        "ts",
        "CREATE TEMP TABLE x(a); INSERT INTO x VALUES (1); PRAGMA temp_store = 1; \
         SELECT count(*) FROM temp.sqlite_schema; CREATE TEMP TABLE y(a); BEGIN; \
         PRAGMA temp_store = 2; COMMIT; PRAGMA temp_store",
    );
    assert_eq!(out, ["0", "ERR TempStoreInTransaction", "1"]);
    // With no TEMP database open, a change inside a transaction is
    // allowed (the pin's changeTempStorage).
    assert_eq!(
        on_file(
            "ts2",
            "BEGIN; PRAGMA temp_store = 2; COMMIT; PRAGMA temp_store"
        ),
        ["2"]
    );
}

#[test]
fn secure_delete_zeroes_freed_content() {
    // The value spills to an overflow page, freed by the DELETE:
    // ON zeroes it, FAST (the pin's BTS_OVERWRITE alone) and OFF
    // leave it (probed).
    let marker = "QQQQ-secret-QQQQ";
    for (sd, kept) in [("0", true), ("1", false), ("fast", true)] {
        let path = common::temp_db(&format!("v17pg-sd{sd}"));
        let script = format!(
            "PRAGMA secure_delete = {sd}; CREATE TABLE t(a); \
             INSERT INTO t VALUES (printf('%.5000c', 'x') || '{marker}'); DELETE FROM t"
        );
        block_on(async { run(&mut open_file(&path).await, &script).await });
        let bytes = std::fs::read(&path).expect("read");
        let found = bytes.windows(marker.len()).any(|w| w == marker.as_bytes());
        assert_eq!(found, kept, "secure_delete = {sd}");
    }
}

#[test]
fn max_page_count_stops_growth() {
    let out = on_file(
        "mpc",
        "CREATE TABLE t(a); PRAGMA max_page_count = 3; PRAGMA max_page_count; \
         INSERT INTO t VALUES (zeroblob(100)); INSERT INTO t VALUES (zeroblob(20000)); \
         SELECT count(*) FROM t; PRAGMA max_page_count = 0; PRAGMA max_page_count = 100; \
         INSERT INTO t VALUES (zeroblob(20000)); SELECT count(*) FROM t; PRAGMA integrity_check",
    );
    assert_eq!(
        out,
        ["3", "3", "ERR DatabaseFull", "1", "3", "100", "2", "ok"]
    );
}

#[cfg(feature = "journal_modes")]
#[test]
fn journal_modes_leave_the_pins_files() {
    for (mode, want) in [
        ("delete", None),
        ("persist", Some(true)),
        ("truncate", Some(false)),
        ("memory", None),
        ("off", None),
    ] {
        let path = common::temp_db(&format!("v17pg-jm-{mode}"));
        let out = on_file_at(
            &path,
            &format!(
                "PRAGMA journal_mode = {mode}; CREATE TABLE t(a); \
                 INSERT INTO t VALUES (1), (2); UPDATE t SET a = a + 1; SELECT sum(a) FROM t"
            ),
        );
        assert_eq!(out, [mode, "5"], "{mode}");
        let j = journal(&path);
        match want {
            None => assert!(j.is_none(), "{mode}: journal left"),
            Some(nonempty) => {
                let j = j.unwrap_or_else(|| panic!("{mode}: no journal"));
                assert_eq!(!j.is_empty(), nonempty, "{mode}");
                if nonempty {
                    assert_eq!(&j[..28], &[0u8; 28][..], "{mode}: header zeroed");
                }
            }
        }
        // The file stays readable, and a stale journal is no hot one.
        assert_eq!(on_file_at(&path, "SELECT sum(a) FROM t"), ["5"], "{mode}");
    }
    // Leaving PERSIST or TRUNCATE deletes the journal.
    let path = common::temp_db("v17pg-jm-leave");
    on_file_at(
        &path,
        "PRAGMA journal_mode = persist; CREATE TABLE t(a); PRAGMA journal_mode = delete",
    );
    assert!(journal(&path).is_none());
}

fn on_file_at(path: &std::path::Path, script: &str) -> Vec<String> {
    block_on(async { run(&mut open_file(path).await, script).await })
}

#[cfg(feature = "journal_modes")]
#[test]
fn journal_mode_off_and_memory_rollback() {
    // OFF on a file: ROLLBACK drops the cached changes, ROLLBACK TO
    // and a failed statement undo nothing.
    let out = on_file(
        "off",
        "PRAGMA journal_mode = off; CREATE TABLE t(a UNIQUE); BEGIN; INSERT INTO t VALUES (1); \
         ROLLBACK; SELECT count(*) FROM t; BEGIN; INSERT INTO t VALUES (1); SAVEPOINT s; \
         INSERT INTO t VALUES (2); ROLLBACK TO s; COMMIT; SELECT group_concat(a) FROM t",
    );
    assert_eq!(out, ["off", "0", "1,2"]);
    // An in-memory database: only MEMORY and OFF, and OFF keeps
    // every change.
    let out = on_memory(
        "PRAGMA journal_mode; PRAGMA journal_mode = truncate; PRAGMA journal_mode = persist; \
         PRAGMA journal_mode = off; CREATE TABLE t(a); BEGIN; INSERT INTO t VALUES (1); ROLLBACK; \
         SELECT count(*) FROM t; SAVEPOINT s; INSERT INTO t VALUES (2); ROLLBACK TO s; RELEASE s; \
         SELECT count(*) FROM t; PRAGMA journal_mode = memory; BEGIN; INSERT INTO t VALUES (3); \
         ROLLBACK; SELECT count(*) FROM t",
    );
    assert_eq!(
        out,
        ["memory", "memory", "memory", "off", "1", "2", "memory", "2"]
    );
    // MEMORY on a file: rollback and savepoints work, no file.
    let path = common::temp_db("v17pg-memf");
    let out = on_file_at(
        &path,
        "PRAGMA journal_mode = memory; CREATE TABLE t(a); INSERT INTO t VALUES (1); BEGIN; \
         UPDATE t SET a = 9; SAVEPOINT s; DELETE FROM t; ROLLBACK TO s; SELECT a FROM t; ROLLBACK; \
         SELECT a FROM t",
    );
    assert_eq!(out, ["memory", "9", "1"]);
    assert!(journal(&path).is_none());
}

#[cfg(feature = "journal_modes")]
#[test]
fn journal_mode_does_not_change_mid_transaction() {
    let out = on_file(
        "jmtx",
        "CREATE TABLE t(a); BEGIN; INSERT INTO t VALUES (1); PRAGMA journal_mode = off; \
         PRAGMA journal_mode; ROLLBACK; SELECT count(*) FROM t; PRAGMA journal_mode = off",
    );
    assert_eq!(out, ["delete", "delete", "0", "off"]);
}

#[cfg(feature = "journal_modes")]
#[test]
fn exclusive_locking_keeps_the_journal_until_close() {
    let path = common::temp_db("v17pg-excl");
    block_on(async {
        let mut db = open_file(&path).await;
        assert_eq!(
            run(
                &mut db,
                "PRAGMA locking_mode = exclusive; PRAGMA locking_mode; CREATE TABLE t(a); \
                 INSERT INTO t VALUES (1)"
            )
            .await,
            ["exclusive", "exclusive"]
        );
        let j = journal(&path).expect("kept while exclusive");
        assert_eq!(&j[..28], &[0u8; 28][..]);
        assert_eq!(
            run(
                &mut db,
                "PRAGMA locking_mode = normal; SELECT count(*) FROM t"
            )
            .await,
            ["normal", "1"]
        );
        assert!(journal(&path).is_none(), "deleted on the switch to normal");
        run(
            &mut db,
            "PRAGMA locking_mode = exclusive; INSERT INTO t VALUES (2)",
        )
        .await;
        assert!(journal(&path).is_some());
        db.close().await.expect("close");
        assert!(journal(&path).is_none(), "deleted at close");
    });
}

#[test]
fn optimize_analyzes_what_needs_it() {
    let out = on_file(
        "opt",
        "CREATE TABLE t(a, b); CREATE INDEX ta ON t(a); CREATE TABLE u(c); \
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 300) \
         INSERT INTO t SELECT i, i % 7 FROM c; \
         PRAGMA optimize; SELECT count(*) FROM sqlite_schema WHERE name = 'sqlite_stat1'; \
         PRAGMA optimize(0x10002); SELECT tbl, idx, stat FROM sqlite_stat1",
    );
    assert_eq!(out, ["1", "t|ta|300 1"]);
}

#[test]
fn analysis_limit_samples_the_first_entries() {
    let out = on_file(
        "al",
        "CREATE TABLE t(a, b); CREATE INDEX tab ON t(a, b); \
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 1000) \
         INSERT INTO t SELECT i / 10, i % 3 FROM c; \
         PRAGMA analysis_limit = 50; ANALYZE; SELECT stat FROM sqlite_stat1",
    );
    let out = &out[1..];
    // The row count is exact; the distinct counts come from the
    // first 51 index entries (probed).
    assert_eq!(out, ["1000 9 4"]);
}

#[cfg(feature = "pragma_lists")]
#[test]
fn list_pragmas_describe_this_build() {
    let out = on_memory(
        "SELECT count(*) FROM pragma_pragma_list WHERE name IN ('journal_mode', 'optimize', 'table_info'); \
         SELECT * FROM pragma_function_list WHERE name IN ('abs', 'count', 'substr') ORDER BY name, narg; \
         SELECT count(*) > 0 FROM pragma_compile_options WHERE compile_options = 'THREADSAFE=0'; \
         PRAGMA module_list",
    );
    let modules: Vec<&str> = [
        #[cfg(feature = "rtree")]
        "rtree_i32",
        #[cfg(feature = "fts5")]
        "fts5vocab",
        #[cfg(feature = "fts5")]
        "fts5",
        #[cfg(feature = "rtree")]
        "rtree",
    ]
    .to_vec();
    let mut want = vec![
        "3".to_string(),
        "abs|1|s|utf8|1|2099200".into(),
        "count|1|w|utf8|0|2097152".into(),
        "count|1|w|utf8|1|2097152".into(),
        "substr|1|s|utf8|2|2099200".into(),
        "substr|1|s|utf8|3|2099200".into(),
        "1".into(),
    ];
    want.extend(modules.iter().map(|s| s.to_string()));
    assert_eq!(out, want);
}

/// The pin (CI, `HIPP_ORACLE`) answers these scripts as hipp does.
#[test]
fn pin_agrees() {
    if !common::oracle().exists() || !common::oracle_is_pinned() {
        return;
    }
    for (i, s) in [
        "PRAGMA cache_size; PRAGMA cache_size = 77; PRAGMA cache_size; PRAGMA temp_store = 2; \
         PRAGMA temp_store; PRAGMA mmap_size = 1099511627776; PRAGMA cell_size_check = yes; \
         PRAGMA cell_size_check; PRAGMA analysis_limit = 3; PRAGMA secure_delete = fast; \
         PRAGMA data_version; PRAGMA query_only = 1; PRAGMA query_only",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA max_page_count = 1; \
         PRAGMA max_page_count; PRAGMA page_count",
        "PRAGMA journal_mode = persist; CREATE TABLE t(a); INSERT INTO t VALUES (1); \
         PRAGMA journal_mode = truncate; PRAGMA journal_mode = off; PRAGMA journal_mode = memory; \
         PRAGMA journal_mode; PRAGMA locking_mode; PRAGMA locking_mode = exclusive; \
         PRAGMA temp.locking_mode",
        "CREATE TABLE t(a, b); CREATE INDEX ta ON t(a); \
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 500) \
         INSERT INTO t SELECT i / 4, i FROM c; PRAGMA analysis_limit = 20; ANALYZE; \
         SELECT * FROM sqlite_stat1; PRAGMA optimize",
    ]
    .iter()
    .enumerate()
    {
        let o = common::temp_db(&format!("v17pg-pin{i}-o"));
        let pin: Vec<String> = common::cli(&o, s).lines().map(str::to_string).collect();
        let ours = on_file(&format!("pin{i}-h"), s);
        if !cfg!(feature = "journal_modes") && s.contains("journal_mode") {
            continue;
        }
        assert_eq!(ours, pin, "{s}");
    }
}
