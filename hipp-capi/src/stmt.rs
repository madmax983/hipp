//! Prepared statements (`sqlite3_stmt`): preparing, binding, stepping
//! and reading columns.
//!
//! The SQL, the bound values and the current row live here, so a
//! statement survives the engine taking its own away ([`Db::park`]): it
//! is prepared again, with the same values, when it next runs.

use core::ffi::{CStr, c_char, c_int, c_uchar, c_uint, c_void};
use core::ptr;
use std::collections::VecDeque;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use hipp::storage::block_on;
use hipp::{OwnedValue, Step, Value};

use crate::abi::*;
use crate::collation;
use crate::db::{Db, Fail, Trace, reap, sqlite3, sqlite3_extended_errcode, with};
use crate::printf::{bounded, log};
use crate::text::{Kind, first_statement, token, top_words};
use crate::value::*;
use crate::{guard, mem};

/// Where a statement is in its execution.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Prepared or reset: values may be bound.
    Ready,
    /// Started, with rows possibly to come.
    Row,
    /// Finished or failed, and not reset yet.
    Halt,
}

/// What a running query had left when it gave the engine up.
#[derive(Debug)]
pub struct Parked {
    pub rows: VecDeque<Vec<Val>>,
    pub end: Result<(), Fail>,
}

/// A column's name and declared type.
struct Column {
    name: Buf,
    decl: Option<Buf>,
    name16: Option<Buf>,
    decl16: Option<Buf>,
}

/// `EXPLAIN` as the statement has it, or as `sqlite3_stmt_explain()` set.
const EXPLAIN_NONE: c_int = 0;
const EXPLAIN_PLAN: c_int = 2;

/// A prepared statement.
#[allow(non_camel_case_types)]
pub struct sqlite3_stmt {
    db: *mut sqlite3,
    /// The text `sqlite3_sql()` returns.
    sql: Buf,
    /// What the engine runs: the statement without what is around it.
    pub run: String,
    pub phase: Phase,
    pub parked: Option<Parked>,
    /// The last execution's failure, for reset and finalize to repeat.
    failed: Option<Fail>,
    /// Whether it has run since it was last reset.
    ran: bool,
    /// Prepared by `sqlite3_prepare()`: a failing step says only
    /// `SQLITE_ERROR`, and reset has the detail.
    legacy: bool,
    names: Vec<Option<Buf>>,
    binds: Vec<sqlite3_value>,
    row: Vec<sqlite3_value>,
    cols: usize,
    columns: Option<Vec<Column>>,
    kind: What,
    explain: c_int,
    runs: c_int,
    started: Option<Instant>,
}

/// What the statement's words say it does.
struct What {
    readonly: bool,
    /// It reads or writes a table.
    reads: bool,
    /// How it needs the others at rest: what to answer when they are not.
    alone: Option<(Alone, Fail)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Alone {
    /// No other statement running.
    All,
    /// None that reads a table.
    Readers,
    /// None that writes.
    Writers,
}

fn classify(sql: &[u8]) -> What {
    // (An EXPLAIN is as read-only as what it explains.)
    let (explain, from) = explained(sql);
    let sql = &sql[from..];
    let words: Vec<String> = top_words(sql).take(64).collect();
    let w = |i: usize| words.get(i).map_or("", String::as_str);
    let writes = ["INSERT", "UPDATE", "DELETE", "REPLACE"];
    let readonly = match w(0) {
        "SELECT" | "VALUES" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE"
        | "ATTACH" | "DETACH" => true,
        "BEGIN" => !matches!(w(1), "IMMEDIATE" | "EXCLUSIVE"),
        "WITH" => words
            .iter()
            .find(|s| matches!(s.as_str(), "SELECT" | "VALUES") || writes.contains(&s.as_str()))
            .is_none_or(|s| !writes.contains(&s.as_str())),
        "PRAGMA" => {
            // (`schema.name`: the last word before the `=` or `(`.)
            let head: Vec<&[u8]> = sql.split(|&c| c == b'=' || c == b'(').collect();
            let name = head
                .first()
                .and_then(|h| top_words(h).last())
                .unwrap_or_default();
            match name.as_str() {
                "USER_VERSION" | "APPLICATION_ID" | "SCHEMA_VERSION" => head.len() < 2,
                "JOURNAL_MODE" | "WAL_CHECKPOINT" | "INCREMENTAL_VACUUM" => false,
                _ => true,
            }
        }
        _ => false,
    };
    let mut reads = !readonly;
    let mut i = 0;
    while i < sql.len() && !reads {
        let (k, end) = token(sql, i);
        reads = k == Kind::Word && sql[i..end].eq_ignore_ascii_case(b"from");
        i = end;
    }
    let busy = |what: &str| {
        Fail::new(
            SQLITE_BUSY,
            format!("cannot {what} - SQL statements in progress"),
        )
    };
    let alone = match (w(0), w(1)) {
        _ if explain != EXPLAIN_NONE => None,
        ("DROP", "TABLE" | "INDEX") => Some((Alone::Readers, Fail::code(SQLITE_LOCKED))),
        ("VACUUM", _) => Some((
            Alone::All,
            Fail::new(SQLITE_ERROR, "cannot VACUUM - SQL statements in progress"),
        )),
        ("COMMIT" | "END", _) => Some((Alone::Writers, busy("commit transaction"))),
        ("RELEASE", _) => Some((Alone::Writers, busy("release savepoint"))),
        ("SAVEPOINT", _) => Some((Alone::Writers, busy("open savepoint"))),
        _ => None,
    };
    What {
        readonly,
        reads,
        alone,
    }
}

/// How the statement's text begins: [`EXPLAIN_PLAN`], 1 for a plain
/// `EXPLAIN` or [`EXPLAIN_NONE`], and where the statement explained is.
fn explained(sql: &[u8]) -> (c_int, usize) {
    let mut i = 0;
    let mut mode = 0;
    while i < sql.len() {
        let (k, end) = token(sql, i);
        if k != Kind::Space {
            let w = sql[i..end].to_ascii_lowercase();
            mode = match (mode, w.as_slice()) {
                (0, b"explain") => 1,
                (1, b"query") => 3,
                (3, b"plan") => EXPLAIN_PLAN,
                (m, _) => return (m, i),
            };
        }
        i = end;
    }
    (mode, i)
}

/// `sql` with each parameter replaced by what `f` gives for its number.
fn replace_params(
    sql: &[u8],
    names: &[Option<Buf>],
    mut f: impl FnMut(usize, &mut Vec<u8>),
) -> Vec<u8> {
    let mut out = Vec::with_capacity(sql.len());
    let mut next = 1;
    let mut i = 0;
    while i < sql.len() {
        let (k, end) = token(sql, i);
        let t = &sql[i..end];
        i = end;
        if k != Kind::Param {
            out.extend_from_slice(t);
            continue;
        }
        let n = match t {
            b"?" => next,
            [b'?', d @ ..] => core::str::from_utf8(d)
                .ok()
                .and_then(|d| d.parse().ok())
                .unwrap_or(0),
            _ => index_of(names, t),
        };
        next = next.max(n + 1);
        f(n, &mut out);
    }
    out
}

/// The 1-based parameter called `name`, 0 for none.
fn index_of(names: &[Option<Buf>], name: &[u8]) -> usize {
    names
        .iter()
        .position(|n| n.as_ref().is_some_and(|n| n.bytes() == name))
        .map_or(0, |i| i + 1)
}

/// A value as SQL text, for `sqlite3_expanded_sql()`.
fn render(v: &Val, out: &mut Vec<u8>) {
    match v {
        Val::Null => out.extend_from_slice(b"NULL"),
        Val::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Val::Real(r) => {
            let args = [
                OwnedValue::from_value(Value::Text(b"%!.15g")),
                OwnedValue::Real(*r),
            ];
            if let Ok(OwnedValue::Text(t)) = hipp::func::printf::<()>(&args) {
                out.extend_from_slice(t.as_slice());
            }
        }
        Val::Text(t) => {
            // (`%q` stops at a NUL.)
            let b = t.bytes().split(|&c| c == 0).next().unwrap_or(&[]);
            out.push(b'\'');
            for &c in b {
                if c == b'\'' {
                    out.push(c);
                }
                out.push(c);
            }
            out.push(b'\'');
        }
        Val::Zero(n) => out.extend_from_slice(format!("zeroblob({n})").as_bytes()),
        Val::Blob(b) => {
            out.extend_from_slice(b"x'");
            for c in b.bytes() {
                out.extend_from_slice(format!("{c:02x}").as_bytes());
            }
            out.push(b'\'');
        }
    }
}

impl sqlite3_stmt {
    fn expanded(&self) -> Vec<u8> {
        if self.binds.is_empty() {
            return self.sql.bytes().to_vec();
        }
        replace_params(self.sql.bytes(), &self.names, |n, out| {
            match n.checked_sub(1).and_then(|i| self.binds.get(i)) {
                Some(v) => render(v.val(), out),
                None => out.extend_from_slice(b"NULL"),
            }
        })
    }
}

impl Db {
    /// Learns the statement's columns, from the engine's statement or,
    /// where that is away or waits for its values to be planned, from
    /// one prepared to look.
    fn describe(&mut self, p: *mut sqlite3_stmt) {
        // SAFETY: the caller holds the mutex, and `p` is live.
        let s = unsafe { &mut *p };
        let columns = |st: &hipp::Statement<'_, crate::storage::Store>| {
            (0..st.column_count())
                .map(|i| Column {
                    name: Buf::new(st.column_name(i).unwrap_or(b"")),
                    decl: st.column_decltype(i).map(Buf::new),
                    name16: None,
                    decl16: None,
                })
                .collect::<Vec<_>>()
        };
        let mut found = self.live_of(p).map_or_else(Vec::new, |st| columns(st));
        if found.is_empty() && s.may_return() {
            let literal = |_, out: &mut Vec<u8>| out.extend_from_slice(b"1");
            let text = replace_params(s.run.as_bytes(), &s.names, literal);
            let _inside = self.engine().is_ok().then(|| self.enter());
            if let (Ok(conn), Ok(text)) = (self.engine(), String::from_utf8(text)) {
                found =
                    block_on(conn.prepare(&text)).map_or_else(|_| Vec::new(), |st| columns(&st));
            }
        }
        s.cols = found.len();
        s.columns = Some(found);
    }
}

impl sqlite3_stmt {
    /// Whether the statement can have result columns.
    fn may_return(&self) -> bool {
        self.explain != EXPLAIN_NONE
            || top_words(self.run.as_bytes())
                .enumerate()
                .any(|(i, w)| match w.as_str() {
                    "SELECT" | "VALUES" | "WITH" | "PRAGMA" => i == 0,
                    "RETURNING" => true,
                    _ => false,
                })
    }
}

fn prepare(
    d: &mut Db,
    db: *mut sqlite3,
    text: &[u8],
    legacy: bool,
    flags: c_uint,
) -> (Result<*mut sqlite3_stmt, Fail>, usize) {
    let Some((start, end)) = first_statement(text) else {
        return (Ok(ptr::null_mut()), text.len());
    };
    let most = d.limits[SQLITE_LIMIT_SQL_LENGTH as usize] as usize;
    let mut r = if end > most {
        Err(Fail::code(SQLITE_TOOBIG))
    } else {
        compile(d, db, text, start, end, legacy)
    };
    if let Err(f) = &mut r {
        if f.offset >= 0 {
            f.offset += start as c_int;
        }
        // SQLITE_PREPARE_DONT_LOG
        if flags & 0x10 == 0 {
            let m = f
                .msg
                .as_deref()
                .unwrap_or_else(|| errstr(f.code).to_bytes());
            log(f.code, &[m, b" in \"", &text[start..], b"\""].concat());
        }
    }
    (r, end)
}

fn compile(
    d: &mut Db,
    db: *mut sqlite3,
    text: &[u8],
    start: usize,
    end: usize,
    legacy: bool,
) -> Result<*mut sqlite3_stmt, Fail> {
    let run = core::str::from_utf8(&text[start..end])
        .map_err(|_| Fail::new(SQLITE_ERROR, "the SQL text is not valid UTF-8"))?;
    let mut s = Box::new(sqlite3_stmt {
        db,
        sql: Buf::new(&text[..end]),
        run: run.to_owned(),
        phase: Phase::Ready,
        parked: None,
        failed: None,
        ran: false,
        legacy,
        names: Vec::new(),
        binds: Vec::new(),
        row: Vec::new(),
        cols: 0,
        columns: None,
        kind: classify(run.as_bytes()),
        explain: match explained(run.as_bytes()).0 {
            EXPLAIN_PLAN => EXPLAIN_PLAN,
            0 => EXPLAIN_NONE,
            _ => 1,
        },
        runs: 0,
        started: None,
    });
    let p: *mut sqlite3_stmt = &raw mut *s;
    d.compile(p, run)?;
    if let Some(st) = d.live_of(p) {
        s.cols = st.column_count();
        s.names = (1..=st.parameter_count())
            .map(|i| st.parameter_name(i).map(|n| Buf::new(n.as_bytes())))
            .collect();
    }
    let most = d.limits[SQLITE_LIMIT_VARIABLE_NUMBER as usize] as usize;
    if s.names.len() > most {
        d.drop_live();
        return Err(Fail::new(SQLITE_ERROR, "too many SQL variables"));
    }
    s.binds.resize_with(s.names.len(), Default::default);
    let p = Box::into_raw(s);
    if let Some(l) = &mut d.live {
        l.owner = p;
    }
    // SAFETY: just made.
    if unsafe { (*p).cols == 0 && !(*p).binds.is_empty() && (*p).may_return() } {
        d.describe(p);
    }
    d.stmts.push(p);
    Ok(p)
}

/// The `n` bytes at `sql`, or up to its NUL.
unsafe fn sql_text<'a>(sql: *const c_char, n: c_int) -> &'a [u8] {
    // SAFETY: the callers' promise.
    unsafe { bounded(sql, usize::try_from(n).ok()) }
}

unsafe fn prepare_utf8(
    db: *mut sqlite3,
    sql: *const c_char,
    n: c_int,
    legacy: bool,
    flags: c_uint,
    out: *mut *mut sqlite3_stmt,
    tail: *mut *const c_char,
) -> c_int {
    // SAFETY: the callers' promise.
    unsafe {
        if out.is_null() {
            return SQLITE_MISUSE;
        }
        out.write(ptr::null_mut());
        if sql.is_null() {
            return SQLITE_MISUSE;
        }
        let run = |d: &mut Db| {
            let text = sql_text(sql, n);
            if n >= 0 && text.len() > d.limits[SQLITE_LIMIT_SQL_LENGTH as usize] as usize {
                return d.fail(Fail::new(SQLITE_TOOBIG, "statement too long"));
            }
            let (r, end) = prepare(d, db, text, legacy, flags);
            if !tail.is_null() {
                tail.write(sql.add(end));
            }
            d.done(r.map(|p| out.write(p)))
        };
        guard(SQLITE_ERROR, || {
            asking(db, || sql_text(sql, n).to_vec(), || with(db, run))
        })
    }
}

/// Prepares with `run`, and lets the application define the collations
/// that turn out to be missing.
///
/// # Safety
///
/// `db` is null or a live connection.
unsafe fn asking(
    db: *mut sqlite3,
    text: impl FnOnce() -> Vec<u8>,
    run: impl Fn() -> c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    unsafe {
        if !collation::asks(db) {
            return run();
        }
        let text = text();
        let all =
            first_statement(&text).is_none_or(|(start, end)| collation::ask(db, &text[start..end]));
        let rc = run();
        // (A table the statement uses may name another.)
        if all
            && rc & 0xff == SQLITE_ERROR
            && sqlite3_extended_errcode(db) == SQLITE_ERROR_MISSING_COLLSEQ
            && collation::ask_for_schema(db)
        {
            return run();
        }
        rc
    }
}

unsafe fn prepare_utf16(
    db: *mut sqlite3,
    sql: *const c_void,
    n: c_int,
    legacy: bool,
    flags: c_uint,
    out: *mut *mut sqlite3_stmt,
    tail: *mut *const c_void,
) -> c_int {
    // SAFETY: the callers' promise.
    unsafe {
        if out.is_null() {
            return SQLITE_MISUSE;
        }
        out.write(ptr::null_mut());
        if sql.is_null() {
            return SQLITE_MISUSE;
        }
        let run = |d: &mut Db| {
            let text = wide_text(sql, n);
            let (r, end) = prepare(d, db, &text, legacy, flags);
            if !tail.is_null() {
                let used = to_utf16(&text[..end], NATIVE).len();
                tail.write(sql.byte_add(used));
            }
            d.done(r.map(|p| out.write(p)))
        };
        guard(SQLITE_ERROR, || {
            asking(db, || wide_text(sql, n), || with(db, run))
        })
    }
}

/// The UTF-16 text of `n` bytes at `sql`, or up to its NUL, in UTF-8.
unsafe fn wide_text(sql: *const c_void, n: c_int) -> Vec<u8> {
    // SAFETY: the callers' promise.
    unsafe {
        let z = sql.cast::<u8>();
        let mut len = 0;
        while (n < 0 || len < n as usize) && (z.add(len).read() != 0 || z.add(len + 1).read() != 0)
        {
            len += 2;
        }
        from_utf16(core::slice::from_raw_parts(z, len), NATIVE, false)
    }
}

macro_rules! prepares {
    ($($name:ident($c:ty $(, $f:ident)?) = $with:ident, $legacy:expr;)*) => {$(
        /// Compiles the first statement of `sql`.
        ///
        /// # Safety
        ///
        /// `db` is a live connection; `sql` is readable for `n` bytes or
        /// to its NUL; `out` is writable, and `tail` null or writable.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            db: *mut sqlite3,
            sql: *const $c,
            n: c_int,
            $($f: c_uint,)?
            out: *mut *mut sqlite3_stmt,
            tail: *mut *const $c,
        ) -> c_int {
            #[allow(unused_mut, unused_assignments)]
            let mut flags = 0;
            $(flags = $f;)?
            // SAFETY: the caller's promise.
            unsafe { $with(db, sql, n, $legacy, flags, out, tail) }
        }
    )*};
}

prepares! {
    sqlite3_prepare(c_char) = prepare_utf8, true;
    sqlite3_prepare_v2(c_char) = prepare_utf8, false;
    sqlite3_prepare_v3(c_char, prep_flags) = prepare_utf8, false;
    sqlite3_prepare16(c_void) = prepare_utf16, true;
    sqlite3_prepare16_v2(c_void) = prepare_utf16, false;
    sqlite3_prepare16_v3(c_void, prep_flags) = prepare_utf16, false;
}

/// Starts an execution: finds the engine's statement or prepares it
/// again, and gives it the bound values.
fn begin(d: &mut Db, p: *mut sqlite3_stmt) -> Result<(), Fail> {
    // SAFETY: the caller holds the mutex, and `p` is live. (`compile`
    // reads its text only.)
    let s = unsafe { &mut *p };
    if let Some((need, f)) = &s.kind.alone {
        let running = d.stmts.iter().any(|&o| {
            // SAFETY: the list holds live statements.
            !ptr::eq(o, p) && unsafe { &*o }.running(*need)
        });
        if running {
            return Err(f.clone());
        }
    }
    let inside = d.enter();
    match d.live_of(p) {
        Some(st) => st.reset(),
        None => {
            drop(inside);
            d.compile(p, &s.run)?;
        }
    }
    let Some(st) = d.live_of(p) else {
        return Err(Fail::code(SQLITE_ERROR));
    };
    let mut r = Ok(());
    for (i, v) in s.binds.iter().enumerate() {
        if i < st.parameter_count() && r.is_ok() {
            r = st.bind_value(i + 1, v.val().owned().as_value());
        }
    }
    r.map_err(|e| d.live_fail(&e, &s.run))
}

impl sqlite3_stmt {
    fn running(&self, what: Alone) -> bool {
        self.phase == Phase::Row
            && match what {
                Alone::All => true,
                Alone::Readers => self.kind.reads,
                Alone::Writers => !self.kind.readonly,
            }
    }

    /// Whether the statement is running and reads a table.
    pub fn reading(&self) -> bool {
        self.running(Alone::Readers)
    }
}

/// Moves a started statement to its next row; false at its end.
fn advance(d: &mut Db, p: *mut sqlite3_stmt) -> Result<bool, Fail> {
    // SAFETY: the caller holds the mutex, and `p` is live.
    let s = unsafe { &mut *p };
    if d.stop().tick() {
        return Err(Fail::code(SQLITE_INTERRUPT));
    }
    if let Some(parked) = &mut s.parked {
        return match parked.rows.pop_front() {
            Some(row) => {
                s.row = row.into_iter().map(sqlite3_value::new).collect();
                Ok(true)
            }
            None => parked.end.clone().map(|()| false),
        };
    }
    d.stop().reading.store(s.kind.readonly, Relaxed);
    let _inside = d.enter();
    let Some(st) = d.live_of(p) else {
        // (Parked always leaves its rows: this cannot be.)
        return Err(Fail::code(SQLITE_ABORT));
    };
    let r = block_on(st.step());
    if r.is_ok() && st.column_count() != s.cols {
        s.cols = st.column_count();
        s.columns = None;
    }
    let more = match &r {
        Ok(Step::Row) => {
            s.row.clear();
            s.row.extend(
                (0..s.cols)
                    .map(|i| sqlite3_value::new(st.column_value(i).map_or(Val::Null, Val::of))),
            );
            true
        }
        _ => false,
    };
    d.stop().reading.store(false, Relaxed);
    r.map(|_| more).map_err(|e| d.live_fail(&e, &s.run))
}

/// Reports a finished execution's run time to the profile callbacks.
///
/// # Safety
///
/// The connection's mutex is held, with no reference to its state or to
/// the statement in use.
unsafe fn profile(d: &sqlite3, p: *mut sqlite3_stmt) {
    // SAFETY: the caller's promise.
    unsafe {
        let Some(t) = (*p).started.take() else { return };
        let ns = u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let (old, trace, sql) = (d.db().profile, d.db().trace, (*p).sql.ptr());
        if let Some((f, arg)) = old {
            f(arg, sql, ns);
        }
        if let Trace::V2(mask, f, arg) = trace
            && mask & SQLITE_TRACE_PROFILE != 0
        {
            f(
                SQLITE_TRACE_PROFILE,
                arg,
                p.cast(),
                (&raw const ns).cast_mut().cast(),
            );
        }
    }
}

/// Puts the statement back before its first step.
///
/// # Safety
///
/// As [`profile`].
unsafe fn rewind(d: &sqlite3, p: *mut sqlite3_stmt) -> c_int {
    // SAFETY: the caller's promise.
    unsafe {
        profile(d, p);
        let s = &mut *p;
        let failed = s.failed.take();
        s.phase = Phase::Ready;
        s.parked = None;
        s.row.clear();
        let db = d.db();
        let _inside = db.enter();
        if let Some(st) = db.live_of(p) {
            st.reset();
        }
        if core::mem::take(&mut s.ran) {
            db.done(failed.map_or(Ok(()), Err))
        } else {
            SQLITE_OK
        }
    }
}

unsafe fn step(p: *mut sqlite3_stmt) -> c_int {
    // SAFETY: the caller's promise; no reference to the state is kept
    // across a callback.
    unsafe {
        let d = &*(*p).db;
        let _held = d.hold();
        if d.stop.running.get() {
            return SQLITE_MISUSE;
        }
        if (*p).phase == Phase::Halt {
            rewind(d, p);
        }
        let plain = (*p).explain == EXPLAIN_NONE;
        let mut r = Ok(false);
        if (*p).phase == Phase::Ready {
            if !d.db().others_running(p) {
                d.stop.interrupt.store(false, Relaxed);
            }
            let (trace, old) = (d.db().trace, d.db().profile);
            let timed =
                matches!(trace, Trace::V2(m, ..) if m & SQLITE_TRACE_PROFILE != 0) || old.is_some();
            (*p).started = timed.then(Instant::now);
            (*p).ran = true;
            (*p).runs = (*p).runs.wrapping_add(1);
            // (Still `Ready` for the callbacks: SQL one of them runs would
            // park a running statement, and so run this one.)
            match trace {
                Trace::V2(mask, f, arg) if plain && mask & SQLITE_TRACE_STMT != 0 => {
                    let sql = (*p).sql.ptr().cast_mut();
                    f(SQLITE_TRACE_STMT, arg, p.cast(), sql.cast());
                }
                Trace::V1(f, arg) if plain => {
                    let sql = Buf::from_vec((*p).expanded());
                    f(arg, sql.ptr());
                }
                _ => {}
            }
            r = begin(d.db(), p).map(|()| false);
            (*p).phase = Phase::Row;
        }
        if r.is_ok() {
            r = advance(d.db(), p);
        }
        match r {
            Ok(true) => {
                if let Trace::V2(mask, f, arg) = d.db().trace
                    && plain
                    && mask & SQLITE_TRACE_ROW != 0
                {
                    f(SQLITE_TRACE_ROW, arg, p.cast(), ptr::null_mut());
                }
                d.db().note(SQLITE_ROW)
            }
            Ok(false) => {
                profile(d, p);
                halt(p, None);
                d.db().note(SQLITE_DONE)
            }
            Err(f) => {
                profile(d, p);
                let m = f
                    .msg
                    .as_deref()
                    .unwrap_or_else(|| errstr(f.code).to_bytes());
                let text = (*p).sql.bytes();
                log(f.code, &[m, b" in [", text, b"]"].concat());
                halt(p, Some(f.clone()));
                let primary = f.code & 0xff;
                if (*p).legacy && primary != SQLITE_BUSY && primary != SQLITE_MISUSE {
                    d.db().note(SQLITE_ERROR)
                } else {
                    d.db().fail(f)
                }
            }
        }
    }
}

unsafe fn halt(p: *mut sqlite3_stmt, failed: Option<Fail>) {
    // SAFETY: the caller's promise.
    let s = unsafe { &mut *p };
    s.phase = Phase::Halt;
    s.parked = None;
    s.row.clear();
    s.failed = failed;
}

/// Runs the statement to its next row or its end.
///
/// # Safety
///
/// `p` is null or a live statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_step(p: *mut sqlite3_stmt) -> c_int {
    if p.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe { step(p) })
}

/// Makes the statement ready to run again; its values stay bound.
///
/// # Safety
///
/// `p` is null or a live statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_reset(p: *mut sqlite3_stmt) -> c_int {
    if p.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe {
        let d = &*(*p).db;
        let _held = d.hold();
        if d.stop.running.get() {
            return SQLITE_MISUSE;
        }
        rewind(d, p)
    })
}

/// Destroys the statement and returns its last execution's outcome.
///
/// # Safety
///
/// `p` is null or a live statement, not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_finalize(p: *mut sqlite3_stmt) -> c_int {
    if p.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe {
        let db = (*p).db;
        let d = &*db;
        let held = d.hold();
        if d.stop.running.get() {
            return SQLITE_MISUSE;
        }
        let rc = rewind(d, p);
        let state = d.db();
        if state.live_of(p).is_some() {
            state.drop_live();
        }
        state.stmts.retain(|&s| s != p);
        // (With no reference to the state in use: a bound pointer's
        // destructor is the application's.)
        drop(Box::from_raw(p));
        drop(held);
        reap(db);
        rc
    })
}

/// Runs `f` on a statement with its connection's mutex held.
///
/// # Safety
///
/// `p` is null or a live statement.
unsafe fn on<T>(
    p: *mut sqlite3_stmt,
    null: T,
    f: impl FnOnce(&mut Db, &mut sqlite3_stmt) -> T,
) -> T {
    // SAFETY: the caller's promise.
    unsafe {
        match p.as_mut() {
            Some(s) => {
                let d = &*s.db;
                let _held = d.hold();
                if d.stop.running.get() {
                    return null;
                }
                f(d.db(), s)
            }
            None => null,
        }
    }
}

// ---- Binding.

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

/// Calls the destructor of a value that was copied; `SQLITE_STATIC` and
/// `SQLITE_TRANSIENT` are not functions.
unsafe fn destroy(del: Destructor, data: *const c_void) {
    if let Some(f) = del
        && f as usize != usize::MAX
    {
        // SAFETY: the application gave the destructor for this data.
        unsafe { f(data.cast_mut()) }
    }
}

/// Binds what `v` makes to parameter `i`; `v` gets the length limit.
unsafe fn bind(
    p: *mut sqlite3_stmt,
    i: c_int,
    v: impl FnOnce(usize) -> Result<sqlite3_value, c_int>,
) -> c_int {
    // SAFETY: the callers' promise. The old value goes last: a pointer's
    // destructor is the application's.
    let (rc, _old) = unsafe {
        on(p, (SQLITE_MISUSE, None), |d, s| {
            if s.phase != Phase::Ready {
                log(
                    SQLITE_MISUSE,
                    &[b"bind on a busy prepared statement: [", s.sql.bytes(), b"]"].concat(),
                );
                return (d.fail(Fail::code(SQLITE_MISUSE)), None);
            }
            let slot = usize::try_from(i)
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| s.binds.get_mut(i));
            let Some(slot) = slot else {
                return (d.fail(Fail::code(SQLITE_RANGE)), None);
            };
            let old = core::mem::take(slot);
            let rc = match v(d.limits[SQLITE_LIMIT_LENGTH as usize] as usize) {
                Ok(v) => {
                    *slot = v;
                    d.note(SQLITE_OK)
                }
                Err(code) => d.fail(Fail::code(code)),
            };
            (rc, Some(old))
        })
    };
    rc
}

unsafe fn bind_bytes(
    p: *mut sqlite3_stmt,
    i: c_int,
    data: *const c_void,
    n: Option<u64>,
    del: Destructor,
    enc: c_int,
) -> c_int {
    // SAFETY: the callers' promise.
    unsafe {
        let rc = bind(p, i, |max| {
            if data.is_null() {
                return Ok(sqlite3_value::default());
            }
            let wide = matches!(enc, SQLITE_UTF16 | SQLITE_UTF16LE | SQLITE_UTF16BE);
            let b = match n {
                Some(n) if n > max as u64 => return Err(SQLITE_TOOBIG),
                Some(n) => {
                    let n = if wide { n & !1 } else { n };
                    core::slice::from_raw_parts(data.cast::<u8>(), n as usize)
                }
                None if wide => wide_bytes(data),
                None => CStr::from_ptr(data.cast()).to_bytes(),
            };
            if b.len() > max {
                return Err(SQLITE_TOOBIG);
            }
            Ok(sqlite3_value::new(match enc {
                0 => Val::Blob(Buf::new(b)),
                SQLITE_UTF16LE => Val::Text(Buf::from_vec(from_utf16(b, 0, true))),
                SQLITE_UTF16BE => Val::Text(Buf::from_vec(from_utf16(b, 1, true))),
                SQLITE_UTF16 => Val::Text(Buf::from_vec(from_utf16(b, NATIVE, true))),
                _ => Val::Text(Buf::new(b)),
            }))
        });
        // (Not called for a null, but always for a failed call.)
        if !data.is_null() || rc != SQLITE_OK {
            destroy(del, data);
        }
        rc
    }
}

macro_rules! stmt_fns {
    ($($(#[$m:meta])* $name:ident($p:ident $(, $a:ident: $t:ty)*) -> $r:ty = $e:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// The statement is null or live, and each other pointer is what
        /// `sqlite3.h` asks for.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($p: *mut sqlite3_stmt $(, $a: $t)*) -> $r {
            // SAFETY: the caller's promise.
            #[allow(unused_unsafe)]
            unsafe {
                $e
            }
        }
    )*};
}

stmt_fns! {
    /// Binds a blob, copied.
    sqlite3_bind_blob(p, i: c_int, z: *const c_void, n: c_int, del: Destructor) -> c_int =
        match u64::try_from(n) {
            Ok(n) => bind_bytes(p, i, z, Some(n), del, 0),
            Err(_) if z.is_null() => bind_bytes(p, i, z, None, del, 0),
            Err(_) => SQLITE_MISUSE,
        };
    sqlite3_bind_blob64(p, i: c_int, z: *const c_void, n: u64, del: Destructor) -> c_int =
        bind_bytes(p, i, z, Some(n), del, 0);
    /// Binds UTF-8 text of `n` bytes, or up to its NUL.
    sqlite3_bind_text(p, i: c_int, z: *const c_char, n: c_int, del: Destructor) -> c_int =
        bind_bytes(p, i, z.cast(), u64::try_from(n).ok(), del, SQLITE_UTF8);
    sqlite3_bind_text16(p, i: c_int, z: *const c_void, n: c_int, del: Destructor) -> c_int =
        bind_bytes(p, i, z, u64::try_from(n).ok(), del, SQLITE_UTF16);
    /// Binds text in the encoding `enc`.
    sqlite3_bind_text64(
        p, i: c_int, z: *const c_char, n: u64, del: Destructor, enc: c_uchar
    ) -> c_int = bind_bytes(p, i, z.cast(), Some(n), del, c_int::from(enc));
    sqlite3_bind_double(p, i: c_int, r: f64) -> c_int = bind(p, i, |_| {
        // (A NaN is NULL.)
        Ok(sqlite3_value::new(if r.is_nan() { Val::Null } else { Val::Real(r) }))
    });
    sqlite3_bind_int(p, i: c_int, v: c_int) -> c_int =
        bind(p, i, |_| Ok(sqlite3_value::new(Val::Int(v.into()))));
    sqlite3_bind_int64(p, i: c_int, v: i64) -> c_int =
        bind(p, i, |_| Ok(sqlite3_value::new(Val::Int(v))));
    sqlite3_bind_null(p, i: c_int) -> c_int = bind(p, i, |_| Ok(sqlite3_value::default()));
    /// Binds a pointer, which reads as NULL everywhere but in a function
    /// that asks for its type.
    sqlite3_bind_pointer(
        p, i: c_int, data: *mut c_void, kind: *const c_char, del: Destructor
    ) -> c_int = {
        let mut v = sqlite3_value::default();
        // (Dropped, and so destroyed, if it cannot be bound.)
        v.set_pointer(data, kind, del);
        bind(p, i, |_| Ok(v))
    };
    sqlite3_bind_value(p, i: c_int, v: *const sqlite3_value) -> c_int = {
        let copy = v.as_ref().map_or(Val::Null, |v| v.val().clone());
        bind(p, i, |_| Ok(sqlite3_value::new(copy)))
    };
    /// Binds a blob of `n` zero bytes.
    sqlite3_bind_zeroblob(p, i: c_int, n: c_int) -> c_int = bind(p, i, |max| {
        match usize::try_from(n).unwrap_or(0) {
            n if n > max => Err(SQLITE_TOOBIG),
            n => Ok(sqlite3_value::new(Val::Zero(n))),
        }
    });
    sqlite3_bind_zeroblob64(p, i: c_int, n: u64) -> c_int = {
        // (The error is returned only, not kept on the connection.)
        let max = on(p, 0, |d, _| d.limits[SQLITE_LIMIT_LENGTH as usize]);
        if !p.is_null() && n > max as u64 {
            return SQLITE_TOOBIG;
        }
        bind(p, i, |_| Ok(sqlite3_value::new(Val::Zero(n as usize))))
    };
    /// The largest parameter number.
    sqlite3_bind_parameter_count(p) -> c_int = on(p, 0, |_, s| s.binds.len() as c_int);
    /// Parameter `i`'s name with its sigil; null for a plain `?`.
    sqlite3_bind_parameter_name(p, i: c_int) -> *const c_char = on(p, ptr::null(), |_, s| {
        usize::try_from(i)
            .ok()
            .and_then(|i| s.names.get(i.checked_sub(1)?)?.as_ref())
            .map_or(ptr::null(), Buf::ptr)
    });
    /// The number of the parameter called `name`, 0 for none.
    sqlite3_bind_parameter_index(p, name: *const c_char) -> c_int = on(p, 0, |_, s| {
        if name.is_null() {
            return 0;
        }
        index_of(&s.names, CStr::from_ptr(name).to_bytes()) as c_int
    });
    /// Makes every parameter NULL.
    sqlite3_clear_bindings(p) -> c_int = {
        let old = on(p, None, |_, s| {
            let n = s.binds.len();
            let old = core::mem::take(&mut s.binds);
            s.binds.resize_with(n, Default::default);
            Some(old)
        });
        if old.is_some() { SQLITE_OK } else { SQLITE_MISUSE }
    };
    /// Moves the bound values to a statement with as many parameters.
    sqlite3_transfer_bindings(p, to: *mut sqlite3_stmt) -> c_int = {
        if p.is_null() || to.is_null() {
            return SQLITE_MISUSE;
        }
        if ptr::eq(p, to) {
            return SQLITE_OK;
        }
        on(p, SQLITE_MISUSE, |_, s| {
            let to = &mut *to;
            if s.binds.len() != to.binds.len() {
                return SQLITE_ERROR;
            }
            for (a, b) in s.binds.iter_mut().zip(&mut to.binds) {
                *b = core::mem::take(a);
            }
            SQLITE_OK
        })
    };

    // ---- Columns.

    /// How many columns the statement returns.
    sqlite3_column_count(p) -> c_int = on(p, 0, |_, s| s.cols as c_int);
    /// How many columns the current row has, 0 with no row.
    sqlite3_data_count(p) -> c_int = on(p, 0, |_, s| s.row.len() as c_int);
    /// A column of the current row; NULL, and an error, out of range.
    sqlite3_column_value(p, i: c_int) -> *mut sqlite3_value = on(p, ptr::null_mut(), |d, s| {
        match usize::try_from(i).ok().and_then(|i| s.row.get_mut(i)) {
            Some(v) => &raw mut *v,
            None => {
                d.fail(Fail::code(SQLITE_RANGE));
                ptr::null_mut()
            }
        }
    });
    sqlite3_column_type(p, i: c_int) -> c_int =
        sqlite3_value_type(sqlite3_column_value(p, i));
    sqlite3_column_int(p, i: c_int) -> c_int = sqlite3_value_int(sqlite3_column_value(p, i));
    sqlite3_column_int64(p, i: c_int) -> i64 = sqlite3_value_int64(sqlite3_column_value(p, i));
    sqlite3_column_double(p, i: c_int) -> f64 =
        sqlite3_value_double(sqlite3_column_value(p, i));
    sqlite3_column_text(p, i: c_int) -> *const c_uchar =
        sqlite3_value_text(sqlite3_column_value(p, i));
    sqlite3_column_text16(p, i: c_int) -> *const c_void =
        sqlite3_value_text16(sqlite3_column_value(p, i));
    sqlite3_column_blob(p, i: c_int) -> *const c_void =
        sqlite3_value_blob(sqlite3_column_value(p, i));
    sqlite3_column_bytes(p, i: c_int) -> c_int =
        sqlite3_value_bytes(sqlite3_column_value(p, i));
    sqlite3_column_bytes16(p, i: c_int) -> c_int =
        sqlite3_value_bytes16(sqlite3_column_value(p, i));
    /// A result column's name.
    sqlite3_column_name(p, i: c_int) -> *const c_char =
        column(p, i, |c| c.name.ptr());
    sqlite3_column_name16(p, i: c_int) -> *const c_void = column(p, i, |c| {
        let w = c.name16.get_or_insert_with(|| Buf::from_vec(to_utf16(c.name.bytes(), NATIVE)));
        w.ptr().cast()
    });
    /// A result column's declared type, null when it is not a table's.
    sqlite3_column_decltype(p, i: c_int) -> *const c_char =
        column(p, i, |c| c.decl.as_ref().map_or(ptr::null(), Buf::ptr));
    sqlite3_column_decltype16(p, i: c_int) -> *const c_void = column(p, i, |c| {
        let Some(d) = &c.decl else { return ptr::null() };
        let w = c.decl16.get_or_insert_with(|| Buf::from_vec(to_utf16(d.bytes(), NATIVE)));
        w.ptr().cast()
    });

    // ---- About the statement.

    /// The statement's text.
    sqlite3_sql(p) -> *const c_char = p.as_ref().map_or(ptr::null(), |s| s.sql.ptr());
    /// The text with the bound values in it; free it with
    /// `sqlite3_free()`.
    sqlite3_expanded_sql(p) -> *mut c_char = on(p, ptr::null_mut(), |d, s| {
        let t = s.expanded();
        if t.len() > d.limits[SQLITE_LIMIT_LENGTH as usize] as usize {
            return ptr::null_mut();
        }
        mem::dup(&t)
    });
    /// The connection the statement belongs to.
    sqlite3_db_handle(p) -> *mut sqlite3 = p.as_ref().map_or(ptr::null_mut(), |s| s.db);
    /// Whether the statement leaves the database file as it is.
    sqlite3_stmt_readonly(p) -> c_int = on(p, 1, |_, s| c_int::from(s.kind.readonly));
    /// Whether the statement has started and is not finished or reset.
    sqlite3_stmt_busy(p) -> c_int = on(p, 0, |_, s| c_int::from(s.phase == Phase::Row));
    /// 2 for EXPLAIN QUERY PLAN, 1 for EXPLAIN, else 0.
    sqlite3_stmt_isexplain(p) -> c_int = on(p, 0, |_, s| s.explain);
    /// Turns the statement into its EXPLAIN QUERY PLAN (2) or back (0).
    /// EXPLAIN (1) lists bytecode, which hipp does not have.
    sqlite3_stmt_explain(p, mode: c_int) -> c_int = on(p, SQLITE_MISUSE, |d, s| {
        if s.explain == mode {
            return SQLITE_OK;
        }
        if !matches!(mode, EXPLAIN_NONE | EXPLAIN_PLAN) || s.legacy {
            return SQLITE_ERROR;
        }
        if s.phase != Phase::Ready {
            return SQLITE_BUSY;
        }
        let base = &s.run[explained(s.run.as_bytes()).1..];
        let run = if mode == EXPLAIN_PLAN {
            format!("EXPLAIN QUERY PLAN {base}")
        } else {
            base.to_owned()
        };
        let me = ptr::from_mut(s);
        match d.compile(me, &run) {
            Ok(()) => {
                s.kind = classify(run.as_bytes());
                s.run = run;
                s.explain = mode;
                d.describe(me);
                SQLITE_OK
            }
            Err(f) => d.fail(f),
        }
    });
    /// A counter of the statement: hipp counts its runs only.
    sqlite3_stmt_status(p, op: c_int, reset: c_int) -> c_int = on(p, 0, |_, s| {
        // SQLITE_STMTSTATUS_RUN
        if op != 6 {
            return 0;
        }
        let n = s.runs;
        if reset != 0 {
            s.runs = 0;
        }
        n
    });
    /// Never: a statement is prepared again as needed.
    sqlite3_expired(_p) -> c_int = 0;
}

unsafe fn column<T>(
    p: *mut sqlite3_stmt,
    i: c_int,
    f: impl FnOnce(&mut Column) -> *const T,
) -> *const T {
    let look = || {
        // SAFETY: the callers' promise.
        unsafe {
            on(p, ptr::null(), |d, s| {
                let Ok(i) = usize::try_from(i) else {
                    return ptr::null();
                };
                if s.columns.is_none() && i < s.cols {
                    d.describe(ptr::from_mut(s));
                }
                s.columns
                    .as_mut()
                    .and_then(|c| c.get_mut(i))
                    .map_or(ptr::null(), f)
            })
        }
    };
    guard(ptr::null(), look)
}
