//! `sqlite3_value`: one SQL value and the text forms asked of it.

use core::ffi::{c_char, c_int, c_uchar, c_uint, c_void};
use core::ptr;

use hipp::{OwnedValue, Value};

use crate::abi::*;

/// Bytes followed by two NULs, so a pointer to them is a C string in
/// UTF-8 and UTF-16 alike.
#[derive(Clone, Debug)]
pub struct Buf(Vec<u8>);

impl Buf {
    pub fn new(b: &[u8]) -> Self {
        let mut v = Vec::with_capacity(b.len() + 2);
        v.extend_from_slice(b);
        v.extend_from_slice(&[0, 0]);
        Self(v)
    }

    pub fn from_vec(mut v: Vec<u8>) -> Self {
        v.extend_from_slice(&[0, 0]);
        Self(v)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0[..self.0.len() - 2]
    }

    pub fn ptr(&self) -> *const c_char {
        self.0.as_ptr().cast()
    }
}

/// A value's storage class and content.
#[derive(Clone, Debug)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(Buf),
    Blob(Buf),
    /// `sqlite3_bind_zeroblob()`: that many zero bytes.
    Zero(usize),
}

impl Val {
    pub fn of(v: Value<'_>) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Integer(i) => Self::Int(i),
            Value::Real(r) => Self::Real(r),
            Value::Text(t) => Self::Text(Buf::new(t)),
            Value::Blob(b) => Self::Blob(Buf::new(b)),
        }
    }

    pub fn owned(&self) -> OwnedValue {
        match self {
            Self::Null => OwnedValue::Null,
            Self::Int(i) => OwnedValue::Integer(*i),
            Self::Real(r) => OwnedValue::Real(*r),
            Self::Text(t) => OwnedValue::from_value(Value::Text(t.bytes())),
            Self::Blob(b) => OwnedValue::from_value(Value::Blob(b.bytes())),
            Self::Zero(n) => OwnedValue::from_value(Value::Blob(&vec![0; *n])),
        }
    }

    pub const fn kind(&self) -> c_int {
        match self {
            Self::Null => SQLITE_NULL,
            Self::Int(_) => SQLITE_INTEGER,
            Self::Real(_) => SQLITE_FLOAT,
            Self::Text(_) => SQLITE_TEXT,
            Self::Blob(_) | Self::Zero(_) => SQLITE_BLOB,
        }
    }

    /// Roughly the bytes the value takes.
    pub const fn size(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Int(_) | Self::Real(_) => 8,
            Self::Text(b) | Self::Blob(b) => b.0.len() - 2,
            Self::Zero(n) => *n,
        }
    }
}

/// A pointer bound with `sqlite3_bind_pointer()`.
#[derive(Debug)]
struct Pointer {
    p: *mut c_void,
    kind: *const c_char,
    del: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Drop for Pointer {
    fn drop(&mut self) {
        if let Some(f) = self.del {
            // SAFETY: the application gave this destructor for `p`.
            unsafe { f(self.p) }
        }
    }
}

/// The C interface's value object.
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub struct sqlite3_value {
    val: Val,
    /// A number's text, once asked for.
    text: Option<Buf>,
    /// The text in UTF-16, by byte order (little, big endian).
    wide: [Option<Buf>; 2],
    pointer: Option<Pointer>,
    enc: c_int,
    subtype: u8,
}

impl Default for sqlite3_value {
    fn default() -> Self {
        Self::new(Val::Null)
    }
}

/// The host's byte order as an index of `sqlite3_value::wide`.
pub const NATIVE: usize = cfg!(target_endian = "big") as usize;

/// `text` in UTF-16, in the byte order `order` (0 little endian).
pub fn to_utf16(text: &[u8], order: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for u in String::from_utf8_lossy(text).encode_utf16() {
        out.extend_from_slice(&if order == 0 {
            u.to_le_bytes()
        } else {
            u.to_be_bytes()
        });
    }
    out
}

/// UTF-16 bytes as UTF-8. With `bom`, a leading byte-order mark is
/// removed and decides the byte order.
pub fn from_utf16(b: &[u8], mut order: usize, bom: bool) -> Vec<u8> {
    let mut b = b;
    if bom {
        match b {
            [0xff, 0xfe, rest @ ..] => (order, b) = (0, rest),
            [0xfe, 0xff, rest @ ..] => (order, b) = (1, rest),
            _ => {}
        }
    }
    let units = b.chunks_exact(2).map(|p| {
        if order == 0 {
            u16::from_le_bytes([p[0], p[1]])
        } else {
            u16::from_be_bytes([p[0], p[1]])
        }
    });
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect::<String>()
        .into_bytes()
}

/// The bytes of a NUL-terminated UTF-16 string.
///
/// # Safety
///
/// `z` is a readable UTF-16 string ending in a zero unit.
pub unsafe fn wide_bytes<'a>(z: *const c_void) -> &'a [u8] {
    let z = z.cast::<u8>();
    let mut n = 0;
    // SAFETY: the scan stops at the terminator.
    unsafe {
        while z.add(n).read() != 0 || z.add(n + 1).read() != 0 {
            n += 2;
        }
        core::slice::from_raw_parts(z, n)
    }
}

impl sqlite3_value {
    pub const fn new(val: Val) -> Self {
        Self {
            val,
            text: None,
            wide: [None, None],
            pointer: None,
            enc: SQLITE_UTF8,
            subtype: 0,
        }
    }

    /// A function's argument.
    pub const fn with_subtype(val: Val, subtype: u8) -> Self {
        let mut v = Self::new(val);
        v.subtype = subtype;
        v
    }

    pub const fn subtype(&self) -> u8 {
        self.subtype
    }

    pub const fn val(&self) -> &Val {
        &self.val
    }

    pub fn set_pointer(
        &mut self,
        p: *mut c_void,
        kind: *const c_char,
        del: Option<unsafe extern "C" fn(*mut c_void)>,
    ) {
        self.pointer = Some(Pointer { p, kind, del });
    }

    fn int(&self) -> i64 {
        match &self.val {
            Val::Int(i) => *i,
            Val::Null | Val::Zero(_) => 0,
            v => hipp::func::int64_value(&v.owned()),
        }
    }

    fn real(&self) -> f64 {
        match &self.val {
            Val::Real(r) => *r,
            Val::Null | Val::Zero(_) => 0.0,
            v => hipp::func::real_value(&v.owned()),
        }
    }

    /// The value as UTF-8 text, or a blob's bytes; `None` for NULL.
    fn utf8(&mut self) -> Option<&Buf> {
        if self.text.is_none() {
            let mut out = hipp::arena::AVec::new();
            match &self.val {
                Val::Int(i) => hipp::record::render_int(*i, &mut out),
                Val::Real(r) => hipp::record::render_real(*r, &mut out),
                Val::Zero(n) => self.text = Some(Buf::from_vec(vec![0; *n])),
                _ => {}
            }
            if matches!(self.val, Val::Int(_) | Val::Real(_)) {
                self.text = Some(Buf::new(out.as_slice()));
            }
        }
        match &self.val {
            Val::Null => None,
            Val::Text(b) | Val::Blob(b) => Some(b),
            _ => self.text.as_ref(),
        }
    }

    fn utf16(&mut self, order: usize) -> Option<&Buf> {
        if self.wide[order].is_none() {
            // (A blob's bytes are taken as the database's text, UTF-8.)
            let w = to_utf16(self.utf8()?.bytes(), order);
            self.wide[order] = Some(Buf::from_vec(w));
        }
        self.enc = if order == 0 {
            SQLITE_UTF16LE
        } else {
            SQLITE_UTF16BE
        };
        self.wide[order].as_ref()
    }

    /// Text that reads as a number becomes it (NUMERIC affinity).
    fn numeric(&mut self) -> c_int {
        if let Val::Text(t) = &self.val
            && let Some(n) = hipp::record::text_to_number(t.bytes())
        {
            let v = Val::of(n.as_value());
            *self = Self::new(v);
        }
        self.val.kind()
    }
}

/// Runs `f` on the value behind a pointer, a NULL value for null.
///
/// # Safety
///
/// `v` is null or a live value no other reference uses.
unsafe fn with<T>(v: *mut sqlite3_value, f: impl FnOnce(&mut sqlite3_value) -> T) -> T {
    // SAFETY: the caller's promise.
    match unsafe { v.as_mut() } {
        Some(v) => f(v),
        None => f(&mut sqlite3_value::default()),
    }
}

macro_rules! getters {
    ($($(#[$m:meta])* $name:ident -> $t:ty = $f:expr;)*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        ///
        /// `v` is null or a live value.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(v: *mut sqlite3_value) -> $t {
            // SAFETY: the caller's promise.
            unsafe { with(v, $f) }
        }
    )*};
}

getters! {
    /// The value's storage class.
    sqlite3_value_type -> c_int = |v| v.val.kind();
    /// The storage class after text that is a number becomes one.
    sqlite3_value_numeric_type -> c_int = sqlite3_value::numeric;
    /// The value as a 64-bit integer, by CAST's rules.
    sqlite3_value_int64 -> i64 = |v| v.int();
    /// The low 32 bits of the value as an integer.
    sqlite3_value_int -> c_int = |v| v.int() as c_int;
    /// The value as a double, by CAST's rules.
    sqlite3_value_double -> f64 = |v| v.real();
    /// The value as NUL-terminated UTF-8; null for NULL.
    sqlite3_value_text -> *const c_uchar =
        |v| v.utf8().map_or(ptr::null(), |b| b.ptr().cast());
    /// The value's bytes (a number's text); null for NULL and for none.
    sqlite3_value_blob -> *const c_void = |v| match v.utf8() {
        Some(b) if !b.bytes().is_empty() => b.ptr().cast(),
        _ => ptr::null(),
    };
    /// The length of the value's bytes as UTF-8 or as a blob.
    sqlite3_value_bytes -> c_int = |v| v.utf8().map_or(0, |b| b.bytes().len() as c_int);
    /// The value as UTF-16 in the host's byte order.
    sqlite3_value_text16 -> *const c_void =
        |v| v.utf16(NATIVE).map_or(ptr::null(), |b| b.ptr().cast());
    /// The value as little-endian UTF-16.
    sqlite3_value_text16le -> *const c_void =
        |v| v.utf16(0).map_or(ptr::null(), |b| b.ptr().cast());
    /// The value as big-endian UTF-16.
    sqlite3_value_text16be -> *const c_void =
        |v| v.utf16(1).map_or(ptr::null(), |b| b.ptr().cast());
    /// The length in bytes of the value as UTF-16, or of a blob.
    sqlite3_value_bytes16 -> c_int = |v| match &v.val {
        Val::Blob(b) => b.bytes().len() as c_int,
        Val::Zero(n) => *n as c_int,
        _ => v.utf16(NATIVE).map_or(0, |b| b.bytes().len() as c_int),
    };
    /// Whether the value came from a bound parameter, which only a
    /// function's arguments tell in SQLite: hipp always answers 0.
    sqlite3_value_frombind -> c_int = |_| 0;
    /// The text encoding the value is held in.
    sqlite3_value_encoding -> c_int = |v| v.enc;
    /// The subtype a function gave the value; column values have none.
    sqlite3_value_subtype -> c_uint = |v| v.subtype.into();
    /// Whether an UPDATE of a virtual table leaves the column alone:
    /// never, there being no C virtual tables.
    sqlite3_value_nochange -> c_int = |_| 0;
}

/// The pointer bound under the type name `kind`, else null.
///
/// # Safety
///
/// `v` is null or a live value; `kind` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_pointer(
    v: *mut sqlite3_value,
    kind: *const c_char,
) -> *mut c_void {
    // SAFETY: the caller's promise; the stored name is a C string that
    // outlives its binding.
    unsafe {
        match v.as_ref().and_then(|v| v.pointer.as_ref()) {
            Some(p)
                if !kind.is_null()
                    && !p.kind.is_null()
                    && core::ffi::CStr::from_ptr(kind) == core::ffi::CStr::from_ptr(p.kind) =>
            {
                p.p
            }
            _ => ptr::null_mut(),
        }
    }
}

/// A copy the caller frees with [`sqlite3_value_free`]. A pointer value
/// copies as NULL.
///
/// # Safety
///
/// `v` is null or a live value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_dup(v: *const sqlite3_value) -> *mut sqlite3_value {
    // SAFETY: the caller's promise.
    match unsafe { v.as_ref() } {
        Some(v) => Box::into_raw(Box::new(sqlite3_value::with_subtype(
            v.val.clone(),
            v.subtype,
        ))),
        None => ptr::null_mut(),
    }
}

/// # Safety
///
/// `v` is null or came from [`sqlite3_value_dup`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_free(v: *mut sqlite3_value) {
    if !v.is_null() {
        // SAFETY: the caller's promise.
        drop(unsafe { Box::from_raw(v) });
    }
}
