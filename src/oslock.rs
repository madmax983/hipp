//! The operating system's byte-range file locks (`locking` with
//! `std`), the ones SQLite's own VFSes take, so hipp and SQLite
//! processes exclude each other on one file (ADR 0012).
//!
//! The standard library locks whole files only (`flock` on Unix),
//! which SQLite neither takes nor sees, so this module declares the
//! system calls itself: with `arena` and `storage::block_on` it is
//! the crate's only `unsafe`, and it is limited to the two `extern`
//! declarations.
//!
//! - **Linux, Android, macOS**: *open file description* locks
//!   (`F_OFD_SETLK`). They conflict with the classic `fcntl` locks
//!   SQLite takes, in this process or another. Unlike those they
//!   belong to the opened file, not to the process: two connections
//!   in one process exclude each other, and closing an unrelated
//!   handle on the same file does not drop them.
//! - **Windows**: `LockFileEx`, whose locks belong to the handle.
//! - **Elsewhere** (`SUPPORTED` is false) storage reports no locks
//!   and one connection owns the file, as without `locking`.
//!
//! Without `locking`, `wal` on Linux uses the lock query alone
//! (`elsewhere`), to see a live SQLite connection.

#[cfg(feature = "locking")]
use crate::storage::{FileLocks, LockKind};
#[cfg(feature = "locking")]
use std::fs::File;

/// This target has locks SQLite honours. (Miri has no such calls.)
#[cfg(feature = "locking")]
pub const SUPPORTED: bool = cfg!(all(
    not(miri),
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )
));

/// A second handle on an open file, through which its locks are taken
/// and released.
#[cfg(feature = "locking")]
pub struct OsLocks(pub File);

/// The locks would go by themselves only with the last handle on that
/// opening of the file, and a process being started has copies of all
/// of them until it runs its program: a closed connection stayed in the
/// others' way for that moment.
#[cfg(all(unix, feature = "locking"))]
impl Drop for OsLocks {
    fn drop(&mut self) {
        // (Length 0: to the end, however far.)
        sys::set(&self.0, 0, 0, LockKind::Unlock);
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
mod sys {
    use core::ffi::{c_int, c_short};
    use std::fs::File;
    use std::os::fd::AsRawFd;

    /// `struct flock` with 64-bit offsets (which the `F_OFD_*`
    /// commands take on 32-bit targets too).
    #[cfg(not(target_os = "macos"))]
    #[repr(C)]
    struct Flock {
        kind: c_short,
        whence: c_short,
        start: i64,
        len: i64,
        pid: c_int,
    }
    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct Flock {
        start: i64,
        len: i64,
        pid: c_int,
        kind: c_short,
        whence: c_short,
    }

    #[cfg(not(target_os = "macos"))]
    mod k {
        #[cfg(feature = "locking")]
        pub const RD: i16 = 0;
        pub const WR: i16 = 1;
        pub const UN: i16 = 2;
        pub const GETLK: i32 = 36;
        #[cfg(feature = "locking")]
        pub const SETLK: i32 = 37;
    }
    #[cfg(target_os = "macos")]
    mod k {
        pub const RD: i16 = 1;
        pub const UN: i16 = 2;
        pub const WR: i16 = 3;
        pub const SETLK: i32 = 90;
        pub const GETLK: i32 = 92;
    }

    // Both commands used here take a pointer to a live `Flock`, which
    // `call` alone passes.
    #[allow(unsafe_code)]
    unsafe extern "C" {
        safe fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    /// Run `cmd` over a range; the lock type and process it leaves, or
    /// `None` when the call failed.
    fn call(f: &File, cmd: c_int, kind: i16, start: u64, len: u64) -> Option<(i16, c_int)> {
        let mut l = Flock {
            kind,
            whence: 0,
            start: i64::try_from(start).ok()?,
            len: i64::try_from(len).ok()?,
            pid: 0,
        };
        let p: *mut Flock = &mut l;
        (fcntl(f.as_raw_fd(), cmd, p) == 0).then_some((l.kind, l.pid))
    }

    #[cfg(feature = "locking")]
    pub fn set(f: &File, start: u64, len: u64, kind: super::LockKind) -> bool {
        let kind = match kind {
            super::LockKind::Shared => k::RD,
            super::LockKind::Exclusive => k::WR,
            super::LockKind::Unlock => k::UN,
        };
        call(f, k::SETLK, kind, start, len).is_some()
    }

    /// Whether another process holds a lock, shared ones too, anywhere
    /// on the file. A failed query counts as unlocked. (Of several locks
    /// the system names one. A lock of this process's own SQLite is no
    /// answer: `false`.)
    #[cfg(all(feature = "wal", target_os = "linux", not(miri)))]
    pub fn elsewhere(f: &File) -> bool {
        let me = c_int::try_from(std::process::id()).ok();
        // (Length 0: to the end, however far.)
        call(f, k::GETLK, k::WR, 0, 0).is_some_and(|(kind, pid)| kind != k::UN && Some(pid) != me)
    }

    /// A lock elsewhere excludes a shared one here. A failed query
    /// counts as locked: the caller then leaves the file alone.
    #[cfg(feature = "locking")]
    pub fn held(f: &File, start: u64, len: u64) -> bool {
        call(f, k::GETLK, k::RD, start, len).is_none_or(|(kind, _)| kind != k::UN)
    }
}

#[cfg(windows)]
mod sys {
    use core::ffi::c_void;
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut c_void,
    }
    const FAIL_IMMEDIATELY: u32 = 1;
    const EXCLUSIVE: u32 = 2;

    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        safe fn LockFileEx(
            file: *mut c_void,
            flags: u32,
            reserved: u32,
            len_low: u32,
            len_high: u32,
            at: &mut Overlapped,
        ) -> i32;
        safe fn UnlockFileEx(
            file: *mut c_void,
            reserved: u32,
            len_low: u32,
            len_high: u32,
            at: &mut Overlapped,
        ) -> i32;
    }

    fn at(start: u64) -> Overlapped {
        Overlapped {
            internal: 0,
            internal_high: 0,
            offset: start as u32,
            offset_high: (start >> 32) as u32,
            event: core::ptr::null_mut(),
        }
    }

    pub fn set(f: &File, start: u64, len: u64, kind: super::LockKind) -> bool {
        let (h, lo, hi) = (f.as_raw_handle(), len as u32, (len >> 32) as u32);
        // Windows stacks locks where Unix converts them, so whatever
        // this handle holds over the range goes first.
        let un = UnlockFileEx(h, 0, lo, hi, &mut at(start)) != 0;
        let flags = match kind {
            super::LockKind::Unlock => return true,
            super::LockKind::Shared => FAIL_IMMEDIATELY,
            super::LockKind::Exclusive => FAIL_IMMEDIATELY | EXCLUSIVE,
        };
        if LockFileEx(h, flags, 0, lo, hi, &mut at(start)) != 0 {
            return true;
        }
        // A refused upgrade keeps the shared lock it started from (as
        // SQLite's `winLock` takes it back).
        if un && matches!(kind, super::LockKind::Exclusive) {
            let _ = LockFileEx(h, FAIL_IMMEDIATELY, 0, lo, hi, &mut at(start));
        }
        false
    }

    /// Windows has no query: try the lock and give it back, as
    /// SQLite's `winCheckReservedLock` does.
    pub fn held(f: &File, start: u64, len: u64) -> bool {
        let h = f.as_raw_handle();
        let (lo, hi) = (len as u32, (len >> 32) as u32);
        if LockFileEx(h, FAIL_IMMEDIATELY, 0, lo, hi, &mut at(start)) == 0 {
            return true;
        }
        let _ = UnlockFileEx(h, 0, lo, hi, &mut at(start));
        false
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
mod sys {
    pub fn set(_: &std::fs::File, _: u64, _: u64, _: super::LockKind) -> bool {
        false
    }
    pub fn held(_: &std::fs::File, _: u64, _: u64) -> bool {
        true
    }
}

#[cfg(all(feature = "wal", target_os = "linux", not(miri)))]
pub use sys::elsewhere;

#[cfg(feature = "locking")]
impl FileLocks for OsLocks {
    fn set(&self, start: u64, len: u64, kind: LockKind) -> bool {
        sys::set(&self.0, start, len, kind)
    }
    fn held(&self, start: u64, len: u64) -> bool {
        sys::held(&self.0, start, len)
    }
}

#[cfg(all(test, unix, not(miri), feature = "locking"))]
mod tests {
    use super::{LockKind, OsLocks, SUPPORTED};
    use crate::storage::FileLocks;
    use std::fs::File;

    /// A copy of the handle, such as a process being started has, does
    /// not keep the locks of a closed connection.
    #[test]
    fn dropped_locks_go_at_once() {
        if !SUPPORTED {
            return;
        }
        let path = std::env::temp_dir().join(std::format!("hipp-oslock-{}", std::process::id()));
        let open = || {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .expect("open")
        };
        let file = open();
        let copy = file.try_clone().expect("copy");
        let (a, b) = (OsLocks(file), OsLocks(open()));
        let far = 0x4000_0000;
        assert!(a.set(1, 1, LockKind::Shared) && a.set(far, 512, LockKind::Exclusive));
        assert!(!b.set(1, 1, LockKind::Exclusive) && !b.set(far, 1, LockKind::Shared));
        drop(a);
        assert!(b.set(1, 1, LockKind::Exclusive) && b.set(far, 512, LockKind::Exclusive));
        drop(copy);
        std::fs::remove_file(&path).expect("remove");
    }
}
