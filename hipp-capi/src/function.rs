//! Application-defined SQL functions: `sqlite3_create_function_v2()`,
//! `sqlite3_create_window_function()` and what a running function may
//! call (`sqlite3_result_*()`, `sqlite3_aggregate_context()`, ...).
//!
//! The connection keeps the definitions ([`Defs`]) and gives them to the
//! engine whenever it opens its own connection, so that registering a
//! function does not read the file, as in SQLite.
//!
//! While a function runs the engine holds the connection, so SQL cannot
//! run on it: calls that need it fail (see [`Db::enter`]).

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_double, c_int, c_uchar, c_uint, c_void};
use core::ptr;
use std::rc::Rc;
use std::sync::Arc;

use hipp::{
    Aggregate, Connection, Context, FunctionError, FunctionFlags, OwnedValue, ResultCode,
    WindowAggregate,
};

use crate::abi::*;
use crate::db::{Db, Fail, sqlite3, with};
use crate::printf::{bounded, sqlite3_str, sqlite3_str_errcode, sqlite3_str_free};
use crate::printf::{sqlite3_str_length, sqlite3_str_reset, sqlite3_str_value};
use crate::storage::{Stop, Store};
use crate::value::{Buf, NATIVE, Val, from_utf16, sqlite3_value, wide_bytes};
use crate::{guard, mem};

pub type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;
/// `xFunc`, `xStep` and `xInverse`.
type RowFn = unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value);
/// `xFinal` and `xValue`.
type EndFn = unsafe extern "C" fn(*mut sqlite3_context);

/// The longest function name and the most arguments one is registered
/// for.
const MAX_NAME: usize = 255;
const MAX_ARGS: c_int = 1000;

/// The application's data for a function or a collation, destroyed when
/// dropped.
pub struct UserData {
    pub p: *mut c_void,
    pub del: Destructor,
}

impl Drop for UserData {
    fn drop(&mut self) {
        // SAFETY: the application gave the destructor for this data.
        unsafe { destroy(self.del, self.p) }
    }
}

/// Runs a destructor; `SQLITE_STATIC` and `SQLITE_TRANSIENT` are none.
unsafe fn destroy(del: Destructor, p: *mut c_void) {
    if let Some(f) = del
        && f as usize != usize::MAX
    {
        // SAFETY: the callers' promise.
        unsafe { f(p) }
    }
}

/// What a function calls.
#[derive(Clone, Copy)]
enum Code {
    Scalar(RowFn),
    Aggregate(RowFn, EndFn),
    Window {
        step: RowFn,
        last: EndFn,
        value: EndFn,
        inverse: RowFn,
    },
}

/// A registered function.
struct Function {
    db: *mut sqlite3,
    stop: Arc<Stop>,
    data: UserData,
    code: Code,
}

/// A definition: `body` is `None` for a function that was removed, which
/// still hides a built-in one.
struct Def {
    name: String,
    nargs: c_int,
    flags: FunctionFlags,
    body: Option<Rc<Function>>,
}

/// A connection's functions.
#[derive(Default)]
pub struct Defs(Vec<Def>);

impl Defs {
    fn find(&self, name: &str, nargs: c_int) -> Option<usize> {
        self.0
            .iter()
            .position(|d| d.nargs == nargs && d.name.eq_ignore_ascii_case(name))
    }

    /// Gives every function to a newly opened engine connection.
    pub fn register(&self, conn: &mut Connection<Store>) -> Result<(), Fail> {
        self.0.iter().try_for_each(|d| d.register(conn))
    }
}

impl Def {
    fn register(&self, conn: &mut Connection<Store>) -> Result<(), Fail> {
        let (name, n, flags) = (self.name.as_str(), self.nargs, self.flags);
        let r = match &self.body {
            None => conn.remove_function(name, n),
            Some(f) => {
                let f = Rc::clone(f);
                match f.code {
                    Code::Scalar(run) => {
                        conn.create_scalar_function(name, n, flags, move |c| scalar(&f, run, c))
                    }
                    Code::Aggregate(..) => {
                        conn.create_aggregate_function(name, n, flags, move || Group::new(&f))
                    }
                    Code::Window { .. } => {
                        conn.create_window_function(name, n, flags, move || Group::new(&f))
                    }
                }
            }
        };
        r.map_err(|e| Fail::new(e.result_code().get(), e.message()))
    }
}

/// Data kept for an argument, until the call ends. (SQLite may keep it
/// for the next row when the argument is a constant, and promises only
/// that it may be gone at any time.)
struct Aux {
    arg: c_int,
    data: UserData,
}

/// One call of a function (`sqlite3_context`).
#[allow(non_camel_case_types)]
pub struct sqlite3_context {
    f: *const Function,
    /// The result; the message after an error.
    out: Val,
    subtype: u8,
    /// The result code of a failure, 0 for none.
    err: c_int,
    /// The state of an aggregate; null in a scalar function.
    group: *const Memory,
    aux: Vec<Aux>,
}

/// An aggregate's memory, made when first asked for.
struct Memory {
    p: Cell<*mut c_void>,
    asked: Cell<bool>,
    steps: Cell<c_int>,
}

impl sqlite3_context {
    const fn new(f: &Function, group: *const Memory) -> Self {
        Self {
            f,
            out: Val::Null,
            subtype: 0,
            err: SQLITE_OK,
            group,
            aux: Vec::new(),
        }
    }

    fn function(&self) -> &Function {
        // SAFETY: a context lives within a call of its function.
        unsafe { &*self.f }
    }

    /// The most bytes a result may have.
    fn most(&self) -> usize {
        self.function().stop.seen.get().limits[SQLITE_LIMIT_LENGTH as usize] as usize
    }

    fn set(&mut self, v: Val) {
        self.out = v;
        self.subtype = 0;
        if self.out.size() > self.most() {
            self.too_big();
        }
    }

    fn too_big(&mut self) {
        self.fail(SQLITE_TOOBIG, errstr(SQLITE_TOOBIG).to_bytes());
    }

    fn fail(&mut self, code: c_int, message: &[u8]) {
        self.err = code;
        self.out = Val::Text(Buf::new(message));
        self.subtype = 0;
    }

    /// The result, or the failure whose message it holds.
    fn end(&mut self) -> Result<OwnedValue, FunctionError> {
        if self.err <= 0 {
            return Ok(self.out.owned());
        }
        let code = ResultCode::from_raw(self.err);
        if self.err == SQLITE_NOMEM {
            return Err(FunctionError::from_code(code));
        }
        let mut v = sqlite3_value::new(core::mem::replace(&mut self.out, Val::Null));
        // SAFETY: a live value; its text, if any, is a C string.
        let text = unsafe {
            let z = crate::value::sqlite3_value_text(&raw mut v);
            if z.is_null() {
                &[]
            } else {
                CStr::from_ptr(z.cast()).to_bytes()
            }
        };
        Err(FunctionError::new(code, String::from_utf8_lossy(text)))
    }
}

/// Calls `run` with the arguments in `c`.
fn call(run: RowFn, ctx: &mut sqlite3_context, c: &Context<'_>) {
    let mut values: Vec<sqlite3_value> = c
        .args()
        .iter()
        .enumerate()
        .map(|(i, v)| sqlite3_value::with_subtype(Val::of(v.as_value()), c.subtype(i)))
        .collect();
    let first = values.as_mut_ptr();
    // SAFETY: `i` is within the values.
    let mut argv: Vec<_> = (0..values.len()).map(|i| unsafe { first.add(i) }).collect();
    // SAFETY: the application's function, called as `sqlite3.h` says;
    // `values` is not touched until it returns.
    unsafe { run(ctx, argv.len() as c_int, argv.as_mut_ptr()) }
}

fn scalar(f: &Function, run: RowFn, c: &Context<'_>) -> Result<OwnedValue, FunctionError> {
    let mut ctx = sqlite3_context::new(f, ptr::null());
    call(run, &mut ctx, c);
    c.set_result_subtype(ctx.subtype);
    ctx.end()
}

/// An aggregate's running state.
struct Group {
    f: Rc<Function>,
    memory: Memory,
    done: bool,
}

impl Group {
    fn new(f: &Rc<Function>) -> Self {
        Self {
            f: Rc::clone(f),
            memory: Memory {
                p: Cell::new(ptr::null_mut()),
                asked: Cell::new(false),
                steps: Cell::new(0),
            },
            done: false,
        }
    }

    fn row(&self, run: RowFn, c: &Context<'_>) -> Result<(), FunctionError> {
        let mut ctx = sqlite3_context::new(&self.f, &raw const self.memory);
        call(run, &mut ctx, c);
        ctx.end().map(drop)
    }

    fn result(&self, run: EndFn) -> Result<OwnedValue, FunctionError> {
        let mut ctx = sqlite3_context::new(&self.f, &raw const self.memory);
        // SAFETY: the application's function, called as `sqlite3.h` says.
        unsafe { run(&raw mut ctx) }
        ctx.end()
    }

    fn last(&mut self) -> Result<OwnedValue, FunctionError> {
        self.done = true;
        match self.f.code {
            Code::Aggregate(_, last) | Code::Window { last, .. } => self.result(last),
            Code::Scalar(_) => Ok(OwnedValue::Null),
        }
    }
}

impl Drop for Group {
    /// A group that has memory is always finished, its result unused
    /// when the statement failed: `xFinal` frees what the memory holds.
    fn drop(&mut self) {
        if !self.done && self.memory.asked.get() {
            let _ = self.last();
        }
        // SAFETY: null, or a block of ours.
        unsafe { mem::sqlite3_free(self.memory.p.get()) }
    }
}

impl Aggregate for Group {
    fn step(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        let n = &self.memory.steps;
        n.set(n.get().wrapping_add(1));
        match self.f.code {
            Code::Aggregate(step, _) | Code::Window { step, .. } => self.row(step, c),
            Code::Scalar(_) => Ok(()),
        }
    }

    fn finish(mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        self.last()
    }
}

impl WindowAggregate for Group {
    fn inverse(&mut self, c: &Context<'_>) -> Result<(), FunctionError> {
        match self.f.code {
            Code::Window { inverse, .. } => self.row(inverse, c),
            _ => Ok(()),
        }
    }

    fn value(&mut self, _: &Context<'_>) -> Result<OwnedValue, FunctionError> {
        match self.f.code {
            Code::Window { value, .. } => self.result(value),
            _ => Ok(OwnedValue::Null),
        }
    }
}

/// The flags of `sqlite3_create_function()`'s encoding argument. (The
/// encoding itself is only a preference: arguments convert to what the
/// function asks for.)
fn flags_of(enc: c_int) -> FunctionFlags {
    [
        (0x800, FunctionFlags::DETERMINISTIC),
        (0x8_0000, FunctionFlags::DIRECT_ONLY),
        (0x20_0000, FunctionFlags::INNOCUOUS),
    ]
    .into_iter()
    .filter(|(bit, _)| enc & bit != 0)
    .fold(FunctionFlags::NONE, |all, (_, f)| all | f)
}

/// The callbacks as given; which are null says what is registered.
#[derive(Clone, Copy, Default)]
struct Callbacks {
    func: Option<RowFn>,
    step: Option<RowFn>,
    last: Option<EndFn>,
    value: Option<EndFn>,
    inverse: Option<RowFn>,
}

impl Callbacks {
    /// `Ok(None)` removes the function.
    const fn code(self) -> Result<Option<Code>, ()> {
        Ok(
            match (self.func, self.step, self.last, self.value, self.inverse) {
                (None, None, None, None, None) => None,
                (Some(f), None, None, None, None) => Some(Code::Scalar(f)),
                (None, Some(step), Some(last), None, None) => Some(Code::Aggregate(step, last)),
                (None, Some(step), Some(last), Some(value), Some(inverse)) => Some(Code::Window {
                    step,
                    last,
                    value,
                    inverse,
                }),
                _ => return Err(()),
            },
        )
    }
}

unsafe fn create(
    db: *mut sqlite3,
    name: Option<&[u8]>,
    nargs: c_int,
    enc: c_int,
    data: UserData,
    calls: Callbacks,
) -> c_int {
    // What to drop once nothing refers to the connection's state: the
    // destructors are the application's.
    let mut unused = Some(data);
    let mut replaced = None;
    let run = |d: &mut Db| {
        // (Misuse is returned only, not kept on the connection.)
        let (Some(name), Ok(code)) = (name, calls.code()) else {
            return SQLITE_MISUSE;
        };
        if name.len() > MAX_NAME || !(-1..=MAX_ARGS).contains(&nargs) {
            return SQLITE_MISUSE;
        }
        let Ok(name) = core::str::from_utf8(name) else {
            return d.fail(Fail::new(SQLITE_ERROR, "the name is not valid UTF-8"));
        };
        let at = d.functions.find(name, nargs);
        if at.is_some_and(|i| d.functions.0[i].body.is_some()) {
            if d.others_running(ptr::null()) {
                return d.fail(Fail::new(
                    SQLITE_BUSY,
                    "unable to delete/modify user-function due to active statements",
                ));
            }
        } else if code.is_none() {
            return SQLITE_OK;
        }
        let body = code.and_then(|code| {
            Some(Rc::new(Function {
                db,
                stop: d.stop_handle(),
                data: unused.take()?,
                code,
            }))
        });
        let def = Def {
            name: name.to_owned(),
            nargs,
            flags: flags_of(enc),
            body,
        };
        if let Err(f) = d.define(&def) {
            replaced = Some(def);
            return d.fail(f);
        }
        match at {
            Some(i) => replaced = Some(core::mem::replace(&mut d.functions.0[i], def)),
            None => d.functions.0.push(def),
        }
        SQLITE_OK
    };
    // SAFETY: the callers' promise.
    guard(SQLITE_ERROR, || unsafe { with(db, run) })
}

impl Db {
    /// Gives the engine a definition, if it is open; [`Defs::register`]
    /// does when it opens.
    fn define(&mut self, def: &Def) -> Result<(), Fail> {
        if !self.is_open() {
            return Ok(());
        }
        self.engine()?;
        let _inside = self.enter();
        def.register(self.engine()?)
    }
}

/// The name behind a C string.
///
/// # Safety
///
/// `z` is null or a C string.
pub unsafe fn name_of<'a>(z: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: the callers' promise.
    (!z.is_null()).then(|| unsafe { CStr::from_ptr(z) }.to_bytes())
}

/// `sqlite3_overload_function()`'s stand-in, its data its name.
unsafe extern "C" fn invalid(ctx: *mut sqlite3_context, _: c_int, _: *mut *mut sqlite3_value) {
    // SAFETY: called by the engine; the data is the name.
    unsafe {
        let name = CStr::from_ptr(sqlite3_user_data(ctx).cast()).to_bytes();
        let m = [
            b"unable to use function ",
            name,
            b" in the requested context",
        ]
        .concat();
        if let Some(c) = ctx.as_mut() {
            c.fail(SQLITE_ERROR, &m);
        }
    }
}

/// Whether a function takes `n` arguments under this name.
fn known(d: &mut Db, name: &str, n: c_int) -> Result<bool, Fail> {
    let ours = |k| {
        d.functions
            .find(name, k)
            .is_some_and(|i| d.functions.0[i].body.is_some())
    };
    if ours(n) || ours(-1) {
        return Ok(true);
    }
    let name = name.replace('\'', "''");
    d.query_int(&format!(
        "SELECT count(*) FROM pragma_function_list \
         WHERE name = '{name}' COLLATE NOCASE AND narg IN (-1, {n})"
    ))
    .map(|n| n > 0)
}

macro_rules! entry {
    ($($(#[$m:meta])* $name:ident($($a:ident: $t:ty),* $(,)?) $(-> $r:ty)? = $e:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// Each pointer is what `sqlite3.h` asks for.
        #[unsafe(no_mangle)]
        #[allow(clippy::too_many_arguments)]
        pub unsafe extern "C" fn $name($($a: $t),*) $(-> $r)? {
            // SAFETY: the caller's promise.
            #[allow(unused_unsafe)]
            unsafe { $e }
        }
    )*};
}

entry! {
    /// Registers an SQL function, or with null callbacks removes one.
    sqlite3_create_function(
        db: *mut sqlite3, name: *const c_char, n: c_int, enc: c_int, p: *mut c_void,
        func: Option<RowFn>, step: Option<RowFn>, last: Option<EndFn>,
    ) -> c_int = sqlite3_create_function_v2(db, name, n, enc, p, func, step, last, None);
    sqlite3_create_function16(
        db: *mut sqlite3, name: *const c_void, n: c_int, enc: c_int, p: *mut c_void,
        func: Option<RowFn>, step: Option<RowFn>, last: Option<EndFn>,
    ) -> c_int = {
        let name = (!name.is_null()).then(|| from_utf16(wide_bytes(name), NATIVE, false));
        let calls = Callbacks { func, step, last, ..Callbacks::default() };
        create(db, name.as_deref(), n, enc, UserData { p, del: None }, calls)
    };
    /// (The destructor also runs when the call fails.)
    sqlite3_create_function_v2(
        db: *mut sqlite3, name: *const c_char, n: c_int, enc: c_int, p: *mut c_void,
        func: Option<RowFn>, step: Option<RowFn>, last: Option<EndFn>, del: Destructor,
    ) -> c_int = {
        let calls = Callbacks { func, step, last, ..Callbacks::default() };
        create(db, name_of(name), n, enc, UserData { p, del }, calls)
    };
    /// Registers an aggregate that also runs as a window function.
    sqlite3_create_window_function(
        db: *mut sqlite3, name: *const c_char, n: c_int, enc: c_int, p: *mut c_void,
        step: Option<RowFn>, last: Option<EndFn>, value: Option<EndFn>,
        inverse: Option<RowFn>, del: Destructor,
    ) -> c_int = {
        let calls = Callbacks { func: None, step, last, value, inverse };
        create(db, name_of(name), n, enc, UserData { p, del }, calls)
    };
    /// Makes sure a function of this name exists: one that fails, when
    /// there is no other.
    sqlite3_overload_function(db: *mut sqlite3, name: *const c_char, n: c_int) -> c_int = {
        let Some(text) = name_of(name) else { return SQLITE_MISUSE };
        let mut found = false;
        let look = |d: &mut Db| match known(d, &String::from_utf8_lossy(text), n) {
            Ok(k) => { found = k; SQLITE_OK }
            Err(f) => d.fail(f),
        };
        let rc = guard(SQLITE_ERROR, || with(db, look));
        if rc != SQLITE_OK || found {
            return rc;
        }
        let copy = mem::dup(text).cast();
        sqlite3_create_function_v2(
            db, name, n, SQLITE_UTF8, copy, Some(invalid), None, None, Some(mem::sqlite3_free),
        )
    };

    // ---- What a running function asks.

    /// The aggregate's memory: `n` zero bytes at the first call.
    sqlite3_aggregate_context(ctx: *mut sqlite3_context, n: c_int) -> *mut c_void = {
        let Some(m) = ctx.as_ref().and_then(|c| c.group.as_ref()) else {
            return ptr::null_mut();
        };
        if !m.asked.get() && n > 0 {
            let p = mem::sqlite3_malloc(n);
            if !p.is_null() {
                p.cast::<u8>().write_bytes(0, n as usize);
                m.asked.set(true);
                m.p.set(p);
            }
        }
        m.p.get()
    };
    /// How many rows the aggregate has taken in.
    sqlite3_aggregate_count(ctx: *mut sqlite3_context) -> c_int = ctx
        .as_ref()
        .and_then(|c| c.group.as_ref())
        .map_or(0, |m| m.steps.get());
    /// The connection the function was registered on.
    sqlite3_context_db_handle(ctx: *mut sqlite3_context) -> *mut sqlite3 =
        ctx.as_ref().map_or(ptr::null_mut(), |c| c.function().db);
    /// The data the function was registered with.
    sqlite3_user_data(ctx: *mut sqlite3_context) -> *mut c_void =
        ctx.as_ref().map_or(ptr::null_mut(), |c| c.function().data.p);
    /// The data kept for argument `n`.
    sqlite3_get_auxdata(ctx: *mut sqlite3_context, n: c_int) -> *mut c_void = ctx
        .as_ref()
        .and_then(|c| c.aux.iter().find(|a| a.arg == n))
        .map_or(ptr::null_mut(), |a| a.data.p);
    /// Keeps data for argument `n`, until the call ends.
    sqlite3_set_auxdata(
        ctx: *mut sqlite3_context, n: c_int, p: *mut c_void, del: Destructor,
    ) = {
        let data = UserData { p, del };
        let Some(c) = ctx.as_mut() else { return };
        // (The old data's destructor runs after the new data is in.)
        let old = match c.aux.iter_mut().find(|a| a.arg == n) {
            Some(a) => Some(core::mem::replace(&mut a.data, data)),
            None => {
                c.aux.push(Aux { arg: n, data });
                None
            }
        };
        drop(old);
    };

    // ---- What it returns.

    /// Returns a blob, copied.
    sqlite3_result_blob(ctx: *mut sqlite3_context, z: *const c_void, n: c_int, del: Destructor) =
        bytes(ctx, z, u64::try_from(n).ok().or(Some(0)), del, 0);
    sqlite3_result_blob64(ctx: *mut sqlite3_context, z: *const c_void, n: u64, del: Destructor) =
        bytes(ctx, z, Some(n), del, 0);
    sqlite3_result_double(ctx: *mut sqlite3_context, r: c_double) =
        set(ctx, if r.is_nan() { Val::Null } else { Val::Real(r) });
    /// Fails with a message.
    sqlite3_result_error(ctx: *mut sqlite3_context, z: *const c_char, n: c_int) = {
        let m = bounded(z, usize::try_from(n).ok());
        if let Some(c) = ctx.as_mut() {
            c.fail(SQLITE_ERROR, m);
        }
    };
    sqlite3_result_error16(ctx: *mut sqlite3_context, z: *const c_void, n: c_int) = {
        let b = match usize::try_from(n) {
            Ok(n) => core::slice::from_raw_parts(z.cast::<u8>(), n & !1),
            Err(_) => wide_bytes(z),
        };
        if let Some(c) = ctx.as_mut() {
            c.fail(SQLITE_ERROR, &from_utf16(b, NATIVE, true));
        }
    };
    /// Fails with a result code, and its message unless one was given.
    sqlite3_result_error_code(ctx: *mut sqlite3_context, rc: c_int) = {
        if let Some(c) = ctx.as_mut() {
            c.err = if rc == 0 { -1 } else { rc };
            if matches!(c.out, Val::Null) {
                c.out = Val::Text(Buf::new(errstr(rc).to_bytes()));
            }
        }
    };
    sqlite3_result_error_nomem(ctx: *mut sqlite3_context) = {
        if let Some(c) = ctx.as_mut() {
            c.out = Val::Null;
            c.err = SQLITE_NOMEM;
        }
    };
    sqlite3_result_error_toobig(ctx: *mut sqlite3_context) = {
        if let Some(c) = ctx.as_mut() {
            c.too_big();
        }
    };
    sqlite3_result_int(ctx: *mut sqlite3_context, v: c_int) = set(ctx, Val::Int(v.into()));
    sqlite3_result_int64(ctx: *mut sqlite3_context, v: i64) = set(ctx, Val::Int(v));
    sqlite3_result_null(ctx: *mut sqlite3_context) = set(ctx, Val::Null);
    /// Returns NULL: a pointer does not travel between functions here.
    sqlite3_result_pointer(
        ctx: *mut sqlite3_context, p: *mut c_void, _kind: *const c_char, del: Destructor,
    ) = {
        set(ctx, Val::Null);
        destroy(del, p);
    };
    /// Returns a string builder's text; `mode` says who keeps it.
    sqlite3_result_str(ctx: *mut sqlite3_context, s: *mut sqlite3_str, mode: c_int) = {
        let Some(c) = ctx.as_mut() else { return };
        match sqlite3_str_errcode(s) {
            SQLITE_OK => {
                let (z, n) = (sqlite3_str_value(s), sqlite3_str_length(s));
                c.set(Val::Text(Buf::new(if z.is_null() {
                    &[]
                } else {
                    core::slice::from_raw_parts(z.cast::<u8>(), n as usize)
                })));
                if mode != SQLITE_COPY {
                    sqlite3_str_reset(s);
                }
            }
            SQLITE_NOMEM => sqlite3_result_error_nomem(ctx),
            _ => c.too_big(),
        }
        if mode == SQLITE_FINISH {
            sqlite3_str_free(s);
        }
    };
    /// Gives the result set before it a subtype.
    sqlite3_result_subtype(ctx: *mut sqlite3_context, t: c_uint) = {
        if let Some(c) = ctx.as_mut() {
            c.subtype = t as u8;
        }
    };
    /// Returns UTF-8 text of `n` bytes, or up to its NUL.
    sqlite3_result_text(ctx: *mut sqlite3_context, z: *const c_char, n: c_int, del: Destructor) =
        bytes(ctx, z.cast(), u64::try_from(n).ok(), del, SQLITE_UTF8);
    sqlite3_result_text16(ctx: *mut sqlite3_context, z: *const c_void, n: c_int, del: Destructor) =
        bytes(ctx, z, u64::try_from(n).ok(), del, SQLITE_UTF16);
    sqlite3_result_text16le(
        ctx: *mut sqlite3_context, z: *const c_void, n: c_int, del: Destructor,
    ) = bytes(ctx, z, u64::try_from(n).ok(), del, SQLITE_UTF16LE);
    sqlite3_result_text16be(
        ctx: *mut sqlite3_context, z: *const c_void, n: c_int, del: Destructor,
    ) = bytes(ctx, z, u64::try_from(n).ok(), del, SQLITE_UTF16BE);
    /// Returns text in the encoding `enc`.
    sqlite3_result_text64(
        ctx: *mut sqlite3_context, z: *const c_char, n: u64, del: Destructor, enc: c_uchar,
    ) = bytes(ctx, z.cast(), Some(n), del, c_int::from(enc).max(1));
    /// Returns a copy of a value.
    sqlite3_result_value(ctx: *mut sqlite3_context, v: *mut sqlite3_value) = {
        let (v, t) = v.as_ref().map_or((Val::Null, 0), |v| (v.val().clone(), v.subtype()));
        if let Some(c) = ctx.as_mut() {
            c.set(v);
            if c.err != SQLITE_TOOBIG {
                c.subtype = t;
            }
        }
    };
    /// Returns a blob of `n` zero bytes.
    sqlite3_result_zeroblob(ctx: *mut sqlite3_context, n: c_int) = {
        sqlite3_result_zeroblob64(ctx, u64::try_from(n).unwrap_or(0));
    };
    sqlite3_result_zeroblob64(ctx: *mut sqlite3_context, n: u64) -> c_int = {
        let Some(c) = ctx.as_mut() else { return SQLITE_MISUSE };
        if n > c.most() as u64 {
            c.too_big();
            return SQLITE_TOOBIG;
        }
        c.set(Val::Zero(n as usize));
        SQLITE_OK
    };
}

unsafe fn set(ctx: *mut sqlite3_context, v: Val) {
    // SAFETY: the callers' promise.
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.set(v);
    }
}

/// Returns `n` bytes at `z`, or up to its NUL, as text in the encoding
/// `enc` or for 0 as a blob.
unsafe fn bytes(
    ctx: *mut sqlite3_context,
    z: *const c_void,
    n: Option<u64>,
    del: Destructor,
    enc: c_int,
) {
    // SAFETY: the callers' promise.
    unsafe {
        let Some(c) = ctx.as_mut() else {
            return destroy(del, z.cast_mut());
        };
        if z.is_null() {
            return c.set(Val::Null);
        }
        let wide = matches!(enc, SQLITE_UTF16 | SQLITE_UTF16LE | SQLITE_UTF16BE);
        if n.is_some_and(|n| n > c.most() as u64) {
            c.too_big();
        } else {
            let b = match n {
                Some(n) => {
                    let n = if wide { n & !1 } else { n };
                    core::slice::from_raw_parts(z.cast::<u8>(), n as usize)
                }
                None if wide => wide_bytes(z),
                None => CStr::from_ptr(z.cast()).to_bytes(),
            };
            c.set(match enc {
                0 => Val::Blob(Buf::new(b)),
                SQLITE_UTF16LE => Val::Text(Buf::from_vec(from_utf16(b, 0, true))),
                SQLITE_UTF16BE => Val::Text(Buf::from_vec(from_utf16(b, 1, true))),
                SQLITE_UTF16 => Val::Text(Buf::from_vec(from_utf16(b, NATIVE, true))),
                _ => Val::Text(Buf::new(b)),
            });
        }
        destroy(del, z.cast_mut());
    }
}
