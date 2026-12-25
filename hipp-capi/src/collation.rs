//! Application-defined collations: `sqlite3_create_collation_v2()` and
//! `sqlite3_collation_needed()`.
//!
//! As for functions, the connection keeps the definitions and gives them
//! to the engine whenever it opens its own connection.

use core::cmp::Ordering;
use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use std::rc::Rc;

use hipp::Connection;

use crate::abi::*;
use crate::db::{Db, Fail, quoted, sqlite3, with, with_or};
use crate::function::{Destructor, UserData, name_of};
use crate::guard;
use crate::meta::unquote;
use crate::storage::Store;
use crate::text::{Kind, token};
use crate::value::{Buf, NATIVE, Val, from_utf16, to_utf16, wide_bytes};

/// The application's comparison of two strings, by their lengths in
/// bytes.
type Compare =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int;
type Needed = unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_char);
type Needed16 = unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_void);

/// The engine's own.
const BUILT_IN: [&str; 3] = ["BINARY", "NOCASE", "RTRIM"];

/// The collations as SQLite looks for one: in the database's encoding,
/// which is always UTF-8 for the callbacks here, then in the others.
const ENCODINGS: [c_int; 3] = [SQLITE_UTF8, SQLITE_UTF16BE, SQLITE_UTF16LE];

struct Collation {
    data: UserData,
    compare: Compare,
    enc: c_int,
}

impl Collation {
    fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        let run = |a: &[u8], b: &[u8]| {
            // SAFETY: the application's function, called as `sqlite3.h`
            // says.
            let c = unsafe {
                (self.compare)(
                    self.data.p,
                    a.len() as c_int,
                    a.as_ptr().cast(),
                    b.len() as c_int,
                    b.as_ptr().cast(),
                )
            };
            c.cmp(&0)
        };
        if self.enc == SQLITE_UTF8 {
            return run(a, b);
        }
        let order = usize::from(self.enc == SQLITE_UTF16BE);
        run(&to_utf16(a, order), &to_utf16(b, order))
    }
}

struct Def {
    name: String,
    enc: c_int,
    body: Rc<Collation>,
}

/// What to call for a collation that is not defined.
#[derive(Clone, Copy)]
enum Ask {
    Utf8(Needed, *mut c_void),
    Utf16(Needed16, *mut c_void),
}

/// A connection's collations.
#[derive(Default)]
pub struct Collations {
    defs: Vec<Def>,
    ask: Option<Ask>,
}

impl Collations {
    fn find(&self, name: &str, enc: c_int) -> Option<usize> {
        self.defs
            .iter()
            .position(|d| d.enc == enc && d.name.eq_ignore_ascii_case(name))
    }

    fn known(&self, name: &str) -> bool {
        BUILT_IN.iter().any(|b| b.eq_ignore_ascii_case(name))
            || self.defs.iter().any(|d| d.name.eq_ignore_ascii_case(name))
    }

    /// Gives the engine what `name` now stands for.
    fn apply(&self, name: &str, conn: &mut Connection<Store>) -> Result<(), Fail> {
        let best = ENCODINGS.iter().find_map(|&e| self.find(name, e));
        let r = match best {
            Some(i) => {
                let c = Rc::clone(&self.defs[i].body);
                conn.create_collation(name, move |a, b| c.compare(a, b))
            }
            None => conn.remove_collation(name),
        };
        r.map_err(|e| Fail::new(e.result_code().get(), e.message()))
    }

    /// Gives every collation to a newly opened engine connection.
    pub fn register(&self, conn: &mut Connection<Store>) -> Result<(), Fail> {
        self.defs.iter().try_for_each(|d| self.apply(&d.name, conn))
    }
}

unsafe fn create(
    db: *mut sqlite3,
    name: Option<&[u8]>,
    enc: c_int,
    p: *mut c_void,
    compare: Option<Compare>,
    del: Destructor,
) -> c_int {
    // Dropped once nothing refers to the connection's state: the
    // destructor is the application's.
    let mut replaced = None;
    let run = |d: &mut Db| {
        // (The flags beside the encoding do not fit its byte. Misuse is
        // returned only, not kept on the connection.)
        let enc = match enc & 0xff {
            SQLITE_UTF16 | SQLITE_UTF16_ALIGNED if NATIVE == 0 => SQLITE_UTF16LE,
            SQLITE_UTF16 | SQLITE_UTF16_ALIGNED => SQLITE_UTF16BE,
            e @ (SQLITE_UTF8 | SQLITE_UTF16LE | SQLITE_UTF16BE) => e,
            _ => return SQLITE_MISUSE,
        };
        let Some(name) = name else {
            return SQLITE_MISUSE;
        };
        let Ok(name) = core::str::from_utf8(name) else {
            return d.fail(Fail::new(SQLITE_ERROR, "the name is not valid UTF-8"));
        };
        if d.collations.known(name) && d.others_running(ptr::null()) {
            return d.fail(Fail::new(
                SQLITE_BUSY,
                "unable to delete/modify collation sequence due to active statements",
            ));
        }
        if name.eq_ignore_ascii_case(BUILT_IN[0]) {
            return d.fail(Fail::new(
                SQLITE_ERROR,
                "hipp does not support replacing the BINARY collation",
            ));
        }
        // What can fail comes first: the caller keeps the data then.
        if d.is_open()
            && let Err(e) = d.engine()
        {
            return d.fail(e);
        }
        if let Some(i) = d.collations.find(name, enc) {
            replaced = Some(d.collations.defs.remove(i));
        }
        if let Some(compare) = compare {
            d.collations.defs.push(Def {
                name: name.to_owned(),
                enc,
                body: Rc::new(Collation {
                    data: UserData { p, del },
                    compare,
                    enc,
                }),
            });
        }
        let r = d.apply_collation(name);
        d.done(r)
    };
    // SAFETY: the callers' promise.
    guard(SQLITE_ERROR, || unsafe { with(db, run) })
}

impl Db {
    fn apply_collation(&mut self, name: &str) -> Result<(), Fail> {
        if !self.is_open() {
            return Ok(());
        }
        self.engine()?;
        let _inside = self.enter();
        let conn = ptr::from_mut(self.engine()?);
        // SAFETY: the engine's connection is not part of `self`, and no
        // statement borrows it once `engine` has returned.
        self.collations.apply(name, unsafe { &mut *conn })
    }
}

/// The names that follow COLLATE in `sql`.
fn named(sql: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut after = false;
    let mut i = 0;
    while i < sql.len() {
        let (k, end) = token(sql, i);
        if k != Kind::Space {
            let t = &sql[i..end];
            if after {
                out.push(String::from_utf8_lossy(&unquote(t)).into_owned());
            }
            after = !after && k == Kind::Word && t.eq_ignore_ascii_case(b"collate");
        }
        i = end;
    }
    out
}

/// Whether the application wants to hear of missing collations.
///
/// # Safety
///
/// `db` is null or a live connection.
pub unsafe fn asks(db: *mut sqlite3) -> bool {
    // SAFETY: the caller's promise.
    unsafe { with_or(db, false, |d| d.collations.ask.is_some()) }
}

/// Asks the application for each unknown collation `sql` names, and
/// returns whether all it names are known then. No reference to the
/// connection's state is in use meanwhile: the application is expected to
/// call the interface.
///
/// # Safety
///
/// `db` is null or a live connection.
pub unsafe fn ask(db: *mut sqlite3, sql: &[u8]) -> bool {
    let mut all = true;
    for name in named(sql) {
        // SAFETY: the caller's promise.
        unsafe {
            let known = || with_or(db, true, |d| d.collations.known(&name));
            if known() {
                continue;
            }
            match with_or(db, None, |d| d.collations.ask) {
                Some(Ask::Utf8(f, arg)) => {
                    let z = Buf::new(name.as_bytes());
                    f(arg, db, SQLITE_UTF8, z.ptr());
                }
                Some(Ask::Utf16(f, arg)) => {
                    let z = Buf::from_vec(to_utf16(name.as_bytes(), NATIVE));
                    f(arg, db, SQLITE_UTF8, z.ptr().cast());
                }
                None => return false,
            }
            all &= known();
        }
    }
    all
}

/// [`ask`], for what the schemas of the connection's databases name. (The
/// engine does not say which name a table lacks.) Returns whether the
/// application was asked for one and defined it.
///
/// # Safety
///
/// As [`ask`].
pub unsafe fn ask_for_schema(db: *mut sqlite3) -> bool {
    let texts = |d: &mut Db| {
        let mut out = Vec::new();
        for name in d.databases() {
            let sql = format!("SELECT sql FROM {}.sqlite_schema", quoted(&name));
            let rows = d.query(&sql).unwrap_or_default();
            out.extend(rows.into_iter().flatten().filter_map(|v| match v {
                Val::Text(t) => Some(t),
                _ => None,
            }));
        }
        out
    };
    // SAFETY: the caller's promise.
    unsafe {
        let count = || with_or(db, 0, |d| d.collations.defs.len());
        let before = count();
        for t in with_or(db, Vec::new(), texts) {
            ask(db, t.bytes());
        }
        count() > before
    }
}

unsafe fn needed(db: *mut sqlite3, ask: Option<Ask>) -> c_int {
    // SAFETY: the callers' promise.
    unsafe {
        with(db, |d| {
            d.collations.ask = ask;
            SQLITE_OK
        })
    }
}

macro_rules! entry {
    ($($(#[$m:meta])* $name:ident($($a:ident: $t:ty),* $(,)?) = $e:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// Each pointer is what `sqlite3.h` asks for.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($a: $t),*) -> c_int {
            // SAFETY: the caller's promise.
            unsafe { $e }
        }
    )*};
}

entry! {
    /// Registers a collation, or with a null `f` removes one.
    sqlite3_create_collation(
        db: *mut sqlite3, name: *const c_char, enc: c_int, p: *mut c_void, f: Option<Compare>,
    ) = create(db, name_of(name), enc, p, f, None);
    sqlite3_create_collation16(
        db: *mut sqlite3, name: *const c_void, enc: c_int, p: *mut c_void, f: Option<Compare>,
    ) = {
        let name = (!name.is_null()).then(|| from_utf16(wide_bytes(name), NATIVE, false));
        create(db, name.as_deref(), enc, p, f, None)
    };
    /// (The destructor does not run when the call fails: the caller keeps
    /// the data then.)
    sqlite3_create_collation_v2(
        db: *mut sqlite3, name: *const c_char, enc: c_int, p: *mut c_void, f: Option<Compare>,
        del: Destructor,
    ) = create(db, name_of(name), enc, p, f, del);
    /// Sets the function called for a collation that is not defined, for
    /// it to define.
    sqlite3_collation_needed(db: *mut sqlite3, arg: *mut c_void, f: Option<Needed>) =
        needed(db, f.map(|f| Ask::Utf8(f, arg)));
    sqlite3_collation_needed16(db: *mut sqlite3, arg: *mut c_void, f: Option<Needed16>) =
        needed(db, f.map(|f| Ask::Utf16(f, arg)));
}
