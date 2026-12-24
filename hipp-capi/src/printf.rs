//! SQLite's printf, over the engine's `printf()` SQL function, and the
//! `sqlite3_str` string builder.
//!
//! `csrc/variadic.c` reads the C arguments; here each becomes the SQL
//! value the format's conversion expects.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::sync::Mutex;

use hipp::OwnedValue;
use hipp::record::Value;

use crate::abi::*;
use crate::mem;

/// `hipp_arg` of `csrc/variadic.c`.
#[repr(C)]
pub struct Arg {
    kind: c_int,
    prec: c_int,
    chars: c_int,
    i: i64,
    r: f64,
    p: *mut c_void,
}

/// At most `max` bytes of the string at `z`, up to its NUL.
///
/// # Safety
///
/// `z` is readable up to its NUL or for `max` bytes.
pub unsafe fn bounded<'a>(z: *const c_char, max: Option<usize>) -> &'a [u8] {
    let mut n = 0;
    // SAFETY: the scan stops at the first of the two ends.
    unsafe {
        while max.is_none_or(|m| n < m) && z.add(n).read() != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(z.cast(), n)
    }
}

/// At most `max` characters of the UTF-8 string at `z`, up to its NUL.
///
/// # Safety
///
/// `z` is readable up to its NUL or for `max` characters.
unsafe fn first_chars<'a>(z: *const c_char, max: Option<usize>) -> &'a [u8] {
    let (mut n, mut left) = (0, max);
    // SAFETY: the scan stops at the first of the two ends.
    unsafe {
        let at = |n: usize| z.cast::<u8>().add(n).read();
        while left != Some(0) && at(n) != 0 {
            let lead = at(n) >= 0xc0;
            n += 1;
            while lead && at(n) & 0xc0 == 0x80 {
                n += 1;
            }
            left = left.map(|l| l - 1);
        }
        core::slice::from_raw_parts(z.cast(), n)
    }
}

/// The formatted text; `None` past the length limit.
///
/// # Safety
///
/// `fmt` is null or a C string; `args` holds what `collect()` read for it.
unsafe fn format(fmt: *const c_char, args: *const Arg, n: c_int) -> Option<Vec<u8>> {
    if fmt.is_null() {
        return Some(Vec::new());
    }
    let args = match usize::try_from(n) {
        // SAFETY: the caller's promise.
        Ok(n) if n > 0 => unsafe { core::slice::from_raw_parts(args, n) },
        _ => &[],
    };
    // SAFETY: the caller's promise.
    let fmt = unsafe { CStr::from_ptr(fmt) }.to_bytes();
    if fmt.is_empty() {
        return Some(Vec::new());
    }
    let mut v = vec![OwnedValue::from_value(Value::Text(fmt))];
    for a in args {
        let mut utf8 = [0; 4];
        v.push(match a.kind {
            0 => OwnedValue::Integer(a.i),
            1 => OwnedValue::Real(a.r),
            3 => {
                let c = u32::try_from(a.i)
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or(char::REPLACEMENT_CHARACTER);
                OwnedValue::from_value(Value::Text(c.encode_utf8(&mut utf8).as_bytes()))
            }
            _ if a.p.is_null() => OwnedValue::Null,
            _ => {
                // SAFETY: a string argument, readable to its NUL or for
                // its precision.
                let s = unsafe {
                    let max = usize::try_from(a.prec).ok();
                    if a.chars == 0 {
                        bounded(a.p.cast(), max)
                    } else {
                        first_chars(a.p.cast(), max)
                    }
                };
                OwnedValue::from_value(Value::Text(s))
            }
        });
    }
    let out = hipp::func::printf::<()>(&v).ok();
    for a in args.iter().filter(|a| a.kind == 4) {
        // SAFETY: `%z` hands over a string from `sqlite3_malloc()`.
        unsafe { mem::sqlite3_free(a.p) }
    }
    match out? {
        OwnedValue::Text(t) => Some(t.as_slice().to_vec()),
        _ => Some(Vec::new()),
    }
}

/// # Safety
///
/// Called by `csrc/variadic.c` with what it collected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_vmprintf(
    fmt: *const c_char,
    args: *const Arg,
    n: c_int,
) -> *mut c_char {
    if fmt.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the caller's promise.
    unsafe { format(fmt, args, n) }.map_or(ptr::null_mut(), |t| mem::dup(&t))
}

/// # Safety
///
/// As [`hipp_rs_vmprintf`]; `buf` has room for `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_vsnprintf(
    size: c_int,
    buf: *mut c_char,
    fmt: *const c_char,
    args: *const Arg,
    n: c_int,
) -> *mut c_char {
    let Some(room) = usize::try_from(size).ok().and_then(|s| s.checked_sub(1)) else {
        return buf;
    };
    // SAFETY: the caller's promise.
    unsafe {
        let t = format(fmt, args, n).unwrap_or_default();
        let len = t.len().min(room);
        ptr::copy_nonoverlapping(t.as_ptr(), buf.cast(), len);
        buf.add(len).write(0);
    }
    buf
}

/// The application's `SQLITE_CONFIG_LOG` callback and its argument.
type LogFn = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);
static LOG: Mutex<Option<(LogFn, usize)>> = Mutex::new(None);

/// Sets the error log callback; null turns it off.
///
/// # Safety
///
/// `f` is null or a function of `sqlite3_config(SQLITE_CONFIG_LOG)`'s type.
pub unsafe fn set_log(f: *mut c_void, arg: *mut c_void) {
    let f = if f.is_null() {
        None
    } else {
        // SAFETY: the caller's promise.
        Some(unsafe { core::mem::transmute::<*mut c_void, LogFn>(f) })
    };
    if let Ok(mut l) = LOG.lock() {
        *l = f.map(|f| (f, arg as usize));
    }
}

/// Sends `msg` to the error log.
pub fn log(rc: c_int, msg: &[u8]) {
    let l = LOG.lock().map_or(None, |l| *l);
    if let Some((f, arg)) = l {
        let m = crate::value::Buf::new(msg);
        // SAFETY: the application gave the callback for this use.
        unsafe { f(arg as *mut c_void, rc, m.ptr()) }
    }
}

/// # Safety
///
/// As [`hipp_rs_vmprintf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_log(rc: c_int, fmt: *const c_char, args: *const Arg, n: c_int) {
    // SAFETY: the caller's promise.
    if let Some(t) = unsafe { format(fmt, args, n) } {
        log(rc, &t);
    }
}

/// A string under construction (`sqlite3_str`).
#[allow(non_camel_case_types)]
pub struct sqlite3_str {
    /// The text and its NUL.
    text: Vec<u8>,
    max: usize,
    err: c_int,
}

impl sqlite3_str {
    fn len(&self) -> usize {
        self.text.len() - 1
    }

    fn append(&mut self, b: &[u8]) {
        if self.err != SQLITE_OK {
            return;
        }
        if self.len() + b.len() >= self.max {
            self.clear();
            self.err = SQLITE_TOOBIG;
            return;
        }
        self.text.pop();
        self.text.extend_from_slice(b);
        self.text.push(0);
    }

    fn clear(&mut self) {
        self.text.clear();
        self.text.push(0);
    }
}

/// A new builder, limited to the connection's `SQLITE_LIMIT_LENGTH`.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_new(db: *mut crate::db::sqlite3) -> *mut sqlite3_str {
    let max = if db.is_null() {
        1_000_000_000
    } else {
        // SAFETY: the caller's promise.
        unsafe { crate::db::sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1) }
    };
    Box::into_raw(Box::new(sqlite3_str {
        text: vec![0],
        max: usize::try_from(max).unwrap_or(0),
        err: SQLITE_OK,
    }))
}

/// Destroys the builder and returns its text (to free with
/// `sqlite3_free()`), null when it is empty or failed.
///
/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_finish(s: *mut sqlite3_str) -> *mut c_char {
    if s.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the caller's promise.
    let s = unsafe { Box::from_raw(s) };
    if s.err != SQLITE_OK || s.len() == 0 {
        return ptr::null_mut();
    }
    mem::dup(&s.text[..s.len()])
}

/// # Safety
///
/// As for [`sqlite3_str_finish`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_free(s: *mut sqlite3_str) {
    if !s.is_null() {
        // SAFETY: the caller's promise.
        drop(unsafe { Box::from_raw(s) });
    }
}

/// # Safety
///
/// `s` is null or a live builder; `z` holds `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_append(s: *mut sqlite3_str, z: *const c_char, n: c_int) {
    // SAFETY: the caller's promise.
    unsafe {
        if let (Some(s), Ok(n)) = (s.as_mut(), usize::try_from(n))
            && n > 0
        {
            s.append(core::slice::from_raw_parts(z.cast(), n));
        }
    }
}

/// # Safety
///
/// `s` is null or a live builder; `z` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendall(s: *mut sqlite3_str, z: *const c_char) {
    // SAFETY: the caller's promise.
    unsafe {
        if let Some(s) = s.as_mut()
            && !z.is_null()
        {
            s.append(CStr::from_ptr(z).to_bytes());
        }
    }
}

/// Appends `n` copies of the byte `c`.
///
/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendchar(s: *mut sqlite3_str, n: c_int, c: c_char) {
    // SAFETY: the caller's promise.
    if let (Some(s), Ok(n)) = (unsafe { s.as_mut() }, usize::try_from(n)) {
        // (Checked before the bytes are made.)
        if n >= s.max {
            s.clear();
            s.err = SQLITE_TOOBIG;
        } else {
            s.append(&vec![c as u8; n]);
        }
    }
}

/// # Safety
///
/// `s` is null or a live builder; the rest as [`hipp_rs_vmprintf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_str_vappendf(
    s: *mut sqlite3_str,
    fmt: *const c_char,
    args: *const Arg,
    n: c_int,
) {
    // SAFETY: the caller's promise.
    unsafe {
        let text = if n < 0 { None } else { format(fmt, args, n) };
        if let Some(s) = s.as_mut() {
            match text {
                Some(t) => s.append(&t),
                None => {
                    s.clear();
                    s.err = if n < 0 { SQLITE_NOMEM } else { SQLITE_TOOBIG };
                }
            }
        }
    }
}

/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_reset(s: *mut sqlite3_str) {
    // SAFETY: the caller's promise.
    if let Some(s) = unsafe { s.as_mut() } {
        s.clear();
    }
}

/// Shortens the text to `n` bytes; no effect when it is shorter.
///
/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_truncate(s: *mut sqlite3_str, n: c_int) {
    // SAFETY: the caller's promise.
    if let (Some(s), Ok(n)) = (unsafe { s.as_mut() }, usize::try_from(n))
        && n < s.len()
    {
        s.text.truncate(n);
        s.text.push(0);
    }
}

/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_errcode(s: *mut sqlite3_str) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { s.as_ref() }.map_or(SQLITE_NOMEM, |s| s.err)
}

/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_length(s: *mut sqlite3_str) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { s.as_ref() }.map_or(0, |s| s.len() as c_int)
}

/// The text so far, valid until the builder changes; null when empty.
///
/// # Safety
///
/// `s` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_value(s: *mut sqlite3_str) -> *mut c_char {
    // SAFETY: the caller's promise.
    match unsafe { s.as_mut() } {
        Some(s) if s.len() > 0 => s.text.as_mut_ptr().cast(),
        _ => ptr::null_mut(),
    }
}
