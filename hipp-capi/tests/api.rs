//! The C interface from Rust: what the probes (`probes/*.c`, compared
//! with SQLite by `cargo xtask capi`) do not reach. Refusals, threads,
//! files in use, interruption and statements that share the engine.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

use hipp_sqlite3::abi::*;
use hipp_sqlite3::collation::*;
use hipp_sqlite3::db::*;
use hipp_sqlite3::exec::*;
use hipp_sqlite3::function::*;
use hipp_sqlite3::stmt::*;
use hipp_sqlite3::unsupported::*;
use hipp_sqlite3::value::*;

/// A connection, closed when dropped.
struct Db(*mut sqlite3);

impl Db {
    fn open(name: &str) -> Self {
        let name = CString::new(name).unwrap();
        let mut db = ptr::null_mut();
        // SAFETY: valid pointers, here and below.
        let rc = unsafe { sqlite3_open(name.as_ptr(), &raw mut db) };
        assert_eq!(rc, SQLITE_OK);
        Self(db)
    }

    fn exec(&self, sql: &str) -> c_int {
        let sql = CString::new(sql).unwrap();
        unsafe { sqlite3_exec(self.0, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
    }

    fn message(&self) -> String {
        unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }
            .to_string_lossy()
            .into_owned()
    }

    fn prepare(&self, sql: &str) -> *mut sqlite3_stmt {
        let sql = CString::new(sql).unwrap();
        let mut s = ptr::null_mut();
        let rc =
            unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &raw mut s, ptr::null_mut()) };
        assert_eq!(rc, SQLITE_OK, "{}", self.message());
        s
    }

    /// A one-value query.
    fn int(&self, sql: &str) -> i64 {
        let s = self.prepare(sql);
        unsafe {
            assert_eq!(sqlite3_step(s), SQLITE_ROW, "{}", self.message());
            let v = sqlite3_column_int64(s, 0);
            assert_eq!(sqlite3_finalize(s), SQLITE_OK);
            v
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        assert_eq!(unsafe { sqlite3_close(self.0) }, SQLITE_OK);
    }
}

/// A file name of this test's own, removed when dropped.
struct File(PathBuf);

impl File {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("hipp-capi-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }

    fn name(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

const ROWS: &str = "WITH c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 3000) \
    INSERT INTO t SELECT i, zeroblob(300) FROM c";

static DESTROYED: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn destroyed(_: *mut c_void) {
    DESTROYED.fetch_add(1, SeqCst);
}

#[test]
fn what_the_engine_lacks_is_refused_with_a_message() {
    let db = Db::open(":memory:");
    let null = ptr::null_mut::<c_void>();
    let n = c"f".as_ptr();
    let some = destroyed as *mut c_void;
    // SAFETY: valid pointers; the callbacks are never called.
    unsafe {
        let calls: [(c_int, &str); 5] = [
            (sqlite3_create_module(db.0, n, ptr::null(), null), "modules"),
            (sqlite3_set_authorizer(db.0, some, null), "authorizers"),
            (sqlite3_enable_load_extension(db.0, 1), "extensions"),
            (
                sqlite3_rtree_geometry_callback(db.0, n, some, null),
                "R*Tree",
            ),
            (
                sqlite3_autovacuum_pages(db.0, some, null, None),
                "autovacuum_pages",
            ),
        ];
        for (rc, _) in calls {
            assert_eq!(rc, SQLITE_ERROR);
        }
        assert!(db.message().contains(calls[4].1), "{}", db.message());

        let mut blob = some;
        let rc = sqlite3_blob_open(db.0, n, n, n, 1, 0, &raw mut blob);
        assert_eq!((rc, blob), (SQLITE_ERROR, null));
        assert_eq!(db.message(), "hipp does not support incremental blob I/O");
        assert!(sqlite3_backup_init(db.0, n, db.0, n).is_null());
        assert!(db.message().contains("online backup"));
        // Null turns a callback off, and there is none.
        assert_eq!(sqlite3_set_authorizer(db.0, null, null), SQLITE_OK);
        assert_eq!(sqlite3_enable_load_extension(db.0, 0), SQLITE_OK);
        assert_eq!(sqlite3_blob_close(null), SQLITE_OK);
        assert_eq!(sqlite3_backup_finish(null), SQLITE_OK);
        assert!(sqlite3_vfs_find(ptr::null()).is_null());

        // The destructor runs when a module is refused.
        let del = Some(destroyed as unsafe extern "C" fn(*mut c_void));
        sqlite3_create_module_v2(db.0, n, ptr::null(), null, del);
        assert_eq!(DESTROYED.load(SeqCst), 1);
    }
    assert_eq!(db.int("SELECT 1"), 1);
}

#[test]
fn a_shared_memory_database_is_refused() {
    let mut db = ptr::null_mut();
    let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI;
    // SAFETY: valid pointers.
    unsafe {
        let name = c"file:x?mode=memory&cache=shared";
        let rc = sqlite3_open_v2(name.as_ptr(), &raw mut db, flags, ptr::null());
        assert_eq!(rc, SQLITE_ERROR);
        // The handle is there for the message, and to close.
        assert!(
            CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .contains("share")
        );
        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static ASKED: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn thrice(_: *mut c_void, n: c_int) -> c_int {
    assert_eq!(n, ASKED.fetch_add(1, SeqCst));
    c_int::from(n < 2)
}

#[test]
fn a_locked_file_is_waited_for() {
    let f = File::new("busy.db");
    let a = Db::open(f.name());
    assert_eq!(
        a.exec("CREATE TABLE t(a); INSERT INTO t VALUES(7)"),
        SQLITE_OK
    );
    let b = Db::open(f.name());
    assert_eq!(b.int("SELECT a FROM t"), 7);
    assert_eq!(a.exec("BEGIN EXCLUSIVE; UPDATE t SET a = 8"), SQLITE_OK);
    assert_eq!(b.exec("SELECT * FROM t"), SQLITE_BUSY);
    assert_eq!(b.message(), "database is locked");
    // The handler is asked until it gives up.
    // SAFETY: valid pointers.
    unsafe { sqlite3_busy_handler(b.0, Some(thrice), ptr::null_mut()) };
    assert_eq!(b.exec("SELECT * FROM t"), SQLITE_BUSY);
    assert_eq!(ASKED.load(SeqCst), 3);
    // A timeout waits for the other connection's commit.
    // SAFETY: as above.
    unsafe { sqlite3_busy_timeout(b.0, 20_000) };
    let wait = std::thread::spawn({
        let a = SendDb(a);
        move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            let a = a;
            assert_eq!(a.0.exec("COMMIT"), SQLITE_OK);
        }
    });
    assert_eq!(b.int("SELECT a FROM t"), 8);
    wait.join().unwrap();
}

#[test]
fn threads_add_to_one_file_through_their_own_connections() {
    const EACH: i64 = 25;
    let f = File::new("adders.db");
    let db = Db::open(f.name());
    assert_eq!(
        db.exec("CREATE TABLE t(n); INSERT INTO t VALUES(0)"),
        SQLITE_OK
    );
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let db = Db::open(f.name());
                // SAFETY: a live connection.
                unsafe { sqlite3_busy_timeout(db.0, 60_000) };
                for _ in 0..EACH {
                    assert_eq!(db.exec("UPDATE t SET n = n + 1"), SQLITE_OK);
                }
            });
        }
    });
    assert_eq!(db.int("SELECT n FROM t"), 4 * EACH);
}

struct SendDb(Db);
// SAFETY: a connection may be used from any thread.
unsafe impl Send for SendDb {}

#[test]
fn readers_share_a_file() {
    let f = File::new("readers.db");
    assert_eq!(Db::open(f.name()).exec("CREATE TABLE t(a)"), SQLITE_OK);
    let name = CString::new(f.name()).unwrap();
    let open = || {
        let mut db = ptr::null_mut();
        // SAFETY: valid pointers.
        let rc = unsafe {
            sqlite3_open_v2(
                name.as_ptr(),
                &raw mut db,
                SQLITE_OPEN_READONLY,
                ptr::null(),
            )
        };
        assert_eq!(rc, SQLITE_OK);
        Db(db)
    };
    let (a, b) = (open(), open());
    assert_eq!(a.int("SELECT count(*) FROM t"), 0);
    assert_eq!(b.int("SELECT count(*) FROM t"), 0);
    assert_eq!(b.exec("INSERT INTO t VALUES(1)"), SQLITE_READONLY);
}

#[test]
fn threads_take_turns_on_one_connection() {
    let db = Db::open(":memory:");
    assert_eq!(db.exec("CREATE TABLE t(a, b)"), SQLITE_OK);
    let at = db.0.addr();
    let threads: Vec<_> = (0..4)
        .map(|t| {
            std::thread::spawn(move || {
                // SAFETY: the connection outlives the threads, which are
                // joined below, and serves any thread.
                let p = ptr::with_exposed_provenance_mut(at);
                let db = core::mem::ManuallyDrop::new(Db(p));
                let s = db.prepare("INSERT INTO t VALUES(?, ?)");
                let q = db.prepare("SELECT count(*) FROM t WHERE a = ?");
                for i in 0..50 {
                    unsafe {
                        sqlite3_bind_int(s, 1, t);
                        sqlite3_bind_int(s, 2, i);
                        assert_eq!(sqlite3_step(s), SQLITE_DONE);
                        assert_eq!(sqlite3_reset(s), SQLITE_OK);
                        sqlite3_bind_int(q, 1, t);
                        assert_eq!(sqlite3_step(q), SQLITE_ROW);
                        assert_eq!(sqlite3_column_int(q, 0), i + 1);
                        sqlite3_reset(q);
                    }
                }
                unsafe {
                    sqlite3_finalize(s);
                    sqlite3_finalize(q);
                }
            })
        })
        .collect();
    let _ = db.0.expose_provenance();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(db.int("SELECT count(*) FROM t"), 200);
}

unsafe extern "C" fn enough(left: *mut c_void) -> c_int {
    // SAFETY: the test's counter.
    let left = unsafe { &*left.cast::<AtomicI32>() };
    c_int::from(left.fetch_sub(1, SeqCst) <= 0)
}

#[test]
fn an_interrupted_read_leaves_its_transaction_as_it_was() {
    let db = Db::open(":memory:");
    assert_eq!(db.exec("CREATE TABLE t(a, b)"), SQLITE_OK);
    assert_eq!(db.exec(ROWS), SQLITE_OK);
    assert_eq!(db.exec("BEGIN; INSERT INTO t VALUES(-1, 0)"), SQLITE_OK);
    let left = AtomicI32::new(20);
    // SAFETY: the counter outlives the handler, removed below.
    unsafe {
        sqlite3_progress_handler(db.0, 1, Some(enough), (&raw const left).cast_mut().cast());
        assert_eq!(db.exec("SELECT sum(a) FROM t"), SQLITE_INTERRUPT);
        assert_eq!(db.message(), "interrupted");
        sqlite3_progress_handler(db.0, 0, None, ptr::null_mut());
        assert_eq!(sqlite3_get_autocommit(db.0), 0);
    }
    assert_eq!(db.exec("INSERT INTO t VALUES(-2, 0); COMMIT"), SQLITE_OK);
    assert_eq!(db.int("SELECT count(*) FROM t WHERE a < 0"), 2);
    assert_eq!(db.int("SELECT count(*) FROM t"), 3002);
}

#[test]
fn a_running_query_keeps_its_rows_through_other_statements() {
    let db = Db::open(":memory:");
    assert_eq!(db.exec("CREATE TABLE t(a, b)"), SQLITE_OK);
    assert_eq!(db.exec(ROWS), SQLITE_OK);
    let s = db.prepare("SELECT a FROM t ORDER BY a");
    // SAFETY: valid pointers.
    unsafe {
        assert_eq!(sqlite3_step(s), SQLITE_ROW);
        // (Everything it has yet to read goes.)
        assert_eq!(db.exec("DELETE FROM t"), SQLITE_OK);
        let mut n = 1;
        while sqlite3_step(s) == SQLITE_ROW {
            n += 1;
            assert_eq!(sqlite3_column_int(s, 0), n);
        }
        assert_eq!(n, 3000);
        // Run again, it sees the table as it is.
        assert_eq!(sqlite3_step(s), SQLITE_DONE);
        assert_eq!(sqlite3_finalize(s), SQLITE_OK);
    }
}

#[test]
fn values_stay_bound_when_the_engine_was_elsewhere() {
    let db = Db::open(":memory:");
    let a = db.prepare("SELECT ?1 || ?2");
    // SAFETY: valid pointers.
    unsafe {
        let text = |s, i, t: &CStr| sqlite3_bind_text(s, i, t.as_ptr(), -1, None);
        assert_eq!(text(a, 1, c"x"), SQLITE_OK);
        assert_eq!(db.int("SELECT 5"), 5);
        assert_eq!(text(a, 2, c"y"), SQLITE_OK);
        assert_eq!(db.int("SELECT 6"), 6);
        assert_eq!(sqlite3_step(a), SQLITE_ROW);
        let t = CStr::from_ptr(sqlite3_column_text(a, 0).cast::<c_char>());
        assert_eq!(t, c"xy");
        assert_eq!(db.int("SELECT 7"), 7);
        // The text pointer is good until the statement moves.
        assert_eq!(t, c"xy");
        assert_eq!(sqlite3_step(a), SQLITE_DONE);
        sqlite3_finalize(a);
    }
}

unsafe extern "C" fn reenter(
    _: core::ffi::c_uint,
    db: *mut c_void,
    stmt: *mut c_void,
    _: *mut c_void,
) -> c_int {
    // SAFETY: the test gives the connection; tracing is off inside.
    unsafe {
        let db = db.cast::<sqlite3>();
        assert!(!sqlite3_sql(stmt.cast()).is_null());
        sqlite3_trace_v2(db, 0, None, ptr::null_mut());
        sqlite3_exec(
            db,
            c"INSERT INTO log VALUES(1)".as_ptr(),
            None,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    }
}

#[test]
fn a_trace_callback_may_run_sql() {
    let db = Db::open(":memory:");
    assert_eq!(db.exec("CREATE TABLE log(a); CREATE TABLE t(a)"), SQLITE_OK);
    let s = db.prepare("INSERT INTO t VALUES(1)");
    // SAFETY: valid pointers.
    unsafe {
        sqlite3_trace_v2(db.0, SQLITE_TRACE_STMT, Some(reenter), db.0.cast());
        assert_eq!(sqlite3_step(s), SQLITE_DONE);
        sqlite3_finalize(s);
    }
    // Each ran once.
    assert_eq!(db.int("SELECT count(*) FROM log"), 1);
    assert_eq!(db.int("SELECT count(*) FROM t"), 1);
}

#[test]
fn a_bound_pointer_is_destroyed_once() {
    static DROPS: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn drop_it(_: *mut c_void) {
        DROPS.fetch_add(1, SeqCst);
    }
    let db = Db::open(":memory:");
    let s = db.prepare("SELECT ?1 IS NULL");
    let mut data = 5;
    let p = (&raw mut data).cast();
    // SAFETY: valid pointers.
    unsafe {
        assert_eq!(
            sqlite3_bind_pointer(s, 1, p, c"int".as_ptr(), Some(drop_it)),
            SQLITE_OK
        );
        assert_eq!(sqlite3_step(s), SQLITE_ROW);
        assert_eq!(sqlite3_column_int(s, 0), 1);
        sqlite3_reset(s);
        assert_eq!(DROPS.load(SeqCst), 0);
        assert_eq!(sqlite3_bind_null(s, 1), SQLITE_OK);
        assert_eq!(DROPS.load(SeqCst), 1);
        // One that cannot be bound goes at once.
        assert_eq!(
            sqlite3_bind_pointer(s, 2, p, c"int".as_ptr(), Some(drop_it)),
            SQLITE_RANGE
        );
        assert_eq!(DROPS.load(SeqCst), 2);
        sqlite3_bind_pointer(s, 1, p, c"int".as_ptr(), Some(drop_it));
        sqlite3_finalize(s);
        assert_eq!(DROPS.load(SeqCst), 3);
    }
}

#[test]
fn sql_that_is_not_utf8_is_refused() {
    let db = Db::open(":memory:");
    let mut s = ptr::null_mut();
    // SAFETY: valid pointers.
    let rc = unsafe {
        sqlite3_prepare_v2(
            db.0,
            c"SELECT '\xff'".as_ptr(),
            -1,
            &raw mut s,
            ptr::null_mut(),
        )
    };
    assert_eq!((rc, s.is_null()), (SQLITE_ERROR, true));
    assert_eq!(db.message(), "the SQL text is not valid UTF-8");
}

#[test]
fn plain_explain_needs_the_bytecode_vm() {
    let db = Db::open(":memory:");
    if cfg!(feature = "vm") {
        let s = db.prepare("EXPLAIN SELECT 1");
        // SAFETY: a valid statement.
        unsafe {
            assert_eq!(sqlite3_stmt_isexplain(s), 1);
            assert_eq!(sqlite3_column_count(s), 8);
            assert_eq!(sqlite3_step(s), SQLITE_ROW);
            sqlite3_finalize(s);
        }
    } else {
        assert_eq!(db.exec("EXPLAIN SELECT 1"), SQLITE_ERROR);
    }
    let s = db.prepare("SELECT 1");
    // SAFETY: valid pointers.
    unsafe {
        assert_eq!(sqlite3_stmt_explain(s, 1), SQLITE_ERROR);
        assert_eq!(sqlite3_step(s), SQLITE_ROW);
        assert_eq!(sqlite3_stmt_explain(s, 2), SQLITE_BUSY);
        sqlite3_finalize(s);
    }
}

#[test]
fn deeply_nested_sql_is_an_error_and_not_a_crash() {
    let db = Db::open(":memory:");
    let sql = format!("SELECT {}1{}", "(".repeat(5000), ")".repeat(5000));
    assert_eq!(db.exec(&sql), SQLITE_ERROR);
    assert_eq!(db.int("SELECT 1"), 1);
}

/// Uses its connection every way it should not, and returns how many of
/// the calls were refused; its data is a statement of the connection.
unsafe extern "C" fn meddle(ctx: *mut sqlite3_context, _: c_int, _: *mut *mut sqlite3_value) {
    let null = ptr::null_mut();
    // SAFETY: called by the engine; the pointers are live.
    unsafe {
        let db = sqlite3_context_db_handle(ctx);
        let other = sqlite3_user_data(ctx).cast::<sqlite3_stmt>();
        let sql = c"DELETE FROM t".as_ptr();
        let mut s = ptr::null_mut();
        let calls = [
            sqlite3_exec(db, sql, None, null, ptr::null_mut()),
            sqlite3_prepare_v2(db, sql, -1, &raw mut s, ptr::null_mut()),
            sqlite3_step(other),
            sqlite3_reset(other),
            sqlite3_finalize(other),
            sqlite3_bind_int(other, 1, 1),
            sqlite3_close(db),
            sqlite3_close_v2(db),
            sqlite3_create_function(db, c"g".as_ptr(), 0, 1, null, Some(meddle), None, None),
        ];
        let refused = calls.iter().filter(|&&rc| rc == SQLITE_MISUSE).count();
        assert!(s.is_null());
        assert_eq!(sqlite3_errcode(db), SQLITE_MISUSE);
        let m = CStr::from_ptr(sqlite3_errmsg(db)).to_string_lossy();
        assert!(m.contains("inside an SQL function"), "{m}");
        sqlite3_result_int(ctx, c_int::try_from(refused).unwrap_or(-1));
    }
}

#[test]
fn a_function_cannot_run_sql_on_its_connection() {
    let db = Db::open(":memory:");
    db.exec("CREATE TABLE t(a); INSERT INTO t VALUES(1), (2)");
    let other = db.prepare("SELECT a FROM t WHERE a > ?");
    // SAFETY: valid pointers.
    unsafe {
        let rc = sqlite3_create_function(
            db.0,
            c"meddle".as_ptr(),
            0,
            1,
            other.cast(),
            Some(meddle),
            None,
            None,
        );
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(db.int("SELECT meddle() + a FROM t"), 10);
        // Everything still works, the other statement too.
        assert_eq!(db.int("SELECT count(*) FROM t"), 2);
        assert_eq!(sqlite3_bind_int(other, 1, 1), SQLITE_OK);
        assert_eq!(sqlite3_step(other), SQLITE_ROW);
        assert_eq!(sqlite3_column_int(other, 0), 2);
        assert_eq!(sqlite3_finalize(other), SQLITE_OK);
    }
}

unsafe extern "C" fn seven(ctx: *mut sqlite3_context, _: c_int, _: *mut *mut sqlite3_value) {
    // SAFETY: called by the engine.
    unsafe { sqlite3_result_int(ctx, 7) }
}

#[test]
fn functions_outlive_the_database_they_were_registered_on() {
    let db = Db::open(":memory:");
    let null = ptr::null_mut();
    // SAFETY: valid pointers.
    unsafe {
        // (Before the engine has opened anything, and after.)
        for name in [c"early", c"late"] {
            let rc =
                sqlite3_create_function(db.0, name.as_ptr(), 0, 1, null, Some(seven), None, None);
            assert_eq!(rc, SQLITE_OK);
            assert_eq!(db.int("SELECT early()"), 7);
        }
        let rc = sqlite3_deserialize(db.0, ptr::null(), ptr::null_mut(), 0, 0, 0);
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(db.int("SELECT early() + late()"), 14);
        // A name that is not UTF-8 is refused, with a message.
        let bad = c"\xff".as_ptr();
        let rc = sqlite3_create_function(db.0, bad, 0, 1, null, Some(seven), None, None);
        assert_eq!(rc, SQLITE_ERROR);
        assert_eq!(db.message(), "the name is not valid UTF-8");
    }
}

/// What `backwards` got from using its connection.
static MEDDLED: AtomicI32 = AtomicI32::new(-1);

/// Compares in reverse, and runs SQL on its connection (its data).
unsafe extern "C" fn backwards(
    db: *mut c_void,
    na: c_int,
    a: *const c_void,
    nb: c_int,
    b: *const c_void,
) -> c_int {
    let null = ptr::null_mut();
    // SAFETY: called by the engine with the lengths of the strings.
    unsafe {
        let text = |p: *const c_void, n| {
            core::slice::from_raw_parts(p.cast::<u8>(), usize::try_from(n).unwrap())
        };
        let rc = sqlite3_exec(db.cast(), c"SELECT 1".as_ptr(), None, null, ptr::null_mut());
        MEDDLED.store(rc, SeqCst);
        text(b, nb).cmp(text(a, na)) as c_int
    }
}

#[test]
fn a_collation_cannot_run_sql_on_its_connection() {
    let db = Db::open(":memory:");
    // SAFETY: valid pointers.
    unsafe {
        let name = c"backwards".as_ptr();
        let rc = sqlite3_create_collation(db.0, name, 1, db.0.cast(), Some(backwards));
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(db.int("SELECT 'a' > 'b' COLLATE backwards"), 1);
        assert_eq!(MEDDLED.load(SeqCst), SQLITE_MISUSE);
        assert_eq!(db.int("SELECT 5"), 5);

        // BINARY stays the engine's.
        let rc = sqlite3_create_collation(db.0, c"binary".as_ptr(), 1, ptr::null_mut(), None);
        assert_eq!(rc, SQLITE_ERROR);
        let m = CStr::from_ptr(sqlite3_errmsg(db.0)).to_string_lossy();
        assert!(m.contains("BINARY"), "{m}");
    }
}

/// Defines whatever is asked for, and counts.
unsafe extern "C" fn supply(asked: *mut c_void, db: *mut sqlite3, enc: c_int, name: *const c_char) {
    // SAFETY: the test's counter, and what the library passes.
    unsafe {
        (*asked.cast::<AtomicI32>()).fetch_add(1, SeqCst);
        sqlite3_create_collation(db, name, enc, db.cast(), Some(backwards));
    }
}

#[test]
fn a_table_that_lacks_its_collation_asks_for_it() {
    let file = File::new("lacks-collation");
    let asked = AtomicI32::new(0);
    let supplier = ptr::from_ref(&asked).cast_mut().cast();
    // SAFETY: valid pointers; `asked` outlives the connections.
    unsafe {
        let db = Db::open(file.name());
        sqlite3_collation_needed(db.0, supplier, Some(supply));
        let sql = "CREATE TABLE t(a COLLATE mine); INSERT INTO t VALUES('a'), ('b')";
        assert_eq!(db.exec(sql), SQLITE_OK);
        assert_eq!(asked.load(SeqCst), 1);
        drop(db);

        let db = Db::open(file.name());
        // Only a comparison needs it.
        assert_eq!(db.exec("SELECT * FROM t"), SQLITE_OK);
        assert_eq!(db.exec("SELECT * FROM t ORDER BY a"), SQLITE_ERROR);
        assert_eq!(sqlite3_extended_errcode(db.0), SQLITE_ERROR_MISSING_COLLSEQ);
        sqlite3_collation_needed(db.0, supplier, Some(supply));
        assert_eq!(db.int("SELECT a = 'b' FROM t ORDER BY a LIMIT 1"), 1);
        assert_eq!(asked.load(SeqCst), 2);
    }
}
