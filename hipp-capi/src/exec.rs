//! `sqlite3_exec()` and `sqlite3_get_table()`, over the other entry
//! points as in SQLite.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;

use crate::abi::*;
use crate::db::{Fail, sqlite3, sqlite3_errmsg, with};
use crate::stmt::{
    sqlite3_column_count, sqlite3_column_name, sqlite3_column_text, sqlite3_finalize,
    sqlite3_prepare_v2, sqlite3_step, sqlite3_stmt,
};
use crate::{guard, mem};

type Callback =
    unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

/// Runs one prepared statement, giving its rows to `f`; false when `f`
/// asks to stop.
unsafe fn run(stmt: *mut sqlite3_stmt, f: Option<Callback>, arg: *mut c_void) -> bool {
    let mut names: Vec<*mut c_char> = Vec::new();
    // SAFETY: the caller's promise.
    unsafe {
        while sqlite3_step(stmt) == SQLITE_ROW {
            let Some(f) = f else { continue };
            let n = sqlite3_column_count(stmt);
            if names.is_empty() {
                names = (0..n)
                    .map(|i| sqlite3_column_name(stmt, i).cast_mut())
                    .collect();
                names.push(ptr::null_mut());
            }
            let mut values: Vec<*mut c_char> = (0..n)
                .map(|i| sqlite3_column_text(stmt, i).cast_mut().cast())
                .collect();
            values.push(ptr::null_mut());
            if f(arg, n, values.as_mut_ptr(), names.as_mut_ptr()) != 0 {
                return false;
            }
        }
    }
    true
}

/// Runs every statement of `sql`, giving each row to `f`. `err` gets the
/// message of a failure, to free with `sqlite3_free()`.
///
/// # Safety
///
/// `db` is a live connection, `sql` null or a C string, and `err` null or
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_exec(
    db: *mut sqlite3,
    sql: *const c_char,
    f: Option<Callback>,
    arg: *mut c_void,
    err: *mut *mut c_char,
) -> c_int {
    // SAFETY: the caller's promise.
    let go = || unsafe {
        let Some(d) = sqlite3::of(db) else {
            return SQLITE_MISUSE;
        };
        let _held = d.hold();
        with(db, |d| d.set_code(SQLITE_OK));
        let mut z = if sql.is_null() { c"".as_ptr() } else { sql };
        let mut rc = SQLITE_OK;
        while rc == SQLITE_OK && z.read() != 0 {
            let mut stmt = ptr::null_mut();
            rc = sqlite3_prepare_v2(db, z, -1, &raw mut stmt, &raw mut z);
            if rc != SQLITE_OK || stmt.is_null() {
                continue;
            }
            if run(stmt, f, arg) {
                rc = sqlite3_finalize(stmt);
            } else {
                sqlite3_finalize(stmt);
                rc = with(db, |d| d.fail(Fail::code(SQLITE_ABORT)));
            }
            while z.cast::<u8>().read().is_ascii_whitespace() || z.read() == 0x0b {
                z = z.add(1);
            }
        }
        if !err.is_null() {
            err.write(if rc == SQLITE_OK {
                ptr::null_mut()
            } else {
                mem::dup(CStr::from_ptr(sqlite3_errmsg(db)).to_bytes())
            });
        }
        rc
    };
    guard(SQLITE_INTERNAL, go)
}

/// The table `sqlite3_get_table()` builds: the names, then each row.
#[derive(Default)]
struct Table {
    cells: Vec<*mut c_char>,
    rows: c_int,
    cols: c_int,
    mixed: bool,
}

unsafe fn copy(z: *mut c_char) -> *mut c_char {
    if z.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: a C string of `sqlite3_exec()`'s.
    mem::dup(unsafe { CStr::from_ptr(z) }.to_bytes())
}

unsafe extern "C" fn collect(
    arg: *mut c_void,
    n: c_int,
    values: *mut *mut c_char,
    names: *mut *mut c_char,
) -> c_int {
    // SAFETY: called by `sqlite3_exec()` with our table and `n` cells.
    unsafe {
        let t = &mut *arg.cast::<Table>();
        if t.rows == 0 {
            t.cols = n;
            t.cells
                .extend((0..n as usize).map(|i| copy(names.add(i).read())));
        } else if t.cols != n {
            t.mixed = true;
            return 1;
        }
        t.cells
            .extend((0..n as usize).map(|i| copy(values.add(i).read())));
        t.rows += 1;
    }
    0
}

/// Runs `sql` and returns its rows as one array of strings, the column
/// names first; free it with [`sqlite3_free_table`].
///
/// # Safety
///
/// `db` is a live connection, `sql` a C string, `out` writable, and the
/// others null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_table(
    db: *mut sqlite3,
    sql: *const c_char,
    out: *mut *mut *mut c_char,
    rows: *mut c_int,
    cols: *mut c_int,
    err: *mut *mut c_char,
) -> c_int {
    let set = |p: *mut c_int, v: c_int| {
        if !p.is_null() {
            // SAFETY: the caller's promise.
            unsafe { p.write(v) }
        }
    };
    // SAFETY: the caller's promise.
    unsafe {
        out.write(ptr::null_mut());
        set(rows, 0);
        set(cols, 0);
        let mut t = Table::default();
        let mut rc = sqlite3_exec(db, sql, Some(collect), (&raw mut t).cast(), err);
        // The array: its length, in front of what the caller sees.
        let n = t.cells.len() + 1;
        let array =
            mem::sqlite3_malloc64((n * size_of::<*mut c_char>()) as u64).cast::<*mut c_char>();
        if array.is_null() {
            for z in t.cells {
                mem::sqlite3_free(z.cast());
            }
            return with(db, |d| d.fail(Fail::code(SQLITE_NOMEM)));
        }
        array.write(ptr::without_provenance_mut(n));
        ptr::copy_nonoverlapping(t.cells.as_ptr(), array.add(1), t.cells.len());
        if rc != SQLITE_OK {
            sqlite3_free_table(array.add(1));
            if t.mixed {
                let m = b"sqlite3_get_table() called with two or more incompatible queries";
                if !err.is_null() {
                    mem::sqlite3_free(err.read().cast());
                    err.write(mem::dup(m));
                }
                rc = with(db, |d| d.set_code(SQLITE_ERROR));
            }
            return rc;
        }
        out.write(array.add(1));
        set(rows, t.rows);
        set(cols, t.cols);
        rc
    }
}

/// Frees what `sqlite3_get_table()` returned.
///
/// # Safety
///
/// `table` is null or came from [`sqlite3_get_table`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free_table(table: *mut *mut c_char) {
    if table.is_null() {
        return;
    }
    // SAFETY: the caller's promise: the length is in front.
    unsafe {
        let array = table.sub(1);
        for i in 1..array.read().addr() {
            mem::sqlite3_free(array.add(i).read().cast());
        }
        mem::sqlite3_free(array.cast());
    }
}
