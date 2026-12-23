//! The recursive mutex behind each connection, and `sqlite3_mutex_*()`.

use core::ffi::c_int;
use core::ptr;
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::ThreadId;

use crate::abi::SQLITE_BUSY;
use crate::abi::SQLITE_OK;

/// A mutex its holder may enter again (`sqlite3_mutex`).
#[allow(non_camel_case_types)]
#[derive(Default)]
pub struct sqlite3_mutex {
    held: Mutex<(Option<ThreadId>, u32)>,
    freed: Condvar,
}

impl sqlite3_mutex {
    pub const fn new() -> Self {
        Self {
            held: Mutex::new((None, 0)),
            freed: Condvar::new(),
        }
    }

    pub fn enter(&self) {
        let me = std::thread::current().id();
        let mut h = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        while h.1 > 0 && h.0 != Some(me) {
            h = self.freed.wait(h).unwrap_or_else(PoisonError::into_inner);
        }
        *h = (Some(me), h.1 + 1);
    }

    pub fn try_enter(&self) -> bool {
        let me = std::thread::current().id();
        let mut h = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let free = h.1 == 0 || h.0 == Some(me);
        if free {
            *h = (Some(me), h.1 + 1);
        }
        free
    }

    pub fn leave(&self) {
        let mut h = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        h.1 = h.1.saturating_sub(1);
        if h.1 == 0 {
            h.0 = None;
            drop(h);
            self.freed.notify_one();
        }
    }
}

/// `SQLITE_MUTEX_STATIC_MAIN` (2) to `SQLITE_MUTEX_STATIC_VFS3` (13).
static STATIC: [sqlite3_mutex; 12] = [const { sqlite3_mutex::new() }; 12];

/// A new mutex for kinds 0 and 1, one of the static ones for 2 to 13.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_alloc(kind: c_int) -> *mut sqlite3_mutex {
    match kind {
        0 | 1 => Box::into_raw(Box::default()),
        n => usize::try_from(n - 2)
            .ok()
            .and_then(|i| STATIC.get(i))
            .map_or(ptr::null_mut(), |m| ptr::from_ref(m).cast_mut()),
    }
}

/// # Safety
///
/// `m` is null or a mutex from [`sqlite3_mutex_alloc`], not in use.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_free(m: *mut sqlite3_mutex) {
    let fixed = STATIC.as_ptr_range().contains(&m.cast_const());
    if !m.is_null() && !fixed {
        // SAFETY: a dynamic mutex came from `Box::into_raw`.
        drop(unsafe { Box::from_raw(m) });
    }
}

/// # Safety
///
/// `m` is null (a no-op) or a live mutex.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_enter(m: *mut sqlite3_mutex) {
    // SAFETY: the caller's promise.
    if let Some(m) = unsafe { m.as_ref() } {
        m.enter();
    }
}

/// # Safety
///
/// As for [`sqlite3_mutex_enter`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_try(m: *mut sqlite3_mutex) -> c_int {
    // SAFETY: the caller's promise.
    match unsafe { m.as_ref() } {
        Some(m) if !m.try_enter() => SQLITE_BUSY,
        _ => SQLITE_OK,
    }
}

/// # Safety
///
/// As for [`sqlite3_mutex_enter`], and this thread holds the mutex.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_leave(m: *mut sqlite3_mutex) {
    // SAFETY: the caller's promise.
    if let Some(m) = unsafe { m.as_ref() } {
        m.leave();
    }
}
