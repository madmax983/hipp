//! The connection (`sqlite3`): opening, closing, errors and settings.
//!
//! The engine lends its connection to one statement at a time, while C
//! programs keep many. So a connection here holds at most one *live*
//! engine statement ([`Db::live`]). When something else needs the engine,
//! the live statement is parked ([`Db::park`]): the rows a running query
//! has left are read into memory, and an idle statement is dropped, to be
//! prepared again when it next runs.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char, c_int, c_uint, c_void};
use core::ptr;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use hipp::storage::block_on;
use hipp::{Config, Connection, Error, SchemaKind, Statement, Step};

use crate::abi::*;
use crate::collation::Collations;
use crate::function::Defs;
use crate::mutex::sqlite3_mutex;
use crate::stmt::{Parked, Phase, sqlite3_stmt};
use crate::storage::{Fault, Inside, OpenError, Seen, Stop, Store, bytes_path};
use crate::uri::{self, Name};
use crate::value::{Buf, NATIVE, Val, from_utf16, to_utf16, wide_bytes};
use crate::{guard, mem};

/// `sqlite3_config(SQLITE_CONFIG_URI)`: every name may be a URI.
pub static OPEN_URI: AtomicBool = AtomicBool::new(false);

/// A connection in use, closed with statements left (a zombie), or gone.
const OPEN: u32 = 0xa029_a697;
const ZOMBIE: u32 = 0x6470_7a66;

/// The rows of a parked query may take this much memory.
const PARK_LIMIT: usize = 256 << 20;

/// A connection (`sqlite3`).
#[allow(non_camel_case_types)]
pub struct sqlite3 {
    magic: AtomicU32,
    pub mutex: sqlite3_mutex,
    pub stop: Arc<Stop>,
    /// Apart from the rest, for functions to use while the engine runs.
    client: UnsafeCell<Vec<ClientData>>,
    inner: UnsafeCell<Db>,
}

/// Why a call failed.
#[derive(Clone, Debug)]
pub struct Fail {
    pub code: c_int,
    /// The message, when it is not the code's own.
    pub msg: Option<Vec<u8>>,
    pub offset: c_int,
}

impl Fail {
    pub const fn code(code: c_int) -> Self {
        Self {
            code,
            msg: None,
            offset: -1,
        }
    }

    pub fn new(code: c_int, msg: impl Into<Vec<u8>>) -> Self {
        Self {
            code,
            msg: Some(msg.into()),
            offset: -1,
        }
    }
}

/// The error the connection reports.
struct Err {
    code: c_int,
    msg: Option<Buf>,
    msg16: Option<Buf>,
    offset: c_int,
}

type BusyFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

/// What to do while another connection has the file.
#[derive(Clone, Copy)]
enum Busy {
    Fail,
    Wait(c_int),
    Ask(BusyFn, *mut c_void),
}

impl Busy {
    /// Has the engine wait so for the locks of its files.
    fn apply(self, conn: &mut Connection<Store>) {
        match self {
            Self::Fail => conn.set_busy_timeout(0),
            Self::Wait(ms) => conn.set_busy_timeout(ms.unsigned_abs()),
            Self::Ask(f, arg) => conn.set_busy_handler(move |n| {
                let n = c_int::try_from(n).unwrap_or(c_int::MAX);
                // SAFETY: the application gave the handler for this use.
                unsafe { f(arg, n) != 0 }
            }),
        }
    }
}

/// `sqlite3_trace_v2()`'s and the older trace callbacks.
#[derive(Clone, Copy)]
pub enum Trace {
    Off,
    V2(
        c_uint,
        unsafe extern "C" fn(c_uint, *mut c_void, *mut c_void, *mut c_void) -> c_int,
        *mut c_void,
    ),
    V1(
        unsafe extern "C" fn(*mut c_void, *const c_char),
        *mut c_void,
    ),
}

pub type ProfileFn = unsafe extern "C" fn(*mut c_void, *const c_char, u64);
type Destructor = unsafe extern "C" fn(*mut c_void);

/// Data an application keeps with the connection.
struct ClientData {
    name: Vec<u8>,
    data: *mut c_void,
    del: Option<Destructor>,
}

impl Drop for ClientData {
    fn drop(&mut self) {
        if let Some(f) = self.del {
            // SAFETY: the application gave the destructor for this data.
            unsafe { f(self.data) }
        }
    }
}

/// The engine's statement that holds the engine's connection.
pub struct Live {
    /// The statement it runs for.
    pub owner: *mut sqlite3_stmt,
    pub stmt: Box<Statement<'static, Store>>,
}

/// A connection's state, reached only with its mutex held.
pub struct Db {
    /// Borrows `*conn`: it goes first.
    pub live: Option<Live>,
    /// The engine's connection, from `Box::into_raw`; null until the
    /// database is first used, when SQLite reads the file too.
    conn: *mut Connection<Store>,
    name: Option<Name>,
    /// `sqlite3_db_filename()`'s text.
    filename: Vec<u8>,
    read_only: bool,
    pub stmts: Vec<*mut sqlite3_stmt>,
    err: Err,
    pub extended: bool,
    busy: Busy,
    pub trace: Trace,
    pub profile: Option<(ProfileFn, *mut c_void)>,
    /// The last arguments given with each, on or off now.
    trace_arg: *mut c_void,
    profile_arg: *mut c_void,
    pub limits: [c_int; 15],
    /// The name `SQLITE_DBCONFIG_MAINDBNAME` gave the main database.
    main_name: *const c_char,
    /// Text returned by `sqlite3_db_name()` and the like, kept until the
    /// connection closes.
    names: Vec<Buf>,
    /// The application's SQL functions.
    pub functions: Defs,
    /// The application's collations.
    pub collations: Collations,
    /// The bytes `sqlite3_deserialize()` gave the main database.
    pub image: Option<(Vec<u8>, bool)>,
    stop: Arc<Stop>,
}

/// The hard limits of the pin's default build (`aHardLimit`).
const LIMITS: [c_int; 15] = [
    1_000_000_000,
    1_000_000_000,
    2000,
    1000,
    500,
    250_000_000,
    1000,
    10,
    50_000,
    32_766,
    1000,
    8,
    2500,
    10_000_000,
    65_000,
];

/// The connection's mutex, held until dropped.
pub struct Held<'a>(&'a sqlite3);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.mutex.leave();
    }
}

impl sqlite3 {
    /// The connection behind a pointer; `None` for null and for one that
    /// was closed.
    ///
    /// # Safety
    ///
    /// `p` is null or points to a connection not yet freed.
    pub unsafe fn of<'a>(p: *mut Self) -> Option<&'a Self> {
        // SAFETY: the caller's promise.
        unsafe { p.as_ref() }.filter(|d| d.magic.load(Relaxed) == OPEN)
    }

    /// Takes the mutex.
    pub fn hold(&self) -> Held<'_> {
        self.mutex.enter();
        Held(self)
    }

    /// The state.
    ///
    /// # Safety
    ///
    /// The mutex is held, and no other reference to the state is in use:
    /// none is kept across a call into the application.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn db(&self) -> &mut Db {
        // SAFETY: the caller's promise.
        unsafe { &mut *self.inner.get() }
    }
}

/// The engine's error as SQLite reports it.
fn fail_of(e: &Error<Fault>, conn: &Connection<Store>, sql: &str) -> Fail {
    if let Error::Storage(f) = e {
        return Fail::code(match f {
            Fault::Io => SQLITE_IOERR,
            Fault::ReadOnly => SQLITE_READONLY,
            Fault::Interrupted => SQLITE_INTERRUPT,
        });
    }
    let msg = match e {
        Error::Schema {
            kind: SchemaKind::RaiseAbort | SchemaKind::RaiseRollback | SchemaKind::RaiseFail,
        } => conn.raise_message().as_slice().to_vec(),
        _ => conn.error_message().into_bytes(),
    };
    let offset = e.error_offset(sql).or_else(|| conn.error_offset());
    Fail {
        code: e.result_code().get(),
        msg: Some(msg),
        offset: offset.and_then(|o| c_int::try_from(o).ok()).unwrap_or(-1),
    }
}

/// The engine's settings: SQLite's limits where they cost nothing until
/// used, and depth limits that fit any thread's stack (see
/// `Config::max_expr_depth`), the interface not choosing its thread.
fn config() -> Config {
    const ROOM: usize = 256 << 20;
    let d = Config::default();
    // (A debug build's frames are larger: the defaults fit a release.)
    let d = if cfg!(debug_assertions) {
        d.stack_budget(3 << 19)
    } else {
        d
    };
    let (s, t, c) = (d.stmt_init, d.txn_init, d.catalog_init);
    d.statement_arena(s, ROOM)
        .txn_arena(t, ROOM)
        .catalog_arena(c, ROOM)
        .cache_pages(64)
}

impl Db {
    fn new(stop: Arc<Stop>) -> Self {
        let mut limits = LIMITS;
        limits[11] = 0;
        Self {
            live: None,
            conn: ptr::null_mut(),
            name: None,
            filename: uri::database_filename(b"", &[]),
            read_only: false,
            stmts: Vec::new(),
            err: Err {
                code: SQLITE_OK,
                msg: None,
                msg16: None,
                offset: -1,
            },
            extended: false,
            busy: Busy::Fail,
            trace: Trace::Off,
            profile: None,
            trace_arg: ptr::null_mut(),
            profile_arg: ptr::null_mut(),
            limits,
            main_name: ptr::null(),
            names: Vec::new(),
            functions: Defs::default(),
            collations: Collations::default(),
            image: None,
            stop,
        }
    }

    /// Records a call's outcome for `sqlite3_errcode()` and returns the
    /// code the call gives.
    pub fn done(&mut self, r: Result<(), Fail>) -> c_int {
        match r {
            Ok(()) => self.set_code(SQLITE_OK),
            Err(f) => self.fail(f),
        }
    }

    pub fn set_code(&mut self, code: c_int) -> c_int {
        self.err = Err {
            code,
            msg: None,
            msg16: None,
            offset: -1,
        };
        self.mask(code)
    }

    /// Records a code alone, as a step does: `sqlite3_errmsg()` keeps
    /// the message there was, if any.
    pub fn note(&mut self, code: c_int) -> c_int {
        self.err.msg16 = None;
        self.err.code = code;
        self.mask(code)
    }

    pub fn fail(&mut self, f: Fail) -> c_int {
        self.err = Err {
            code: f.code,
            msg: f.msg.map(Buf::from_vec),
            msg16: None,
            offset: f.offset,
        };
        self.mask(f.code)
    }

    pub const fn mask(&self, code: c_int) -> c_int {
        if self.extended { code } else { code & 0xff }
    }

    /// Marks the engine as running, for as long as the result lives. What
    /// it calls meanwhile (functions, destructors, a progress handler)
    /// finds the connection in use: SQL and settings are refused, and
    /// counters read as they were.
    pub fn enter(&self) -> Inside {
        if !self.stop.running.get() {
            self.stop.seen.set(self.seen());
        }
        Inside::new(&self.stop)
    }

    pub fn seen(&self) -> Seen {
        let c = self.peek();
        Seen {
            rowid: c.map_or(0, Connection::last_insert_rowid),
            changes: c.map_or(0, Connection::changes),
            total: c.map_or(0, Connection::total_changes),
            explicit: c.is_some_and(Connection::in_explicit_transaction),
            limits: self.limits,
        }
    }

    pub fn stop_handle(&self) -> Arc<Stop> {
        Arc::clone(&self.stop)
    }

    pub const fn is_open(&self) -> bool {
        !self.conn.is_null()
    }

    /// Drops the live statement. (An aggregate cut short is finished: the
    /// application is called.)
    pub fn drop_live(&mut self) {
        if self.live.is_some() {
            let _inside = self.enter();
            self.live = None;
        }
    }

    /// The engine's connection, opened on first use, with no statement
    /// live.
    pub fn engine(&mut self) -> Result<&mut Connection<Store>, Fail> {
        self.park();
        self.ensure_open()?;
        // SAFETY: `conn` is a live box of ours, and no statement borrows
        // it once `park` has returned.
        Ok(unsafe { &mut *self.conn })
    }

    /// The engine's connection to read counters from, if it is open.
    pub fn peek(&self) -> Option<&Connection<Store>> {
        match &self.live {
            Some(l) => Some(l.stmt.connection()),
            // SAFETY: with no statement live nothing else borrows it.
            None => unsafe { self.conn.as_ref() },
        }
    }

    /// Waits for a file that cannot be locked (`storage::Claim`), as the
    /// busy handler says, after `n` earlier waits; false to give up.
    fn wait(&self, n: c_int) -> bool {
        match self.busy {
            Busy::Fail => false,
            // SAFETY: the application gave the handler for this use.
            Busy::Ask(f, arg) => unsafe { f(arg, n) != 0 },
            Busy::Wait(limit) => {
                // The pin's `sqliteDefaultBusyCallback`.
                const DELAY: [c_int; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];
                let k = n as usize;
                let prior: c_int =
                    DELAY.iter().take(k).sum::<c_int>() + 100 * (n - DELAY.len() as c_int).max(0);
                let d = DELAY.get(k).copied().unwrap_or(100).min(limit - prior);
                if d > 0 {
                    std::thread::sleep(Duration::from_millis(d as u64));
                }
                d > 0
            }
        }
    }

    fn set_busy(&mut self, busy: Busy) -> c_int {
        self.busy = busy;
        if self.is_open() {
            match self.engine() {
                Ok(conn) => busy.apply(conn),
                Err(e) => return self.fail(e),
            }
        }
        SQLITE_OK
    }

    fn ensure_open(&mut self) -> Result<(), Fail> {
        if !self.conn.is_null() {
            return Ok(());
        }
        let store = match (&self.image, &self.name) {
            (Some((bytes, ro)), _) => {
                let m = hipp::MemStorage::from_bytes(bytes.clone());
                Store::memory(m, *ro, Arc::clone(&self.stop))
            }
            // (A connection whose open failed.)
            (None, None) => return Err(Fail::code(SQLITE_MISUSE)),
            (None, Some(name)) => {
                let mut n = 0;
                loop {
                    match name.open(Arc::clone(&self.stop)) {
                        Ok(s) => break s,
                        Err(OpenError::CantOpen) => return Err(Fail::code(SQLITE_CANTOPEN)),
                        Err(OpenError::Busy) if self.wait(n) => n += 1,
                        Err(OpenError::Busy) => return Err(Fail::code(SQLITE_BUSY)),
                    }
                }
            }
        };
        let mut conn = block_on(Connection::open(store, config())).map_err(|e| match e {
            Error::Storage(Fault::ReadOnly) => Fail::code(SQLITE_READONLY),
            Error::Storage(_) => Fail::code(SQLITE_IOERR),
            e => Fail::new(e.result_code().get(), e.message()),
        })?;
        self.functions.register(&mut conn)?;
        self.collations.register(&mut conn)?;
        self.busy.apply(&mut conn);
        self.conn = Box::into_raw(Box::new(conn));
        Ok(())
    }

    /// Ends the live statement's hold on the engine. What a running
    /// query has left to return is read now; a write by another statement
    /// would otherwise change the pages under its cursor. (SQLite leaves
    /// undefined whether such a query sees the write: this one does not.)
    pub fn park(&mut self) {
        if self.live.is_none() {
            return;
        }
        let _inside = self.enter();
        let Some(mut live) = self.live.take() else {
            return;
        };
        // SAFETY: a live statement's owner is dropped before it is freed.
        let owner = unsafe { &mut *live.owner };
        if owner.phase != Phase::Row || owner.parked.is_some() {
            return;
        }
        let mut rows = VecDeque::new();
        let mut size = 0;
        let end = loop {
            match block_on(live.stmt.step()) {
                Ok(Step::Row) => {
                    let row: Vec<Val> = (0..live.stmt.column_count())
                        .map(|i| live.stmt.column_value(i).map_or(Val::Null, |v| Val::of(v)))
                        .collect();
                    size += row.iter().map(|v| v.size() + 32).sum::<usize>();
                    rows.push_back(row);
                    if size > PARK_LIMIT {
                        break Err(Fail::code(SQLITE_NOMEM));
                    }
                }
                Ok(Step::Done) => break Ok(()),
                Err(e) => break Err(fail_of(&e, live.stmt.connection(), &owner.run)),
            }
        };
        owner.parked = Some(Parked { rows, end });
    }

    /// Prepares `owner`'s statement on the engine and makes it live.
    pub fn compile(&mut self, owner: *mut sqlite3_stmt, sql: &str) -> Result<(), Fail> {
        self.engine()?;
        let _inside = self.enter();
        let conn = self.conn;
        // SAFETY: `conn` stays boxed at this address, and is not touched
        // but through the statement, until `live` is dropped: `engine`
        // parks first, `peek` goes through the statement, and `Drop` and
        // `shut` drop `live` before `conn`.
        let r = block_on(unsafe { &mut *conn }.prepare(sql));
        match r {
            Ok(stmt) => {
                self.live = Some(Live {
                    owner,
                    stmt: Box::new(stmt),
                });
                Ok(())
            }
            // SAFETY: the failed prepare's borrow has ended.
            Err(e) => Err(fail_of(&e, unsafe { &*conn }, sql)),
        }
    }

    /// The live statement of `owner`, if it is the live one.
    pub fn live_of(&mut self, owner: *mut sqlite3_stmt) -> Option<&mut Statement<'static, Store>> {
        self.live
            .as_mut()
            .filter(|l| l.owner == owner)
            .map(|l| &mut *l.stmt)
    }

    /// The failure `e` of the live statement.
    pub fn live_fail(&self, e: &Error<Fault>, sql: &str) -> Fail {
        self.peek()
            .map_or(Fail::code(SQLITE_ERROR), |c| fail_of(e, c, sql))
    }

    /// Runs one statement and returns its rows.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Vec<Val>>, Fail> {
        self.engine()?;
        let _inside = self.enter();
        let conn = self.engine()?;
        let mut rows = Vec::new();
        let r = block_on(async {
            let mut st = conn.prepare(sql).await?;
            while st.step().await? == Step::Row {
                rows.push(
                    (0..st.column_count())
                        .map(|i| st.column_value(i).map_or(Val::Null, |v| Val::of(v)))
                        .collect(),
                );
            }
            Ok(())
        });
        match r {
            Ok(()) => Ok(rows),
            Err(e) => Err(fail_of(&e, conn, sql)),
        }
    }

    /// The first value of a query, as an integer.
    pub fn query_int(&mut self, sql: &str) -> Result<i64, Fail> {
        let rows = self.query(sql)?;
        Ok(match rows.first().and_then(|r| r.first()) {
            Some(Val::Int(i)) => *i,
            _ => 0,
        })
    }

    /// Closes the engine's connection.
    pub fn shut(&mut self) {
        self.drop_live();
        if !self.conn.is_null() {
            let _inside = self.enter();
            // SAFETY: from `Box::into_raw`, and nothing borrows it now.
            let c = unsafe { Box::from_raw(self.conn) };
            self.conn = ptr::null_mut();
            // (An error leaves a log or journal for the next open.)
            let _ = block_on((*c).close());
        }
    }

    /// Whether a statement other than `but` is between its first row and
    /// its end.
    pub fn others_running(&self, but: *const sqlite3_stmt) -> bool {
        self.stmts.iter().any(|&s| {
            // SAFETY: the list holds live statements.
            !ptr::eq(s, but) && unsafe { (*s).phase == Phase::Row }
        })
    }

    pub fn stop(&self) -> &Stop {
        &self.stop
    }

    /// The databases of the connection, in SQLite's order: main, temp,
    /// then the attached ones.
    pub fn databases(&self) -> Vec<Vec<u8>> {
        let mut v = vec![b"main".to_vec(), b"temp".to_vec()];
        if let Some(c) = self.peek() {
            v.extend(c.attached_names().map(<[u8]>::to_vec));
        }
        v
    }

    /// The index of the database called `name`; main for `None`.
    ///
    /// # Safety
    ///
    /// `name` is null or a C string.
    pub unsafe fn index_of(&self, name: *const c_char) -> Option<usize> {
        if name.is_null() {
            return Some(0);
        }
        // SAFETY: the caller's promise.
        let n = unsafe { CStr::from_ptr(name) }.to_bytes();
        // SAFETY: as `SQLITE_DBCONFIG_MAINDBNAME` asks of its argument.
        let alias = !self.main_name.is_null()
            && unsafe { CStr::from_ptr(self.main_name) }
                .to_bytes()
                .eq_ignore_ascii_case(n);
        if alias {
            return Some(0);
        }
        self.databases()
            .iter()
            .position(|d| d.eq_ignore_ascii_case(n))
    }

    /// Keeps `b` for the connection's life and returns it as a C string.
    pub fn keep(&mut self, b: Vec<u8>) -> *const c_char {
        if let Some(k) = self.names.iter().find(|k| k.bytes() == b) {
            return k.ptr();
        }
        self.names.push(Buf::from_vec(b));
        self.names.last().map_or(ptr::null(), |k| k.ptr())
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        self.shut();
    }
}

/// A database name in double quotes.
pub fn quoted(name: &[u8]) -> String {
    format!("\"{}\"", String::from_utf8_lossy(name).replace('"', "\"\""))
}

/// Runs `f` with the connection's mutex held; MISUSE for a bad pointer.
///
/// # Safety
///
/// As for [`sqlite3::of`]; `f` keeps no state across application calls.
pub unsafe fn with(db: *mut sqlite3, f: impl FnOnce(&mut Db) -> c_int) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { with_or(db, SQLITE_MISUSE, f) }
}

/// [`with`], returning `bad` for a bad pointer and while the engine runs.
///
/// # Safety
///
/// As for [`with`].
pub unsafe fn with_or<T>(db: *mut sqlite3, bad: T, f: impl FnOnce(&mut Db) -> T) -> T {
    // SAFETY: the caller's promise.
    unsafe {
        match sqlite3::of(db) {
            Some(d) => {
                let _held = d.hold();
                if d.stop.running.get() {
                    return bad;
                }
                f(d.db())
            }
            None => bad,
        }
    }
}

fn open(name: &[u8], out: *mut *mut sqlite3, flags: c_int, vfs: Option<&[u8]>) -> c_int {
    crate::config::sqlite3_initialize();
    let stop = Arc::new(Stop::default());
    let mut db = Db::new(Arc::clone(&stop));
    db.extended = flags & SQLITE_OPEN_EXRESCODE != 0;
    let uri = OPEN_URI.load(Relaxed) || flags & SQLITE_OPEN_URI != 0;
    stop.uri.store(uri, Relaxed);
    let rc = match db.open_name(name, flags, uri, vfs) {
        Ok(()) => SQLITE_OK,
        Err(f) => db.fail(f),
    };
    let p = Box::into_raw(Box::new(sqlite3 {
        magic: AtomicU32::new(OPEN),
        mutex: sqlite3_mutex::new(),
        stop,
        client: UnsafeCell::new(Vec::new()),
        inner: UnsafeCell::new(db),
    }));
    // SAFETY: the callers checked `out`.
    unsafe { out.write(p) };
    rc
}

impl Db {
    fn open_name(
        &mut self,
        name: &[u8],
        flags: c_int,
        uri: bool,
        vfs: Option<&[u8]>,
    ) -> Result<(), Fail> {
        // READONLY, READWRITE or READWRITE|CREATE.
        if !matches!(flags & 7, 1 | 2 | 6) {
            return Err(Fail::code(SQLITE_MISUSE));
        }
        if let Some(v) = vfs.filter(|v| !uri::known_vfs(v)) {
            return Err(Fail::new(SQLITE_ERROR, [b"no such vfs: ", v].concat()));
        }
        let name = uri::parse(name, flags, uri).map_err(|e| Fail::new(e.0, e.1))?;
        if name.memory() && name.flags & SQLITE_OPEN_SHAREDCACHE != 0 {
            return Err(Fail::new(
                SQLITE_ERROR,
                "hipp does not share an in-memory database between connections",
            ));
        }
        let mut full = Vec::new();
        if !name.private() {
            let path = bytes_path(&name.file).ok_or(Fail::code(SQLITE_CANTOPEN))?;
            let link = name.flags & SQLITE_OPEN_NOFOLLOW != 0
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink());
            if link {
                return Err(Fail::code(SQLITE_CANTOPEN));
            }
            self.read_only = match Store::probe(&path, name.mode()) {
                Ok(ro) => ro,
                Err(_) => return Err(Fail::code(SQLITE_CANTOPEN)),
            };
            full = std::fs::canonicalize(&path)
                .unwrap_or(path)
                .into_os_string()
                .into_encoded_bytes();
        }
        let params: &[_] = if full.is_empty() { &[] } else { &name.params };
        self.filename = uri::database_filename(&full, params);
        // (Opened later by its full name, wherever the process is then.)
        self.name = Some(Name {
            file: if full.is_empty() {
                name.file.clone()
            } else {
                full
            },
            ..name
        });
        Ok(())
    }
}

/// Opens the database `name`, creating it if need be.
///
/// # Safety
///
/// `name` is null (a temporary database) or a C string; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open(name: *const c_char, out: *mut *mut sqlite3) -> c_int {
    let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;
    // SAFETY: the caller's promise.
    unsafe { sqlite3_open_v2(name, out, flags, ptr::null()) }
}

/// # Safety
///
/// `name` is null or a UTF-16 string; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open16(name: *const c_void, out: *mut *mut sqlite3) -> c_int {
    if out.is_null() {
        return SQLITE_MISUSE;
    }
    let name = if name.is_null() {
        Vec::new()
    } else {
        // SAFETY: the caller's promise.
        from_utf16(unsafe { wide_bytes(name) }, NATIVE, false)
    };
    // (A new database is UTF-16 in SQLite then: its text encoding, which
    // `PRAGMA encoding` reports, stays UTF-8 here.)
    guard(SQLITE_NOMEM, || {
        open(&name, out, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, None)
    })
}

/// # Safety
///
/// As for [`sqlite3_open`]; `vfs` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open_v2(
    name: *const c_char,
    out: *mut *mut sqlite3,
    flags: c_int,
    vfs: *const c_char,
) -> c_int {
    if out.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the caller's promise.
    let (name, vfs) = unsafe {
        out.write(ptr::null_mut());
        let s = |z: *const c_char| (!z.is_null()).then(|| CStr::from_ptr(z).to_bytes());
        (s(name).unwrap_or(b""), s(vfs))
    };
    guard(SQLITE_NOMEM, || open(name, out, flags, vfs))
}

unsafe fn close(p: *mut sqlite3, zombie: bool) -> c_int {
    if p.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: the caller's promise.
    unsafe {
        let Some(d) = sqlite3::of(p) else {
            return SQLITE_MISUSE;
        };
        let held = d.hold();
        if d.stop.running.get() {
            return SQLITE_MISUSE;
        }
        let trace = d.db().trace;
        if let Trace::V2(mask, f, arg) = trace
            && mask & SQLITE_TRACE_CLOSE != 0
        {
            f(SQLITE_TRACE_CLOSE, arg, p.cast(), ptr::null_mut());
        }
        if !d.db().stmts.is_empty() && !zombie {
            return d.db().fail(Fail::new(
                SQLITE_BUSY,
                "unable to close due to unfinalized statements or unfinished backups",
            ));
        }
        // (Dropped with no reference to the state in use: they call the
        // application.)
        let client = core::mem::take(&mut *d.client.get());
        drop(client);
        d.magic.store(ZOMBIE, Relaxed);
        let last = d.db().stmts.is_empty();
        drop(held);
        if last {
            drop(Box::from_raw(p));
        }
    }
    SQLITE_OK
}

/// Frees a zombie connection whose last statement is gone.
///
/// # Safety
///
/// `p` is a connection not yet freed, its mutex not held by this thread.
pub unsafe fn reap(p: *mut sqlite3) {
    // SAFETY: the caller's promise.
    unsafe {
        let d = &*p;
        let held = d.hold();
        let gone = d.magic.load(Relaxed) == ZOMBIE && d.db().stmts.is_empty();
        drop(held);
        if gone {
            drop(Box::from_raw(p));
        }
    }
}

/// Closes the connection; busy while it has statements.
///
/// # Safety
///
/// `db` is null or a connection not yet closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    guard(SQLITE_ERROR, || unsafe { close(db, false) })
}

/// Closes the connection once its last statement is finalized.
///
/// # Safety
///
/// As for [`sqlite3_close`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close_v2(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    guard(SQLITE_ERROR, || unsafe { close(db, true) })
}

/// `sqlite3_errmsg()` in a function that asks why its call was refused.
const INSIDE: &CStr = c"hipp cannot use a connection from inside an SQL function it runs";

/// The state of a connection that may be a zombie, for the error calls.
unsafe fn any<T>(p: *mut sqlite3, null: T, inside: T, f: impl FnOnce(&mut Db) -> T) -> T {
    // SAFETY: the callers' promise.
    unsafe {
        match p.as_ref() {
            Some(d) => {
                let _held = d.hold();
                if d.stop.running.get() {
                    return inside;
                }
                f(d.db())
            }
            None => null,
        }
    }
}

macro_rules! db_fns {
    ($($(#[$m:meta])* $name:ident($($a:ident: $t:ty),*) -> $r:ty, $bad:expr, $f:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// `db` is null or a live connection, and each other pointer is
        /// what `sqlite3.h` asks for.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(db: *mut sqlite3 $(, $a: $t)*) -> $r {
            // SAFETY: the caller's promise.
            unsafe { with_or(db, $bad, $f) }
        }
    )*};
}

/// The last call's result code.
///
/// # Safety
///
/// `db` is null or a connection not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errcode(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { any(db, SQLITE_NOMEM, SQLITE_MISUSE, |d| d.mask(d.err.code)) }
}

/// # Safety
///
/// As for [`sqlite3_errcode`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extended_errcode(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { any(db, SQLITE_NOMEM, SQLITE_MISUSE, |d| d.err.code) }
}

/// The last call's message, valid until the next call.
///
/// # Safety
///
/// As for [`sqlite3_errcode`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char {
    // SAFETY: the caller's promise.
    unsafe {
        any(
            db,
            errstr(SQLITE_NOMEM).as_ptr(),
            INSIDE.as_ptr(),
            |d| match &d.err.msg {
                Some(m) if d.err.code != SQLITE_OK => m.ptr(),
                _ => errstr(d.err.code).as_ptr(),
            },
        )
    }
}

/// # Safety
///
/// As for [`sqlite3_errcode`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg16(db: *mut sqlite3) -> *const c_void {
    // SAFETY: the caller's promise.
    unsafe {
        any(db, ptr::null(), ptr::null(), |d| {
            let e = &mut d.err;
            let text = match &e.msg {
                Some(m) if e.code != SQLITE_OK => m.bytes(),
                _ => errstr(e.code).to_bytes(),
            };
            e.msg16
                .get_or_insert_with(|| Buf::from_vec(to_utf16(text, NATIVE)))
                .ptr()
                .cast()
        })
    }
}

/// The byte offset of the last error in its SQL, or -1.
///
/// # Safety
///
/// As for [`sqlite3_errcode`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_error_offset(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe {
        any(
            db,
            -1,
            -1,
            |d| if d.err.code == 0 { -1 } else { d.err.offset },
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_errstr(rc: c_int) -> *const c_char {
    errstr(rc).as_ptr()
}

db_fns! {
    /// Sets what `sqlite3_errcode()` and `sqlite3_errmsg()` return.
    sqlite3_set_errmsg(rc: c_int, msg: *const c_char) -> c_int, SQLITE_MISUSE, |d| {
        if msg.is_null() {
            d.set_code(rc);
        } else {
            d.fail(Fail::new(rc, CStr::from_ptr(msg).to_bytes()));
        }
        SQLITE_OK
    };
    /// Whether calls return extended result codes.
    sqlite3_extended_result_codes(on: c_int) -> c_int, SQLITE_MISUSE, |d| {
        d.extended = on != 0;
        SQLITE_OK
    };
    /// Sets what `sqlite3_last_insert_rowid()` returns.
    sqlite3_set_last_insert_rowid(rowid: i64) -> (), (), |d| {
        if d.ensure_open().is_ok()
            && let Some(c) = d.peek()
        {
            c.set_last_insert_rowid(rowid);
        }
    };
    /// Sets the function asked whether to wait for a busy file.
    sqlite3_busy_handler(
        f: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
        arg: *mut c_void
    ) -> c_int, SQLITE_MISUSE, |d| {
        d.set_busy(f.map_or(Busy::Fail, |f| Busy::Ask(f, arg)))
    };
    /// Waits up to `ms` for a busy file.
    sqlite3_busy_timeout(ms: c_int) -> c_int, SQLITE_MISUSE, |d| {
        d.set_busy(if ms > 0 { Busy::Wait(ms) } else { Busy::Fail })
    };
    /// A no-op, as in SQLite's default build.
    sqlite3_setlk_timeout(ms: c_int, _flags: c_int) -> c_int, SQLITE_MISUSE, |_| {
        if ms < -1 { SQLITE_RANGE } else { SQLITE_OK }
    };
    /// Calls `f` about every `n` page reads and rows; it stops the
    /// statement by returning nonzero.
    sqlite3_progress_handler(
        n: c_int,
        f: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
        arg: *mut c_void
    ) -> (), (), |d| {
        d.stop.progress.set(match (f, u32::try_from(n)) {
            (Some(f), Ok(n)) if n > 0 => Some((f, n, arg)),
            _ => None,
        });
    };
    /// Reports statements, rows and the close to `f`.
    sqlite3_trace_v2(
        mask: c_uint,
        f: Option<unsafe extern "C" fn(c_uint, *mut c_void, *mut c_void, *mut c_void) -> c_int>,
        arg: *mut c_void
    ) -> c_int, SQLITE_MISUSE, |d| {
        d.trace = match f {
            Some(f) if mask != 0 => Trace::V2(mask, f, arg),
            _ => Trace::Off,
        };
        d.trace_arg = arg;
        d.profile = None;
        SQLITE_OK
    };
    /// Reports each statement's text, its parameters filled in. This and
    /// `sqlite3_profile()` turn each other off, as in SQLite.
    sqlite3_trace(
        f: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
        arg: *mut c_void
    ) -> *mut c_void, ptr::null_mut(), |d| {
        d.trace = f.map_or(Trace::Off, |f| Trace::V1(f, arg));
        d.profile = None;
        core::mem::replace(&mut d.trace_arg, arg)
    };
    /// Reports each statement's text and run time.
    sqlite3_profile(f: Option<ProfileFn>, arg: *mut c_void) -> *mut c_void, ptr::null_mut(), |d| {
        d.profile = f.map(|f| (f, arg));
        if let Trace::V1(..) = d.trace {
            d.trace = Trace::Off;
        }
        core::mem::replace(&mut d.profile_arg, arg)
    };
    /// The statement before `stmt` in the connection's list, from the
    /// newest.
    sqlite3_next_stmt(stmt: *mut sqlite3_stmt) -> *mut sqlite3_stmt, ptr::null_mut(), |d| {
        let end = if stmt.is_null() {
            d.stmts.len()
        } else {
            d.stmts.iter().position(|&s| s == stmt).unwrap_or(0)
        };
        end.checked_sub(1).map_or(ptr::null_mut(), |i| d.stmts[i])
    };
    /// The `n`-th database's name.
    sqlite3_db_name(n: c_int) -> *const c_char, ptr::null(), |d| {
        if n == 0 && !d.main_name.is_null() {
            return d.main_name;
        }
        let mut names = d.databases();
        match usize::try_from(n) {
            Ok(n) if n < names.len() => {
                let b = names.swap_remove(n);
                d.keep(b)
            }
            _ => ptr::null(),
        }
    };
    /// A database's file name (a `sqlite3_filename`), empty for one
    /// without a file.
    sqlite3_db_filename(name: *const c_char) -> *const c_char, ptr::null(), |d| {
        let file = match d.index_of(name) {
            None => return ptr::null(),
            Some(0) => return d.filename.as_ptr().add(4).cast(),
            Some(1) if d.peek().is_none_or(|c| c.temp_db().is_none()) => return ptr::null(),
            Some(1) => Vec::new(),
            Some(n) => d
                .peek()
                .and_then(|c| c.attached_db(n - 2))
                .map_or_else(Vec::new, |(_, c)| hipp::Storage::file_name(c.storage()).to_vec()),
        };
        d.keep(uri::database_filename(&file, &[])).byte_add(4)
    };
    /// 1 for a read-only database, 0 for a writable one, -1 for none.
    sqlite3_db_readonly(name: *const c_char) -> c_int, -1, |d| match d.index_of(name) {
        None => -1,
        Some(0) => c_int::from(d.read_only),
        Some(1) => 0,
        Some(n) => d
            .peek()
            .and_then(|c| c.attached_db(n - 2))
            .map_or(0, |(_, c)| c_int::from(hipp::Storage::read_only(c.storage()))),
    };
    /// Whether a read or write transaction is open.
    sqlite3_txn_state(name: *const c_char) -> c_int, -1, |d| {
        let n = if name.is_null() { None } else {
            match d.index_of(name) {
                None => return -1,
                n => n,
            }
        };
        let writing = d.peek().is_some_and(|c| match n {
            None => c.in_transaction()
                || (0..).map_while(|i| c.attached_db(i)).any(|(_, a)| a.in_transaction()),
            Some(0) => c.in_transaction(),
            Some(1) => c.temp_db().is_some_and(Connection::in_transaction),
            Some(n) => c.attached_db(n - 2).is_some_and(|(_, a)| a.in_transaction()),
        });
        let reading = |c: &Connection<Store>| c.in_read_transaction();
        let locked = || d.peek().is_some_and(|c| match n {
            None => reading(c)
                || (0..).map_while(|i| c.attached_db(i)).any(|(_, a)| reading(a)),
            Some(0) => reading(c),
            Some(1) => false,
            Some(n) => c.attached_db(n - 2).is_some_and(|(_, a)| reading(a)),
        });
        if writing {
            SQLITE_TXN_WRITE
        } else if locked() || (n != Some(1) && d.stmts.iter().any(|&s| (*s).reading())) {
            SQLITE_TXN_READ
        } else {
            SQLITE_TXN_NONE
        }
    };
    /// Memory hipp could give back: none is kept beyond its page cache.
    sqlite3_db_release_memory() -> c_int, SQLITE_MISUSE, |_| SQLITE_OK;
}

/// The connection's counters, now or as they were when the engine
/// started if it is running; zeros for a bad pointer.
unsafe fn seen(db: *mut sqlite3) -> Seen {
    // SAFETY: the callers' promise.
    unsafe {
        sqlite3::of(db).map_or_else(Seen::default, |d| {
            let _held = d.hold();
            if d.stop.running.get() {
                d.stop.seen.get()
            } else {
                d.db().seen()
            }
        })
    }
}

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident -> $r:ty = $f:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// `db` is null or a live connection.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(db: *mut sqlite3) -> $r {
            let get: fn(Seen) -> $r = $f;
            // SAFETY: the caller's promise.
            get(unsafe { seen(db) })
        }
    )*};
}

counters! {
    /// The rowid of the last row inserted.
    sqlite3_last_insert_rowid -> i64 = |s| s.rowid;
    /// The rows the last INSERT, UPDATE or DELETE changed.
    sqlite3_changes64 -> i64 = |s| s.changes;
    sqlite3_changes -> c_int = |s| s.changes as c_int;
    /// The rows changed since the connection opened.
    sqlite3_total_changes64 -> i64 = |s| s.total;
    sqlite3_total_changes -> c_int = |s| s.total as c_int;
}

/// 0 inside BEGIN ... COMMIT, else 1.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_autocommit(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { c_int::from(sqlite3::of(db).is_some() && !seen(db).explicit) }
}

/// Reads a limit, and sets it when `value` is not negative.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_limit(db: *mut sqlite3, id: c_int, value: c_int) -> c_int {
    let Some(k) = usize::try_from(id).ok().filter(|&k| k < LIMITS.len()) else {
        return -1;
    };
    // SAFETY: the caller's promise.
    unsafe {
        if sqlite3::of(db).is_none() {
            return -1;
        }
        let old = seen(db).limits[k];
        if value >= 0 {
            let min = if id == SQLITE_LIMIT_LENGTH { 30 } else { 0 };
            with(db, |d| {
                d.limits[k] = value.clamp(min, LIMITS[k]);
                SQLITE_OK
            });
        }
        old
    }
}

/// Whether a call to `sqlite3_interrupt()` is in effect.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_is_interrupted(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { sqlite3::of(db) }.map_or(0, |d| c_int::from(d.stop.interrupt.load(Relaxed)))
}

/// The data kept under `name`.
///
/// # Safety
///
/// `db` is a live connection, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_clientdata(
    db: *mut sqlite3,
    name: *const c_char,
) -> *mut c_void {
    // SAFETY: the caller's promise; the list is used under the mutex, by
    // no reference that a call into the application outlives.
    unsafe {
        let Some(d) = sqlite3::of(db) else {
            return ptr::null_mut();
        };
        let _held = d.hold();
        let n = CStr::from_ptr(name).to_bytes();
        let list = &*d.client.get();
        list.iter()
            .find(|c| c.name == n)
            .map_or(ptr::null_mut(), |c| c.data)
    }
}

/// Stops the running statements. May be called from any thread.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_interrupt(db: *mut sqlite3) {
    // SAFETY: the caller's promise. (The mutex is not taken: the
    // statement to stop holds it.)
    if let Some(d) = unsafe { sqlite3::of(db) } {
        d.stop.interrupt.store(true, Relaxed);
    }
}

/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_mutex(db: *mut sqlite3) -> *mut sqlite3_mutex {
    // SAFETY: the caller's promise.
    unsafe { db.as_ref() }.map_or(ptr::null_mut(), |d| ptr::from_ref(&d.mutex).cast_mut())
}

/// Keeps `data` with the connection under `name`, in place of what was
/// there; null removes it.
///
/// # Safety
///
/// `db` is a live connection, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_clientdata(
    db: *mut sqlite3,
    name: *const c_char,
    data: *mut c_void,
    del: Option<Destructor>,
) -> c_int {
    // SAFETY: the caller's promise. The old data's destructor runs with
    // no reference to the state in use.
    unsafe {
        let Some(d) = sqlite3::of(db) else {
            return SQLITE_MISUSE;
        };
        let _held = d.hold();
        let n = CStr::from_ptr(name).to_bytes();
        let at = (*d.client.get()).iter().position(|c| c.name == n);
        let old = at.map(|i| (*d.client.get()).remove(i));
        drop(old);
        if !data.is_null() {
            (*d.client.get()).push(ClientData {
                name: n.to_vec(),
                data,
                del,
            });
        }
    }
    SQLITE_OK
}

/// The arguments of `sqlite3_db_config()`, from `csrc/variadic.c`.
///
/// # Safety
///
/// `db` is null or a live connection; `out` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_db_config(
    db: *mut sqlite3,
    op: c_int,
    onoff: c_int,
    p: *mut c_void,
    out: *mut c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    let set = |v: c_int| unsafe {
        if !out.is_null() {
            out.write(v);
        }
    };
    let run = |d: &mut Db| {
        // The settings that are pragmas.
        let pragma = match op {
            1000 => {
                d.main_name = p.cast_const().cast();
                return SQLITE_OK;
            }
            // (There is no lookaside memory to size.)
            1001 => return SQLITE_OK,
            1002 => "foreign_keys",
            1012 => "legacy_alter_table",
            1017 => "trusted_schema",
            // Fixed at what hipp does: 1 for triggers, defensive mode,
            // double-quoted strings, views and ATTACH's rights; 0 for the rest. Asking for the other
            // setting is an error.
            1003 | 1010 | 1013 | 1014 | 1015 | 1020 | 1021 | 1022 => {
                set(1);
                return if onoff == 0 { SQLITE_ERROR } else { SQLITE_OK };
            }
            1004..=1009 | 1011 | 1016 | 1018 | 1019 => {
                set(0);
                return if onoff > 0 { SQLITE_ERROR } else { SQLITE_OK };
            }
            // FP_DIGITS: numbers print with 17 digits.
            1023 => {
                set(17);
                return if onoff > 3 && onoff < 24 && onoff != 17 {
                    SQLITE_ERROR
                } else {
                    SQLITE_OK
                };
            }
            _ => return SQLITE_ERROR,
        };
        let r = (|| {
            if onoff >= 0 {
                d.query(&format!("PRAGMA {pragma} = {}", c_int::from(onoff > 0)))?;
            }
            d.query_int(&format!("PRAGMA {pragma}"))
        })();
        match r {
            Ok(v) => {
                set(v as c_int);
                SQLITE_OK
            }
            Err(f) => d.fail(f),
        }
    };
    // SAFETY: the caller's promise.
    guard(SQLITE_ERROR, || unsafe { with(db, run) })
}

/// The pages of the main database in memory from `sqlite3_malloc()`, or
/// null if only their `size` is wanted.
fn image(d: &mut Db, size_only: bool, size: &dyn Fn(i64)) -> *mut u8 {
    let Ok(c) = d.engine() else {
        return ptr::null_mut();
    };
    let pager = c.pager_mut();
    let n = pager.page_count();
    let page = pager.page_size() as usize;
    let total = page * n as usize;
    size(total as i64);
    if size_only {
        // SQLITE_SERIALIZE_NOCOPY: there is no copy to lend.
        return ptr::null_mut();
    }
    let out = mem::sqlite3_malloc64(total as u64).cast::<u8>();
    if out.is_null() {
        return out;
    }
    for i in 0..n {
        // SAFETY: page `i` of the `n` the block holds.
        unsafe {
            let to = out.add(page * i as usize);
            match block_on(pager.load(i + 1)) {
                Ok(f) => {
                    let data = pager.frame_data(f);
                    ptr::copy_nonoverlapping(data.as_ptr(), to, page.min(data.len()));
                }
                Err(_) => ptr::write_bytes(to, 0, page),
            }
        }
    }
    out
}

/// The main or an attached database as the bytes of its file.
///
/// # Safety
///
/// `db` is a live connection, `schema` null or a C string, `size` null or
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_serialize(
    db: *mut sqlite3,
    schema: *const c_char,
    size: *mut i64,
    flags: c_uint,
) -> *mut u8 {
    // SAFETY: the caller's promise.
    let set = |n: i64| unsafe {
        if !size.is_null() {
            size.write(n);
        }
    };
    set(-1);
    guard(ptr::null_mut(), || {
        // SAFETY: the caller's promise.
        unsafe {
            with_or(db, ptr::null_mut(), |d| {
                // (Only the main database's pages can be read here.)
                if d.index_of(schema) != Some(0) {
                    return ptr::null_mut();
                }
                // (One read of the file for all of its pages.)
                let ours = d.engine().is_ok_and(|c| !c.in_explicit_transaction());
                if ours && d.query("BEGIN").is_err() {
                    return ptr::null_mut();
                }
                let out = match d.query("SELECT count(*) FROM main.sqlite_schema") {
                    Ok(_) => image(d, flags & 1 != 0, &set),
                    Err(_) => ptr::null_mut(),
                };
                if ours {
                    let _ = d.query("COMMIT");
                }
                out
            })
        }
    })
}

/// Makes the main database the `n` bytes at `data`, in memory.
///
/// # Safety
///
/// `db` is a live connection, `schema` null or a C string; `data` holds
/// `n` bytes, from `sqlite3_malloc()` when they are to be freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_deserialize(
    db: *mut sqlite3,
    schema: *const c_char,
    data: *mut u8,
    n: i64,
    _room: i64,
    flags: c_uint,
) -> c_int {
    // SAFETY: the caller's promise.
    let rc = guard(SQLITE_ERROR, || unsafe {
        with(db, |d| {
            if d.index_of(schema) != Some(0) {
                return SQLITE_ERROR;
            }
            if d.others_running(ptr::null())
                || d.peek()
                    .is_some_and(|c| c.in_transaction() || c.in_explicit_transaction())
            {
                return d.fail(Fail::code(SQLITE_BUSY));
            }
            let bytes = match usize::try_from(n) {
                Ok(n) if n > 0 && !data.is_null() => core::slice::from_raw_parts(data, n).to_vec(),
                _ => Vec::new(),
            };
            d.shut();
            d.image = Some((bytes, flags & 4 != 0));
            d.read_only = false;
            d.filename = uri::database_filename(b"", &[]);
            d.set_code(SQLITE_OK)
        })
    });
    if flags & 1 != 0 {
        // SAFETY: FREEONCLOSE hands the block over; it was copied.
        unsafe { mem::sqlite3_free(data.cast()) }
    }
    rc
}
