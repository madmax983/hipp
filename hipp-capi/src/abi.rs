//! The constants of `sqlite3.h` the interface uses, by their C names.

use core::ffi::c_int;

macro_rules! ints {
    ($($name:ident = $v:expr;)*) => { $(pub const $name: c_int = $v;)* };
}

ints! {
    SQLITE_OK = 0;
    SQLITE_ERROR = 1;
    SQLITE_INTERNAL = 2;
    SQLITE_ABORT = 4;
    SQLITE_BUSY = 5;
    SQLITE_LOCKED = 6;
    SQLITE_NOMEM = 7;
    SQLITE_READONLY = 8;
    SQLITE_INTERRUPT = 9;
    SQLITE_IOERR = 10;
    SQLITE_NOTFOUND = 12;
    SQLITE_CANTOPEN = 14;
    SQLITE_EMPTY = 16;
    SQLITE_TOOBIG = 18;
    SQLITE_MISUSE = 21;
    SQLITE_RANGE = 25;
    SQLITE_ERROR_MISSING_COLLSEQ = 257;
    SQLITE_ROW = 100;
    SQLITE_DONE = 101;

    SQLITE_INTEGER = 1;
    SQLITE_FLOAT = 2;
    SQLITE_TEXT = 3;
    SQLITE_BLOB = 4;
    SQLITE_NULL = 5;

    SQLITE_UTF8 = 1;
    SQLITE_UTF16LE = 2;
    SQLITE_UTF16BE = 3;
    SQLITE_UTF16 = 4;
    SQLITE_UTF16_ALIGNED = 8;
    SQLITE_UTF8_ZT = 16;

    SQLITE_COPY = 0;
    SQLITE_FINISH = 2;

    SQLITE_OPEN_READONLY = 0x1;
    SQLITE_OPEN_READWRITE = 0x2;
    SQLITE_OPEN_CREATE = 0x4;
    SQLITE_OPEN_URI = 0x40;
    SQLITE_OPEN_MEMORY = 0x80;
    SQLITE_OPEN_SHAREDCACHE = 0x2_0000;
    SQLITE_OPEN_PRIVATECACHE = 0x4_0000;
    SQLITE_OPEN_NOFOLLOW = 0x100_0000;
    SQLITE_OPEN_EXRESCODE = 0x200_0000;

    SQLITE_LIMIT_LENGTH = 0;
    SQLITE_LIMIT_SQL_LENGTH = 1;
    SQLITE_LIMIT_VARIABLE_NUMBER = 9;

    SQLITE_TXN_NONE = 0;
    SQLITE_TXN_READ = 1;
    SQLITE_TXN_WRITE = 2;
}

pub const SQLITE_TRACE_STMT: u32 = 1;
pub const SQLITE_TRACE_PROFILE: u32 = 2;
pub const SQLITE_TRACE_ROW: u32 = 4;
pub const SQLITE_TRACE_CLOSE: u32 = 8;

/// `sqlite3_errstr()`: the text of a result code, the pin's
/// `sqlite3ErrStr`.
pub const fn errstr(rc: c_int) -> &'static core::ffi::CStr {
    match rc {
        516 => return c"abort due to ROLLBACK",
        SQLITE_ROW => return c"another row available",
        SQLITE_DONE => return c"no more rows available",
        _ => {}
    }
    match rc & 0xff {
        0 => c"not an error",
        1 => c"SQL logic error",
        3 => c"access permission denied",
        4 => c"query aborted",
        5 => c"database is locked",
        6 => c"database table is locked",
        7 => c"out of memory",
        8 => c"attempt to write a readonly database",
        9 => c"interrupted",
        10 => c"disk I/O error",
        11 => c"database disk image is malformed",
        12 => c"unknown operation",
        13 => c"database or disk is full",
        14 => c"unable to open database file",
        15 => c"locking protocol",
        17 => c"database schema has changed",
        18 => c"string or blob too big",
        19 => c"constraint failed",
        20 => c"datatype mismatch",
        21 => c"bad parameter or other API misuse",
        23 => c"authorization denied",
        25 => c"column index out of range",
        26 => c"file is not a database",
        27 => c"notification message",
        28 => c"warning message",
        _ => c"unknown error",
    }
}
