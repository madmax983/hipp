//! Database names: `file:` URIs and the open flags they change, and the
//! `sqlite3_filename` text that carries a name with its parameters.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::sync::Arc;

use hipp::MemStorage;

use crate::abi::*;
use crate::mem;
use crate::storage::{Mode, OpenError, Stop, Store, bytes_path};

/// The VFS names SQLite registers on Unix; hipp's own file access stands
/// for each.
const VFS: [&[u8]; 4] = [b"unix", b"unix-none", b"unix-dotfile", b"unix-excl"];

pub fn known_vfs(name: &[u8]) -> bool {
    VFS.contains(&name)
}

/// The words a parameter takes and the open flags each stands for.
type Modes = &'static [(&'static [u8], c_int)];

/// A name that could not be parsed: the result code and message.
#[derive(Debug, PartialEq, Eq)]
pub struct UriError(pub c_int, pub Vec<u8>);

/// A parsed database name.
#[derive(Clone, Debug)]
pub struct Name {
    pub file: Vec<u8>,
    pub params: Vec<(Vec<u8>, Vec<u8>)>,
    pub flags: c_int,
}

fn hex(b: Option<&u8>) -> Option<u8> {
    char::from(*b?).to_digit(16).map(|d| d as u8)
}

/// Percent-decodes `s`; what follows a `%00` in it is dropped.
fn decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%'
            && let (Some(a), Some(b)) = (hex(s.get(i + 1)), hex(s.get(i + 2)))
        {
            match a << 4 | b {
                0 => break,
                c => out.push(c),
            }
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// Reads a database name, as a URI when `uri` or the flags allow it and it
/// starts with `file:` (the pin's `sqlite3ParseUri`).
pub fn parse(name: &[u8], mut flags: c_int, uri: bool) -> Result<Name, UriError> {
    let rest = match name.strip_prefix(b"file:") {
        Some(r) if uri || flags & SQLITE_OPEN_URI != 0 => r,
        _ => {
            return Ok(Name {
                file: name.to_vec(),
                params: Vec::new(),
                flags,
            });
        }
    };
    let rest = rest.split(|&c| c == b'#').next().unwrap_or(rest);
    let path = match rest.strip_prefix(b"//") {
        Some(r) => {
            let n = r.iter().position(|&c| c == b'/').unwrap_or(r.len());
            if n != 0 && &r[..n] != b"localhost" {
                let mut m = b"invalid uri authority: ".to_vec();
                m.extend_from_slice(&r[..n]);
                return Err(UriError(SQLITE_ERROR, m));
            }
            &r[n..]
        }
        None => rest,
    };
    let (path, query) = match path.iter().position(|&c| c == b'?') {
        Some(q) => (&path[..q], &path[q + 1..]),
        None => (path, &[][..]),
    };
    let mut params = Vec::new();
    for p in query.split(|&c| c == b'&') {
        let (k, v) = match p.iter().position(|&c| c == b'=') {
            Some(e) => (&p[..e], &p[e + 1..]),
            None => (p, &[][..]),
        };
        let k = decode(k);
        if !k.is_empty() {
            params.push((k, decode(v)));
        }
    }
    for (k, v) in &params {
        let (what, mask, limit, modes): (&str, c_int, c_int, Modes) = match &k[..] {
            b"vfs" if !known_vfs(v) => {
                let mut m = b"no such vfs: ".to_vec();
                m.extend_from_slice(v);
                return Err(UriError(SQLITE_ERROR, m));
            }
            b"cache" => (
                "cache",
                SQLITE_OPEN_SHAREDCACHE | SQLITE_OPEN_PRIVATECACHE,
                c_int::MAX,
                &[
                    (b"shared", SQLITE_OPEN_SHAREDCACHE),
                    (b"private", SQLITE_OPEN_PRIVATECACHE),
                ],
            ),
            b"mode" => {
                let all = SQLITE_OPEN_READONLY
                    | SQLITE_OPEN_READWRITE
                    | SQLITE_OPEN_CREATE
                    | SQLITE_OPEN_MEMORY;
                (
                    "access",
                    all,
                    all & flags,
                    &[
                        (b"ro", SQLITE_OPEN_READONLY),
                        (b"rw", SQLITE_OPEN_READWRITE),
                        (b"rwc", SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE),
                        (b"memory", SQLITE_OPEN_MEMORY),
                    ],
                )
            }
            _ => continue,
        };
        let Some(&(_, mode)) = modes.iter().find(|(z, _)| z == v) else {
            let mut m = format!("no such {what} mode: ").into_bytes();
            m.extend_from_slice(v);
            return Err(UriError(SQLITE_ERROR, m));
        };
        if mode & !SQLITE_OPEN_MEMORY > limit {
            let mut m = format!("{what} mode not allowed: ").into_bytes();
            m.extend_from_slice(v);
            return Err(UriError(3, m));
        }
        flags = flags & !mask | mode;
    }
    Ok(Name {
        file: decode(path),
        params,
        flags,
    })
}

impl Name {
    /// The database lives in memory (`:memory:` or `mode=memory`).
    pub fn memory(&self) -> bool {
        self.flags & SQLITE_OPEN_MEMORY != 0 || self.file == b":memory:"
    }

    /// The database is private to its connection and has no name.
    pub fn private(&self) -> bool {
        self.memory() || self.file.is_empty()
    }

    pub const fn mode(&self) -> Mode {
        Mode {
            write: self.flags & SQLITE_OPEN_READWRITE != 0,
            create: self.flags & SQLITE_OPEN_CREATE != 0,
        }
    }

    /// Opens the storage the name stands for.
    pub fn open(&self, stop: Arc<Stop>) -> Result<Store, OpenError> {
        if self.memory() {
            Ok(Store::memory(MemStorage::memory_db(), false, stop))
        } else if self.file.is_empty() {
            // (SQLite spills a temporary database to a file: here it
            // stays in memory.)
            Ok(Store::memory(MemStorage::new(), false, stop))
        } else {
            let path = bytes_path(&self.file).ok_or(OpenError::CantOpen)?;
            Store::file(&path, self.mode(), stop)
        }
    }
}

/// The bytes of a `sqlite3_filename`: four NULs, the name, each parameter
/// and value, an empty string, the journal's and the log's names, each
/// ending in a NUL. The filename pointer is to byte 4.
pub fn filename(name: &[u8], params: &[(Vec<u8>, Vec<u8>)], journal: &[u8], wal: &[u8]) -> Vec<u8> {
    let mut out = vec![0; 4];
    let mut put = |b: &[u8]| {
        out.extend_from_slice(b);
        out.push(0);
    };
    put(name);
    for (k, v) in params {
        put(k);
        put(v);
    }
    put(b"");
    put(journal);
    put(wal);
    put(b"");
    put(b"");
    out
}

/// The filename of the database at `path`, its journal and log beside it.
pub fn database_filename(path: &[u8], params: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let beside = |suffix: &[u8]| {
        if path.is_empty() {
            Vec::new()
        } else {
            [path, suffix].concat()
        }
    };
    filename(path, params, &beside(b"-journal"), &beside(b"-wal"))
}

/// The start of the database name a filename pointer belongs to.
unsafe fn database_name(mut z: *const c_char) -> *const c_char {
    // SAFETY: every filename has four NULs in front of its name.
    unsafe {
        while (1..=4).any(|k| z.sub(k).read() != 0) {
            z = z.sub(1);
        }
    }
    z
}

/// The string after the one at `z`.
unsafe fn next(z: *const c_char) -> *const c_char {
    // SAFETY: the callers stop at the empty string that ends the list.
    unsafe { z.add(CStr::from_ptr(z).count_bytes() + 1) }
}

/// The value of the URI parameter `param`, null when it is not there.
///
/// # Safety
///
/// `z` is null or a `sqlite3_filename`; `param` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_parameter(
    z: *const c_char,
    param: *const c_char,
) -> *const c_char {
    if z.is_null() || param.is_null() {
        return ptr::null();
    }
    // SAFETY: the caller's promise.
    unsafe {
        let mut k = next(database_name(z));
        while k.read() != 0 {
            let v = next(k);
            if CStr::from_ptr(k) == CStr::from_ptr(param) {
                return v;
            }
            k = next(v);
        }
    }
    ptr::null()
}

/// The name of the `n`-th URI parameter.
///
/// # Safety
///
/// `z` is null or a `sqlite3_filename`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_key(z: *const c_char, n: c_int) -> *const c_char {
    if z.is_null() || n < 0 {
        return ptr::null();
    }
    // SAFETY: the caller's promise.
    unsafe {
        let mut k = next(database_name(z));
        for _ in 0..n {
            if k.read() == 0 {
                break;
            }
            k = next(next(k));
        }
        if k.read() == 0 { ptr::null() } else { k }
    }
}

/// SQLite's reading of a yes/no word.
pub fn boolean(w: &[u8], default: bool) -> bool {
    if w.first().is_some_and(u8::is_ascii_digit) {
        return hipp::func::int64_value(&hipp::OwnedValue::from_value(hipp::Value::Text(w)))
            as c_int
            != 0;
    }
    match w.to_ascii_lowercase().as_slice() {
        b"on" | b"yes" | b"true" => true,
        b"no" | b"off" | b"false" => false,
        _ => default,
    }
}

/// # Safety
///
/// As for [`sqlite3_uri_parameter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_boolean(
    z: *const c_char,
    param: *const c_char,
    default: c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    let v = unsafe { sqlite3_uri_parameter(z, param) };
    c_int::from(if v.is_null() {
        default != 0
    } else {
        // SAFETY: a parameter's value is a C string.
        boolean(unsafe { CStr::from_ptr(v) }.to_bytes(), default != 0)
    })
}

/// # Safety
///
/// As for [`sqlite3_uri_parameter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_int64(
    z: *const c_char,
    param: *const c_char,
    default: i64,
) -> i64 {
    // SAFETY: the caller's promise.
    let v = unsafe { sqlite3_uri_parameter(z, param) };
    if v.is_null() {
        return default;
    }
    // SAFETY: a parameter's value is a C string.
    let t = unsafe { CStr::from_ptr(v) }.to_bytes();
    match hipp::record::text_to_number(t) {
        Some(hipp::OwnedValue::Integer(i)) => i,
        _ => default,
    }
}

/// # Safety
///
/// `z` is null or a `sqlite3_filename`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_database(z: *const c_char) -> *const c_char {
    if z.is_null() {
        return z;
    }
    // SAFETY: the caller's promise.
    unsafe { database_name(z) }
}

/// # Safety
///
/// `z` is null or a `sqlite3_filename`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_journal(z: *const c_char) -> *const c_char {
    if z.is_null() {
        return z;
    }
    // SAFETY: the caller's promise.
    unsafe {
        let mut k = next(database_name(z));
        while k.read() != 0 {
            k = next(next(k));
        }
        k.add(1)
    }
}

/// # Safety
///
/// `z` is null or a `sqlite3_filename`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_filename_wal(z: *const c_char) -> *const c_char {
    if z.is_null() {
        return z;
    }
    // SAFETY: the caller's promise.
    unsafe { next(sqlite3_filename_journal(z)) }
}

/// Builds a filename from its parts, to free with
/// [`sqlite3_free_filename`].
///
/// # Safety
///
/// The names are C strings; `params` holds `2 * n` of them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_filename(
    database: *const c_char,
    journal: *const c_char,
    wal: *const c_char,
    n: c_int,
    params: *const *const c_char,
) -> *const c_char {
    // SAFETY: the caller's promise.
    unsafe {
        let s = |z: *const c_char| CStr::from_ptr(z).to_bytes();
        let pairs: Vec<_> = (0..usize::try_from(n).unwrap_or(0))
            .map(|i| {
                (
                    s(params.add(2 * i).read()).to_vec(),
                    s(params.add(2 * i + 1).read()).to_vec(),
                )
            })
            .collect();
        let bytes = filename(s(database), &pairs, s(journal), s(wal));
        let p = mem::sqlite3_malloc64(bytes.len() as u64).cast::<u8>();
        if p.is_null() {
            return ptr::null();
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        p.add(4).cast()
    }
}

/// # Safety
///
/// `z` is null or from [`sqlite3_create_filename`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free_filename(z: *const c_char) {
    if !z.is_null() {
        // SAFETY: the block starts four bytes before the name.
        unsafe { mem::sqlite3_free(database_name(z).sub(4).cast_mut().cast::<c_void>()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RWC: c_int = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;

    #[test]
    fn a_plain_name_is_kept_as_it_is() {
        let n = parse(b"file:x?mode=ro", RWC, false).unwrap();
        assert_eq!(n.file, b"file:x?mode=ro");
        assert!(n.params.is_empty());
    }

    #[test]
    fn a_uri_gives_the_path_and_parameters() {
        let n = parse(b"file:///a%20b.db?mode=ro&x=%41&&y#z", RWC, true).unwrap();
        assert_eq!(n.file, b"/a b.db");
        assert_eq!(n.flags, SQLITE_OPEN_READONLY);
        let p: Vec<_> = n.params.iter().map(|(k, v)| (&k[..], &v[..])).collect();
        assert_eq!(p, [(&b"mode"[..], &b"ro"[..]), (b"x", b"A"), (b"y", b"")]);
    }

    #[test]
    fn a_bad_uri_is_refused_with_sqlites_message() {
        let e = |z: &[u8], f| parse(z, f, true).unwrap_err();
        assert_eq!(e(b"file://host/x", RWC).1, b"invalid uri authority: host");
        assert_eq!(e(b"file:x?vfs=zip", RWC).1, b"no such vfs: zip");
        assert_eq!(e(b"file:x?mode=z", RWC).1, b"no such access mode: z");
        assert_eq!(
            e(b"file:x?mode=rwc", SQLITE_OPEN_READONLY),
            UriError(3, b"access mode not allowed: rwc".to_vec())
        );
    }
}
