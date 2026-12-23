//! The library as a whole: its version, settings, memory counters and
//! small services.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::time::Duration;

use crate::abi::*;
use crate::db::OPEN_URI;
use crate::mem;
use crate::printf::set_log;

/// The version of SQLite whose interface and SQL this is.
#[unsafe(no_mangle)]
pub static sqlite3_version: [u8; 7] = *b"3.54.1\0";

const VERSION_NUMBER: c_int = 3_054_001;

/// Where temporary files go, for the application to set: hipp's follow
/// the system's setting instead.
#[unsafe(no_mangle)]
pub static mut sqlite3_temp_directory: *mut c_char = ptr::null_mut();

/// The directory of relative names on Windows; not used.
#[unsafe(no_mangle)]
pub static mut sqlite3_data_directory: *mut c_char = ptr::null_mut();

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_libversion() -> *const c_char {
    sqlite3_version.as_ptr().cast()
}

#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_libversion_number() -> c_int {
    VERSION_NUMBER
}

/// The SQLite source the behaviour follows, `sqlite_source_id()`'s text.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_sourceid() -> *const c_char {
    static ID: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    ID.get_or_init(|| [hipp::func::SOURCE_ID, b"\0"].concat())
        .as_ptr()
        .cast()
}

/// 1: connections and statements may be used from any thread.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_threadsafe() -> c_int {
    1
}

/// The options `sqlite3_compileoption_get()` lists, each with a NUL.
fn options() -> &'static [Vec<u8>] {
    static LIST: std::sync::OnceLock<Vec<Vec<u8>>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        hipp::func::compile_options()
            .map(|o| {
                // (The engine alone is single-threaded; this is not.)
                let o = if o == b"THREADSAFE=0" {
                    b"THREADSAFE=1"
                } else {
                    o
                };
                [o, b"\0"].concat()
            })
            .collect()
    })
}

/// The `n`-th option hipp is built with, by SQLite's name for it.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_compileoption_get(n: c_int) -> *const c_char {
    usize::try_from(n)
        .ok()
        .and_then(|n| options().get(n))
        .map_or(ptr::null(), |o| o.as_ptr().cast())
}

/// Whether hipp is built with an option, `SQLITE_` in front or not.
///
/// # Safety
///
/// `name` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_compileoption_used(name: *const c_char) -> c_int {
    if name.is_null() {
        return 0;
    }
    // SAFETY: the caller's promise.
    let n = unsafe { CStr::from_ptr(name) }.to_bytes();
    let n = match n.get(..7) {
        Some(p) if p.eq_ignore_ascii_case(b"SQLITE_") => &n[7..],
        _ => n,
    };
    let used = options().iter().any(|o| {
        o.get(..n.len()).is_some_and(|p| p.eq_ignore_ascii_case(n))
            && !o[n.len()].is_ascii_alphanumeric()
            && o[n.len()] != b'_'
    });
    c_int::from(used)
}

/// Set by `sqlite3_initialize()`: most settings are for before it.
static READY: AtomicBool = AtomicBool::new(false);

/// Marks the library in use; every open does it too.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_initialize() -> c_int {
    READY.store(true, Relaxed);
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_shutdown() -> c_int {
    READY.store(false, Relaxed);
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_os_init() -> c_int {
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_os_end() -> c_int {
    SQLITE_OK
}

/// The arguments of `sqlite3_config()`, from `csrc/variadic.c`.
///
/// # Safety
///
/// `p` is a log callback, or null, for `SQLITE_CONFIG_LOG`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hipp_rs_config(
    op: c_int,
    i: i64,
    p: *mut c_void,
    q: *mut c_void,
) -> c_int {
    if READY.load(Relaxed) {
        return SQLITE_MISUSE;
    }
    match op {
        // The threading modes: hipp is serialized, which serves each.
        1..=3 => SQLITE_OK,
        // SQLITE_CONFIG_MEMSTATUS: the counters cost nothing and stay on.
        9 => SQLITE_OK,
        // SQLITE_CONFIG_LOG
        16 => {
            // SAFETY: the caller's promise.
            unsafe { set_log(p, q) };
            SQLITE_OK
        }
        // SQLITE_CONFIG_URI
        17 => {
            OPEN_URI.store(i != 0, Relaxed);
            SQLITE_OK
        }
        // Allocators, page caches and the like cannot be replaced.
        _ => SQLITE_ERROR,
    }
}

/// The library's memory counters: what `sqlite3_malloc()` gave out. The
/// engine's own memory is not in them.
///
/// # Safety
///
/// `now` and `high` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_status64(
    op: c_int,
    now: *mut i64,
    high: *mut i64,
    reset: c_int,
) -> c_int {
    let (n, h) = match op {
        // SQLITE_STATUS_MEMORY_USED
        0 => {
            let n = mem::sqlite3_memory_used();
            (n, mem::sqlite3_memory_highwater(reset))
        }
        // SQLITE_STATUS_MALLOC_COUNT
        9 => {
            let n = mem::COUNT.load(Relaxed);
            (n, n)
        }
        1..=8 => (0, 0),
        _ => return SQLITE_MISUSE,
    };
    if now.is_null() || high.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the caller's promise.
    unsafe {
        now.write(n);
        high.write(h);
    }
    SQLITE_OK
}

/// # Safety
///
/// As [`sqlite3_status64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_status(
    op: c_int,
    now: *mut c_int,
    high: *mut c_int,
    reset: c_int,
) -> c_int {
    if now.is_null() || high.is_null() {
        return SQLITE_MISUSE;
    }
    let (mut n, mut h) = (0, 0);
    // SAFETY: the caller's promise.
    unsafe {
        let rc = sqlite3_status64(op, &raw mut n, &raw mut h, reset);
        if rc == SQLITE_OK {
            now.write(n as c_int);
            high.write(h as c_int);
        }
        rc
    }
}

static SOFT_LIMIT: AtomicI64 = AtomicI64::new(0);

/// Records a wish to stay under `n` bytes, and returns the one before;
/// hipp keeps no memory it could give back.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_soft_heap_limit64(n: i64) -> i64 {
    if n < 0 {
        SOFT_LIMIT.load(Relaxed)
    } else {
        SOFT_LIMIT.swap(n, Relaxed)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_soft_heap_limit(n: c_int) {
    sqlite3_soft_heap_limit64(n.max(0).into());
}

/// The hard limit, of which there is none (0); a request to set one
/// fails (-1), since hipp would not keep to it.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_hard_heap_limit64(n: i64) -> i64 {
    if n > 0 { -1 } else { 0 }
}

/// How many bytes of `n` could be given back: none.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_release_memory(_n: c_int) -> c_int {
    0
}

/// Sleeps for `ms` milliseconds and returns them.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_sleep(ms: c_int) -> c_int {
    let ms = ms.max(0);
    std::thread::sleep(Duration::from_millis(ms as u64));
    ms
}

/// Fills `out` with `n` random bytes.
///
/// # Safety
///
/// `out` has room for `n` bytes, or is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_randomness(n: c_int, out: *mut c_void) {
    let Ok(n) = usize::try_from(n) else { return };
    if n == 0 || out.is_null() {
        return;
    }
    // SAFETY: the caller's promise.
    let buf = unsafe {
        out.cast::<u8>().write_bytes(0, n);
        core::slice::from_raw_parts_mut(out.cast::<u8>(), n)
    };
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf));
    if read.is_err() {
        // The keys the standard library's hash maps get from the system.
        use std::hash::{BuildHasher, RandomState};
        for (i, c) in buf.chunks_mut(8).enumerate() {
            let h = RandomState::new().hash_one(i).to_ne_bytes();
            c.copy_from_slice(&h[..c.len()]);
        }
    }
}

/// Turning the shared cache on fails: hipp has none.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_enable_shared_cache(on: c_int) -> c_int {
    if on == 0 { SQLITE_OK } else { SQLITE_ERROR }
}

/// Obsolete, and without effect in SQLite too.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_thread_cleanup() {}

/// Obsolete, and without effect in SQLite too.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_global_recover() -> c_int {
    SQLITE_OK
}

/// Obsolete, and without effect in SQLite too.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_memory_alarm(
    _f: Option<unsafe extern "C" fn(*mut c_void, i64, c_int)>,
    _arg: *mut c_void,
    _threshold: i64,
) -> c_int {
    SQLITE_OK
}

/// SQLite's own test hooks: none.
#[unsafe(no_mangle)]
pub const extern "C" fn sqlite3_test_control(_op: c_int) -> c_int {
    SQLITE_ERROR
}

/// Never a file handle of SQLite's kind.
///
/// # Safety
///
/// None is asked: the name is not read.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn sqlite3_database_file_object(_name: *const c_char) -> *mut c_void {
    ptr::null_mut()
}
