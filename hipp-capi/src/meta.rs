//! What a connection tells about its tables and files: column
//! metadata, checkpoints, file controls and memory counters.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;

use crate::abi::*;
use crate::db::{Db, Fail, quoted, sqlite3, with};
use crate::text::{Kind, token};
use crate::value::Val;
use crate::{guard, mem};

/// `sqlite3_table_column_metadata()`'s answer.
struct Meta {
    decl: Option<Vec<u8>>,
    collation: Vec<u8>,
    not_null: bool,
    primary: bool,
    autoincrement: bool,
}

/// A name or string without its quotes.
pub fn unquote(t: &[u8]) -> Vec<u8> {
    let close = match t.first() {
        Some(b'[') => b']',
        Some(&q @ (b'"' | b'\'' | b'`')) => q,
        _ => return t.to_vec(),
    };
    let inner = t[1..].strip_suffix(&[close]).unwrap_or(&t[1..]);
    let mut out = Vec::with_capacity(inner.len());
    let mut doubled = false;
    for &c in inner {
        doubled = c == close && close != b']' && !doubled;
        if !doubled {
            out.push(c);
        }
    }
    out
}

/// The COLLATE of column `n` in a CREATE TABLE's text.
fn collation(sql: &[u8], n: usize) -> Option<Vec<u8>> {
    let (mut i, mut depth, mut col, mut after) = (0, 0, 0, false);
    let mut found = None;
    while i < sql.len() {
        let (k, end) = token(sql, i);
        let t = &sql[i..end];
        i = end;
        match k {
            Kind::Space => continue,
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            _ if t == b"," && depth == 1 => col += 1,
            _ if depth == 1 && col == n => {
                if after {
                    found = Some(unquote(t));
                }
                after = k == Kind::Word && t.eq_ignore_ascii_case(b"collate");
            }
            _ => {}
        }
        if col > n || (depth == 0 && k == Kind::Close) {
            break;
        }
    }
    found
}

fn has_word(sql: &[u8], word: &[u8]) -> bool {
    let mut i = 0;
    while i < sql.len() {
        let (k, end) = token(sql, i);
        if k == Kind::Word && sql[i..end].eq_ignore_ascii_case(word) {
            return true;
        }
        i = end;
    }
    false
}

fn bytes(v: Option<&Val>) -> &[u8] {
    match v {
        Some(Val::Text(b) | Val::Blob(b)) => b.bytes(),
        _ => b"",
    }
}

const fn int(v: Option<&Val>) -> i64 {
    match v {
        Some(Val::Int(i)) => *i,
        _ => 0,
    }
}

impl Db {
    /// What `column` of `table` is; `None` when there is no such table
    /// or column.
    fn column_meta(
        &mut self,
        schema: Option<&[u8]>,
        table: &[u8],
        column: Option<&[u8]>,
    ) -> Result<Option<Meta>, Fail> {
        self.engine()?;
        // (Without a schema's name TEMP is searched first.)
        let mut names = self.databases();
        names.swap(0, 1);
        if let Some(s) = schema {
            names.retain(|n| n.eq_ignore_ascii_case(s));
            if names.is_empty() && s.eq_ignore_ascii_case(b"main") {
                names.push(b"main".to_vec());
            }
        }
        for db in names {
            let db = quoted(&db);
            let list = self.query(&format!("PRAGMA {db}.table_list({})", quoted(table)))?;
            let Some(row) = list.first() else { continue };
            // (schema, name, type, ncol, wr, strict)
            if bytes(row.get(2)) == b"view" {
                return Ok(None);
            }
            let without_rowid = int(row.get(4)) != 0;
            let cols = self.query(&format!("PRAGMA {db}.table_xinfo({})", quoted(table)))?;
            let lit = String::from_utf8_lossy(table).replace('\'', "''");
            let sql = self.query(&format!(
                "SELECT sql FROM {db}.sqlite_master WHERE type = 'table' \
                 AND name = '{lit}' COLLATE nocase"
            ))?;
            let sql = bytes(sql.first().and_then(|r| r.first())).to_vec();
            // The column that is the rowid.
            let mut keys = cols.iter().filter(|c| int(c.get(5)) > 0);
            let ipk = match (keys.next(), keys.next()) {
                (Some(k), None)
                    if !without_rowid && bytes(k.get(2)).eq_ignore_ascii_case(b"integer") =>
                {
                    Some(int(k.first()))
                }
                _ => None,
            };
            let rowid = Meta {
                decl: Some(b"INTEGER".to_vec()),
                collation: b"BINARY".to_vec(),
                not_null: false,
                primary: true,
                autoincrement: false,
            };
            let Some(column) = column else {
                return Ok(Some(rowid));
            };
            let is = |c: &&Vec<Val>| bytes(c.get(1)).eq_ignore_ascii_case(column);
            let found = match cols.iter().find(is) {
                Some(c) => c,
                None => {
                    let alias = [&b"rowid"[..], b"oid", b"_rowid_"]
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(column));
                    if !alias || without_rowid {
                        return Ok(None);
                    }
                    match cols.iter().find(|c| Some(int(c.first())) == ipk) {
                        Some(c) => c,
                        None => return Ok(Some(rowid)),
                    }
                }
            };
            let cid = int(found.first());
            let decl = bytes(found.get(2));
            return Ok(Some(Meta {
                decl: (!decl.is_empty()).then(|| decl.to_vec()),
                collation: usize::try_from(cid)
                    .ok()
                    .and_then(|n| collation(&sql, n))
                    .unwrap_or_else(|| b"BINARY".to_vec()),
                not_null: int(found.get(3)) != 0,
                primary: int(found.get(5)) > 0,
                autoincrement: Some(cid) == ipk && has_word(&sql, b"autoincrement"),
            }));
        }
        Ok(None)
    }
}

unsafe fn text<'a>(z: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: the callers' promise.
    (!z.is_null()).then(|| unsafe { CStr::from_ptr(z) }.to_bytes())
}

/// The declared type, collation and keys of a table's column.
///
/// # Safety
///
/// `db` is a live connection, the names are null or C strings, and the
/// rest are null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_table_column_metadata(
    db: *mut sqlite3,
    schema: *const c_char,
    table: *const c_char,
    column: *const c_char,
    decl: *mut *const c_char,
    collation: *mut *const c_char,
    not_null: *mut c_int,
    primary: *mut c_int,
    autoincrement: *mut c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    let run = |d: &mut Db| unsafe {
        let (schema, table, column) = (text(schema), text(table), text(column));
        let Some(table) = table else {
            return SQLITE_MISUSE;
        };
        let r = d.column_meta(schema, table, column);
        let m = r.as_ref().ok().and_then(Option::as_ref);
        if !decl.is_null() {
            let t = m.and_then(|m| m.decl.clone());
            decl.write(t.map_or(ptr::null(), |t| d.keep(t)));
        }
        if !collation.is_null() {
            collation.write(m.map_or(ptr::null(), |m| d.keep(m.collation.clone())));
        }
        let set = |p: *mut c_int, f: fn(&Meta) -> bool| {
            if !p.is_null() {
                p.write(c_int::from(m.is_some_and(f)));
            }
        };
        set(not_null, |m| m.not_null);
        set(primary, |m| m.primary);
        set(autoincrement, |m| m.autoincrement);
        d.done(match r {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Fail::new(
                SQLITE_ERROR,
                // (A null column prints as nothing, `%s` of null.)
                [
                    b"no such table column: ",
                    table,
                    b".",
                    column.unwrap_or(b""),
                ]
                .concat(),
            )),
            Err(f) => Err(f),
        })
    };
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe { with(db, run) })
}

/// Copies the log into the database file. The counts are -1 for a
/// database that is not in WAL mode.
///
/// # Safety
///
/// `db` is a live connection, `schema` null or a C string, and the rest
/// null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint_v2(
    db: *mut sqlite3,
    schema: *const c_char,
    mode: c_int,
    log: *mut c_int,
    done: *mut c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    let set = |p: *mut c_int, v: i64| unsafe {
        if !p.is_null() {
            p.write(v as c_int);
        }
    };
    set(log, -1);
    set(done, -1);
    let word = match mode {
        -1 => "noop",
        0 => "passive",
        1 => "full",
        2 => "restart",
        3 => "truncate",
        _ => return SQLITE_MISUSE,
    };
    // SAFETY: the caller's promise.
    let run = |d: &mut Db| unsafe {
        let name = text(schema).filter(|s| !s.is_empty());
        let which = match name {
            None => String::new(),
            Some(n) => match d.index_of(schema) {
                Some(i) => format!("{}.", quoted(&d.databases()[i])),
                None => {
                    let m = [b"unknown database: ", n].concat();
                    return d.fail(Fail::new(SQLITE_ERROR, m));
                }
            },
        };
        let r = d.query(&format!("PRAGMA {which}wal_checkpoint({word})"));
        d.done(r.and_then(|rows| {
            let row = rows.first();
            let at = |i| int(row.and_then(|r| r.get(i)));
            if row.is_some() {
                set(log, at(1));
                set(done, at(2));
            }
            if at(0) != 0 {
                return Err(Fail::code(SQLITE_BUSY));
            }
            Ok(())
        }))
    };
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe { with(db, run) })
}

/// # Safety
///
/// `db` is a live connection and `schema` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint(db: *mut sqlite3, schema: *const c_char) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { sqlite3_wal_checkpoint_v2(db, schema, 0, ptr::null_mut(), ptr::null_mut()) }
}

/// Checkpoints when the log reaches `pages` pages; 0 or less, never.
///
/// # Safety
///
/// `db` is a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_autocheckpoint(db: *mut sqlite3, pages: c_int) -> c_int {
    let sql = format!("PRAGMA wal_autocheckpoint = {}", pages.max(0));
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe {
        with(db, |d| match d.query(&sql) {
            Ok(_) => SQLITE_OK,
            Err(f) => d.fail(f),
        })
    })
}

/// Asks a database's file something. hipp answers
/// `SQLITE_FCNTL_DATA_VERSION` and `SQLITE_FCNTL_VFSNAME`; the rest are
/// not found, as a VFS without them says.
///
/// # Safety
///
/// `db` is a live connection, `schema` null or a C string, and `arg` what
/// the operation asks for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_file_control(
    db: *mut sqlite3,
    schema: *const c_char,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: the caller's promise.
    let run = |d: &mut Db| unsafe {
        let Some(i) = d.index_of(schema) else {
            return SQLITE_ERROR;
        };
        match op {
            // SQLITE_FCNTL_VFSNAME
            12 => {
                arg.cast::<*mut c_char>().write(mem::dup(b"unix"));
                SQLITE_OK
            }
            // SQLITE_FCNTL_DATA_VERSION
            35 => {
                let name = quoted(&d.databases()[i]);
                match d.query_int(&format!("PRAGMA {name}.data_version")) {
                    Ok(v) => {
                        arg.cast::<u32>().write(v as u32);
                        SQLITE_OK
                    }
                    Err(f) => d.fail(f),
                }
            }
            _ => SQLITE_NOTFOUND,
        }
    };
    // SAFETY: the caller's promise.
    guard(SQLITE_INTERNAL, || unsafe { with(db, run) })
}

/// A connection's memory and cache counters: hipp keeps none of them, so
/// each reads 0.
///
/// # Safety
///
/// `db` is a live connection; `now` and `high` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_status64(
    db: *mut sqlite3,
    op: c_int,
    now: *mut i64,
    high: *mut i64,
    _reset: c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    unsafe {
        with(db, |_| {
            now.write(0);
            high.write(0);
            // (SQLITE_DBSTATUS_MAX)
            c_int::from(!(0..=13).contains(&op))
        })
    }
}

/// # Safety
///
/// As [`sqlite3_db_status64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_status(
    db: *mut sqlite3,
    op: c_int,
    now: *mut c_int,
    high: *mut c_int,
    reset: c_int,
) -> c_int {
    let (mut n, mut h) = (0, 0);
    // SAFETY: the caller's promise.
    unsafe {
        let rc = sqlite3_db_status64(db, op, &raw mut n, &raw mut h, reset);
        now.write(n as c_int);
        high.write(h as c_int);
        rc
    }
}

/// Asks for the open transaction's changed pages to be written early.
/// hipp writes them at the commit, so this does nothing.
///
/// # Safety
///
/// `db` is a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_cacheflush(db: *mut sqlite3) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { with(db, |_| SQLITE_OK) }
}

/// The system's error number for the last failure: not kept.
///
/// # Safety
///
/// `db` is null or a live connection.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn sqlite3_system_errno(_db: *mut sqlite3) -> c_int {
    0
}

#[cfg(test)]
mod tests {
    use super::{collation, unquote};

    #[test]
    fn a_column_s_collation_is_found_in_its_table_s_text() {
        let sql = b"CREATE TABLE \"a(b\"(x, y TEXT DEFAULT ('a,b') COLLATE \"no\"\"case\", \
            z CHECK (z COLLATE rtrim > 1))";
        assert_eq!(collation(sql, 0), None);
        assert_eq!(collation(sql, 1), Some(b"no\"case".to_vec()));
        assert_eq!(collation(sql, 2), None);
        assert_eq!(collation(sql, 9), None);
    }

    #[test]
    fn quotes_come_off_names() {
        assert_eq!(unquote(b"[a]"), b"a");
        assert_eq!(unquote(b"`a``b`"), b"a`b");
        assert_eq!(unquote(b"plain"), b"plain");
    }
}
