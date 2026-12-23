//! What hipp's engine does not have yet, answered with an error: user
//! functions and collations, virtual tables in C, online backup,
//! incremental blob I/O, extensions, authorizers and VFSes.
//!
//! A `sqlite3_context` only ever reaches a function the application
//! registered. None can be, so the calls that take one do nothing: they
//! are here for programs to link.

use core::ffi::{c_char, c_double, c_int, c_uchar, c_uint, c_void};
use core::ptr;

use crate::abi::*;
use crate::db::{Fail, sqlite3, with};
use crate::mem;
use crate::value::sqlite3_value;

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;
type Any = *mut c_void;

/// Fails with a message that names what is missing.
unsafe fn refuse(db: *mut sqlite3, what: &str) -> c_int {
    let f = Fail::new(SQLITE_ERROR, format!("hipp does not support {what}"));
    // SAFETY: the callers' promise.
    unsafe { with(db, |d| d.fail(f)) }
}

/// Runs the destructor of data that was not taken.
unsafe fn destroy(del: Destructor, data: Any) {
    if let Some(f) = del {
        // SAFETY: the application gave the destructor for this data.
        unsafe { f(data) }
    }
}

macro_rules! entry {
    ($($(#[$m:meta])* $name:ident($($a:ident: $t:ty),*) $(-> $r:ty)? = $e:expr;)*) => {$(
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
    // ---- Functions.

    /// Registers an SQL function: refused.
    sqlite3_create_function(
        db: *mut sqlite3, _name: *const c_char, _n: c_int, _enc: c_int, _arg: Any,
        _f: Any, _step: Any, _last: Any
    ) -> c_int = refuse(db, "application-defined functions");
    sqlite3_create_function16(
        db: *mut sqlite3, _name: *const c_void, _n: c_int, _enc: c_int, _arg: Any,
        _f: Any, _step: Any, _last: Any
    ) -> c_int = refuse(db, "application-defined functions");
    /// (The destructor runs when the call fails, as documented.)
    sqlite3_create_function_v2(
        db: *mut sqlite3, _name: *const c_char, _n: c_int, _enc: c_int, arg: Any,
        _f: Any, _step: Any, _last: Any, del: Destructor
    ) -> c_int = {
        destroy(del, arg);
        refuse(db, "application-defined functions")
    };
    sqlite3_create_window_function(
        db: *mut sqlite3, _name: *const c_char, _n: c_int, _enc: c_int, arg: Any,
        _step: Any, _last: Any, _value: Any, _inverse: Any, del: Destructor
    ) -> c_int = {
        destroy(del, arg);
        refuse(db, "application-defined functions")
    };
    sqlite3_overload_function(db: *mut sqlite3, _name: *const c_char, _n: c_int) -> c_int =
        refuse(db, "application-defined functions");

    /// Memory for an aggregate's state.
    sqlite3_aggregate_context(_ctx: Any, _n: c_int) -> Any = ptr::null_mut();
    sqlite3_aggregate_count(_ctx: Any) -> c_int = 0;
    sqlite3_context_db_handle(_ctx: Any) -> *mut sqlite3 = ptr::null_mut();
    sqlite3_user_data(_ctx: Any) -> Any = ptr::null_mut();
    sqlite3_get_auxdata(_ctx: Any, _n: c_int) -> Any = ptr::null_mut();
    sqlite3_set_auxdata(_ctx: Any, _n: c_int, data: Any, del: Destructor) = destroy(del, data);
    /// Sets a function's result.
    sqlite3_result_blob(_ctx: Any, _z: *const c_void, _n: c_int, _del: Destructor) = ();
    sqlite3_result_blob64(_ctx: Any, _z: *const c_void, _n: u64, _del: Destructor) = ();
    sqlite3_result_double(_ctx: Any, _r: c_double) = ();
    sqlite3_result_error(_ctx: Any, _z: *const c_char, _n: c_int) = ();
    sqlite3_result_error16(_ctx: Any, _z: *const c_void, _n: c_int) = ();
    sqlite3_result_error_code(_ctx: Any, _rc: c_int) = ();
    sqlite3_result_error_nomem(_ctx: Any) = ();
    sqlite3_result_error_toobig(_ctx: Any) = ();
    sqlite3_result_int(_ctx: Any, _v: c_int) = ();
    sqlite3_result_int64(_ctx: Any, _v: i64) = ();
    sqlite3_result_null(_ctx: Any) = ();
    sqlite3_result_pointer(_ctx: Any, _p: Any, _kind: *const c_char, _del: Destructor) = ();
    sqlite3_result_str(_ctx: Any, _s: *mut crate::printf::sqlite3_str, _mode: c_int) = ();
    sqlite3_result_subtype(_ctx: Any, _t: c_uint) = ();
    sqlite3_result_text(_ctx: Any, _z: *const c_char, _n: c_int, _del: Destructor) = ();
    sqlite3_result_text16(_ctx: Any, _z: *const c_void, _n: c_int, _del: Destructor) = ();
    sqlite3_result_text16le(_ctx: Any, _z: *const c_void, _n: c_int, _del: Destructor) = ();
    sqlite3_result_text16be(_ctx: Any, _z: *const c_void, _n: c_int, _del: Destructor) = ();
    sqlite3_result_text64(
        _ctx: Any, _z: *const c_char, _n: u64, _del: Destructor, _enc: c_uchar
    ) = ();
    sqlite3_result_value(_ctx: Any, _v: *mut sqlite3_value) = ();
    sqlite3_result_zeroblob(_ctx: Any, _n: c_int) = ();
    sqlite3_result_zeroblob64(_ctx: Any, _n: u64) -> c_int = SQLITE_MISUSE;

    // ---- Collations.

    /// Registers a collation: refused. (No destructor call: the caller
    /// keeps the data when this fails.)
    sqlite3_create_collation(
        db: *mut sqlite3, _name: *const c_char, _enc: c_int, _arg: Any, _f: Any
    ) -> c_int = refuse(db, "application-defined collations");
    sqlite3_create_collation16(
        db: *mut sqlite3, _name: *const c_void, _enc: c_int, _arg: Any, _f: Any
    ) -> c_int = refuse(db, "application-defined collations");
    sqlite3_create_collation_v2(
        db: *mut sqlite3, _name: *const c_char, _enc: c_int, _arg: Any, _f: Any,
        _del: Destructor
    ) -> c_int = refuse(db, "application-defined collations");
    sqlite3_collation_needed(db: *mut sqlite3, _arg: Any, f: Any) -> c_int =
        unset_or(db, f, "application-defined collations");
    sqlite3_collation_needed16(db: *mut sqlite3, _arg: Any, f: Any) -> c_int =
        unset_or(db, f, "application-defined collations");

    // ---- Virtual tables.

    /// Registers a virtual table module: refused.
    sqlite3_create_module(
        db: *mut sqlite3, _name: *const c_char, _m: *const c_void, _arg: Any
    ) -> c_int = refuse(db, "virtual table modules written in C");
    sqlite3_create_module_v2(
        db: *mut sqlite3, _name: *const c_char, _m: *const c_void, arg: Any, del: Destructor
    ) -> c_int = {
        destroy(del, arg);
        refuse(db, "virtual table modules written in C")
    };
    sqlite3_drop_modules(db: *mut sqlite3, _keep: *mut *const c_char) -> c_int =
        refuse(db, "removing virtual table modules");
    sqlite3_declare_vtab(db: *mut sqlite3, _sql: *const c_char) -> c_int =
        with(db, |d| d.fail(Fail::code(SQLITE_MISUSE)));
    sqlite3_vtab_config(db: *mut sqlite3, _op: c_int) -> c_int =
        with(db, |d| d.fail(Fail::code(SQLITE_MISUSE)));
    sqlite3_vtab_on_conflict(_db: *mut sqlite3) -> c_int = SQLITE_MISUSE;
    sqlite3_vtab_nochange(_ctx: Any) -> c_int = 0;
    sqlite3_vtab_collation(_info: Any, _i: c_int) -> *const c_char = ptr::null();
    sqlite3_vtab_distinct(_info: Any) -> c_int = 0;
    sqlite3_vtab_in(_info: Any, _i: c_int, _all: c_int) -> c_int = 0;
    sqlite3_vtab_in_first(_v: *mut sqlite3_value, _out: *mut *mut sqlite3_value) -> c_int =
        SQLITE_MISUSE;
    sqlite3_vtab_in_next(_v: *mut sqlite3_value, _out: *mut *mut sqlite3_value) -> c_int =
        SQLITE_MISUSE;
    sqlite3_vtab_rhs_value(_info: Any, _i: c_int, _out: *mut *mut sqlite3_value) -> c_int =
        SQLITE_MISUSE;
    sqlite3_rtree_geometry_callback(
        db: *mut sqlite3, _name: *const c_char, _f: Any, _arg: Any
    ) -> c_int = refuse(db, "R*Tree callbacks");
    sqlite3_rtree_query_callback(
        db: *mut sqlite3, _name: *const c_char, _f: Any, arg: Any, del: Destructor
    ) -> c_int = {
        destroy(del, arg);
        refuse(db, "R*Tree callbacks")
    };

    // ---- Backup.

    /// Starts an online backup: null, with the error on `to`.
    sqlite3_backup_init(
        to: *mut sqlite3, _to_name: *const c_char, _from: *mut sqlite3,
        _from_name: *const c_char
    ) -> Any = {
        refuse(to, "online backup (VACUUM INTO copies a database)");
        ptr::null_mut()
    };
    sqlite3_backup_step(_b: Any, _pages: c_int) -> c_int = SQLITE_MISUSE;
    sqlite3_backup_finish(b: Any) -> c_int = misuse_unless_null(b);
    sqlite3_backup_remaining(_b: Any) -> c_int = 0;
    sqlite3_backup_pagecount(_b: Any) -> c_int = 0;

    // ---- Incremental blob I/O.

    /// Opens a blob for reading in parts: refused.
    sqlite3_blob_open(
        db: *mut sqlite3, _schema: *const c_char, _table: *const c_char,
        _column: *const c_char, _rowid: i64, _write: c_int, out: *mut Any
    ) -> c_int = {
        if out.is_null() {
            return SQLITE_MISUSE;
        }
        out.write(ptr::null_mut());
        refuse(db, "incremental blob I/O")
    };
    sqlite3_blob_reopen(_b: Any, _rowid: i64) -> c_int = SQLITE_MISUSE;
    sqlite3_blob_close(b: Any) -> c_int = misuse_unless_null(b);
    sqlite3_blob_bytes(_b: Any) -> c_int = 0;
    sqlite3_blob_read(_b: Any, _z: Any, _n: c_int, _at: c_int) -> c_int = SQLITE_MISUSE;
    sqlite3_blob_write(_b: Any, _z: *const c_void, _n: c_int, _at: c_int) -> c_int =
        SQLITE_MISUSE;

    // ---- Extensions, authorizers, VFSes.

    /// Loads an extension: not authorized, as in SQLite until
    /// `sqlite3_enable_load_extension()` allows it, which here fails.
    sqlite3_load_extension(
        db: *mut sqlite3, _file: *const c_char, _proc: *const c_char, err: *mut *mut c_char
    ) -> c_int = {
        if !err.is_null() {
            err.write(mem::dup(b"not authorized"));
        }
        with(db, |d| d.fail(Fail::new(SQLITE_ERROR, "not authorized")))
    };
    sqlite3_enable_load_extension(db: *mut sqlite3, on: c_int) -> c_int = if on == 0 {
        with(db, |_| SQLITE_OK)
    } else {
        refuse(db, "loadable extensions")
    };
    sqlite3_auto_extension(_f: Any) -> c_int = SQLITE_ERROR;
    sqlite3_cancel_auto_extension(_f: Any) -> c_int = 0;
    sqlite3_reset_auto_extension() = ();
    /// Sets the function asked to allow each action: refused, since a
    /// statement it would deny would run. Null, for none, is accepted.
    sqlite3_set_authorizer(db: *mut sqlite3, f: Any, _arg: Any) -> c_int =
        unset_or(db, f, "authorizers");
    /// Sets how many pages an auto-vacuum frees: only null, for all.
    sqlite3_autovacuum_pages(db: *mut sqlite3, f: Any, arg: Any, del: Destructor) -> c_int = {
        destroy(del, arg);
        unset_or(db, f, "sqlite3_autovacuum_pages()")
    };
    /// Finds a VFS object: null, since hipp's files are not behind one.
    sqlite3_vfs_find(_name: *const c_char) -> Any = ptr::null_mut();
    sqlite3_vfs_register(_vfs: Any, _default: c_int) -> c_int = SQLITE_ERROR;
    sqlite3_vfs_unregister(_vfs: Any) -> c_int = SQLITE_OK;
}

/// Accepts a null callback, the setting hipp always has.
unsafe fn unset_or(db: *mut sqlite3, f: Any, what: &str) -> c_int {
    // SAFETY: the callers' promise.
    unsafe {
        if f.is_null() {
            with(db, |d| d.set_code(SQLITE_OK))
        } else {
            refuse(db, what)
        }
    }
}

fn misuse_unless_null(p: Any) -> c_int {
    if p.is_null() {
        SQLITE_OK
    } else {
        SQLITE_MISUSE
    }
}
