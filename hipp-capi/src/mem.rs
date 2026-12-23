//! `sqlite3_malloc()` and its relatives: the C library's allocator with
//! each block's size kept in front of it, for `sqlite3_msize()` and
//! `sqlite3_memory_used()`.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

unsafe extern "C" {
    fn malloc(n: usize) -> *mut c_void;
    fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

/// The size field, rounded up to the strictest alignment C asks of
/// `malloc()`.
const HEAD: usize = 16;
/// The pin's largest allocation (`SQLITE_MAX_ALLOCATION_SIZE`).
const MAX: u64 = 2_147_483_391;

pub static USED: AtomicI64 = AtomicI64::new(0);
pub static HIGH: AtomicI64 = AtomicI64::new(0);
pub static COUNT: AtomicI64 = AtomicI64::new(0);

fn grew(by: i64) {
    let now = USED.fetch_add(by, Relaxed) + by;
    HIGH.fetch_max(now, Relaxed);
}

/// Allocates `n` bytes; null for 0, for more than the limit, and when
/// memory is out.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_malloc64(n: u64) -> *mut c_void {
    if n == 0 || n > MAX {
        return ptr::null_mut();
    }
    let n = n as usize;
    // SAFETY: the block holds the header and `n` bytes more.
    unsafe {
        let p = malloc(n + HEAD);
        if p.is_null() {
            return p;
        }
        p.cast::<usize>().write(n);
        grew(n as i64);
        COUNT.fetch_add(1, Relaxed);
        p.byte_add(HEAD)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_malloc(n: c_int) -> *mut c_void {
    sqlite3_malloc64(u64::try_from(n).unwrap_or(0))
}

/// Frees a block of `sqlite3_malloc()`; null is a no-op.
///
/// # Safety
///
/// `p` is null or came from this allocator and was not freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: the header is in front of every block handed out.
    unsafe {
        let base = p.byte_sub(HEAD);
        USED.fetch_sub(base.cast::<usize>().read() as i64, Relaxed);
        COUNT.fetch_sub(1, Relaxed);
        free(base);
    }
}

/// Resizes a block; a null `p` allocates, a zero `n` frees.
///
/// # Safety
///
/// As for [`sqlite3_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc64(p: *mut c_void, n: u64) -> *mut c_void {
    if p.is_null() {
        return sqlite3_malloc64(n);
    }
    // SAFETY: as `sqlite3_free`; on failure the old block stands.
    unsafe {
        if n == 0 {
            sqlite3_free(p);
            return ptr::null_mut();
        }
        if n > MAX {
            return ptr::null_mut();
        }
        let n = n as usize;
        let base = p.byte_sub(HEAD);
        let old = base.cast::<usize>().read();
        let q = realloc(base, n + HEAD);
        if q.is_null() {
            return q;
        }
        q.cast::<usize>().write(n);
        grew(n as i64 - old as i64);
        q.byte_add(HEAD)
    }
}

/// # Safety
///
/// As for [`sqlite3_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc(p: *mut c_void, n: c_int) -> *mut c_void {
    // SAFETY: the caller's promise is the same.
    unsafe { sqlite3_realloc64(p, u64::try_from(n).unwrap_or(0)) }
}

/// The size a block was allocated with; 0 for null.
///
/// # Safety
///
/// As for [`sqlite3_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_msize(p: *mut c_void) -> u64 {
    if p.is_null() {
        return 0;
    }
    // SAFETY: the header is in front of every block handed out.
    unsafe { p.byte_sub(HEAD).cast::<usize>().read() as u64 }
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_used() -> i64 {
    USED.load(Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_highwater(reset: c_int) -> i64 {
    let high = HIGH.load(Relaxed);
    if reset != 0 {
        HIGH.store(USED.load(Relaxed), Relaxed);
    }
    high
}

/// `bytes` and a NUL in a block of `sqlite3_malloc()`, for the caller of
/// the interface to free; null when memory is out.
pub fn dup(bytes: &[u8]) -> *mut c_char {
    let p = sqlite3_malloc64(bytes.len() as u64 + 1).cast::<u8>();
    if !p.is_null() {
        // SAFETY: the block has room for the bytes and the NUL.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            p.add(bytes.len()).write(0);
        }
    }
    p.cast()
}
