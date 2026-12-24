//! The engine's storage as the interface opens it: a file or a database
//! in memory, with read-only opening, interruption and one owner per
//! file.

use core::cell::Cell;
use core::ffi::{c_int, c_void};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};

use hipp::storage::{FileError, FileLocks, FileSidecar, MemSidecar, Sidecar, SidecarFile};
use hipp::{AttachTarget, FileStorage, MemStorage, Storage};

/// The shell's storage: a new file stays empty until something is
/// written to it.
#[path = "../../hipp-cli/src/lazy.rs"]
#[allow(dead_code)]
mod lazy;
use lazy::LazyFile;

use crate::abi::{SQLITE_OPEN_CREATE, SQLITE_OPEN_READWRITE};

/// Why storage failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Io,
    ReadOnly,
    Interrupted,
}

impl From<FileError> for Fault {
    fn from(_: FileError) -> Self {
        Self::Io
    }
}

impl From<hipp::storage::MemError> for Fault {
    fn from(_: hipp::storage::MemError) -> Self {
        Self::Io
    }
}

/// `sqlite3_progress_handler()`'s callback, its period and argument.
pub type Progress = (unsafe extern "C" fn(*mut c_void) -> c_int, u32, *mut c_void);

/// What can stop a running statement, shared by the connection and its
/// storage.
#[derive(Default)]
pub struct Stop {
    /// `sqlite3_interrupt()`, from any thread.
    pub interrupt: AtomicBool,
    /// The running statement only reads, so it can be stopped at any
    /// page read (a write is stopped between steps: its rollback reads).
    pub reading: AtomicBool,
    /// ATTACH reads `file:` names as URIs.
    pub uri: AtomicBool,
    /// Used only by the thread that holds the connection's mutex.
    pub progress: Cell<Option<Progress>>,
    ticks: Cell<u32>,
    /// The engine is running, and may be calling the application.
    pub running: Cell<bool>,
    /// The connection as it was when the engine started.
    pub seen: Cell<Seen>,
}

/// What a function the engine calls may ask of its connection, whose
/// state the engine holds then.
#[derive(Clone, Copy, Default)]
pub struct Seen {
    pub rowid: i64,
    pub changes: i64,
    pub total: i64,
    pub explicit: bool,
    pub limits: [c_int; 15],
}

/// Marks the engine as running until dropped.
pub struct Inside {
    stop: Arc<Stop>,
    before: bool,
}

impl Inside {
    pub fn new(stop: &Arc<Stop>) -> Self {
        Self {
            stop: Arc::clone(stop),
            before: stop.running.replace(true),
        }
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        self.stop.running.set(self.before);
    }
}

// SAFETY: the `Cell`s are touched only under the connection's mutex; the
// other fields are atomics.
unsafe impl Sync for Stop {}
// SAFETY: as above; the callback argument is the application's to share.
unsafe impl Send for Stop {}

impl Stop {
    /// Counts one unit of work and reports whether to stop.
    pub fn tick(&self) -> bool {
        if let Some((f, period, arg)) = self.progress.get() {
            let n = self.ticks.get() + 1;
            self.ticks.set(if n >= period { 0 } else { n });
            // SAFETY: the application gave the callback for this use.
            if n >= period && unsafe { f(arg) } != 0 {
                return true;
            }
        }
        self.interrupt.load(Relaxed)
    }
}

/// On a system whose file locks hipp does not know (ADR 0012), the files
/// open in this process: how many connections only read each, or -1 for one
/// that may write it. Without locks a writer has to be alone with its file:
/// another connection is refused as busy, as SQLite refuses one under
/// `locking_mode = EXCLUSIVE`.
static OPEN: Mutex<BTreeMap<PathBuf, i32>> = Mutex::new(BTreeMap::new());

/// This connection's claim on a file.
struct Claim(PathBuf);

impl Claim {
    fn new(path: &Path, read_only: bool) -> Option<Self> {
        let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let held = open.get(&full).copied().unwrap_or(0);
        let now = match (held, read_only) {
            (0, false) => -1,
            (n, true) if n >= 0 => n + 1,
            _ => return None,
        };
        open.insert(full.clone(), now);
        Some(Self(full))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        match open.get_mut(&self.0) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                open.remove(&self.0);
            }
        }
    }
}

enum Medium {
    File(LazyFile),
    Mem(MemStorage),
}

/// The storage of one database of a connection.
pub struct Store {
    medium: Medium,
    read_only: bool,
    stop: Arc<Stop>,
    // (Released after the file is closed: fields drop in order.)
    _claim: Option<Claim>,
}

/// Why a file could not be opened.
pub enum OpenError {
    CantOpen,
    Busy,
}

/// How a file is to be opened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mode {
    pub write: bool,
    pub create: bool,
}

/// Opens `path`; a file that cannot be written is opened for reading, as
/// SQLite does. Returns whether it is read-only.
fn open_file(path: &Path, mode: Mode) -> Result<(FileStorage, bool), OpenError> {
    let exists = match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => return Err(OpenError::CantOpen),
        Ok(_) => true,
        Err(_) => false,
    };
    if !exists && !mode.create {
        return Err(OpenError::CantOpen);
    }
    if mode.write
        && let Ok(f) = FileStorage::open(path)
    {
        return Ok((f, false));
    }
    FileStorage::open_read_only(path)
        .map(|f| (f, true))
        .map_err(|_| OpenError::CantOpen)
}

impl Store {
    pub fn file(path: &Path, mode: Mode, stop: Arc<Stop>) -> Result<Self, OpenError> {
        let (f, read_only) = open_file(path, mode)?;
        let claim = match f.locks() {
            Some(_) => None,
            None => Some(Claim::new(path, read_only).ok_or(OpenError::Busy)?),
        };
        Ok(Self {
            medium: Medium::File(LazyFile::new(f, read_only)),
            read_only,
            stop,
            _claim: claim,
        })
    }

    /// Whether `path` opens in `mode`, creating it as SQLite does; `Ok`
    /// says whether it is read-only.
    pub fn probe(path: &Path, mode: Mode) -> Result<bool, OpenError> {
        open_file(path, mode).map(|(_, ro)| ro)
    }

    pub const fn memory(mem: MemStorage, read_only: bool, stop: Arc<Stop>) -> Self {
        Self {
            medium: Medium::Mem(mem),
            read_only,
            stop,
            _claim: None,
        }
    }

    fn writable(&self) -> Result<(), Fault> {
        if self.read_only {
            Err(Fault::ReadOnly)
        } else {
            Ok(())
        }
    }
}

/// Runs the same call on whichever medium there is.
macro_rules! on {
    ($m:expr, $s:ident => $e:expr) => {
        match $m {
            Medium::File($s) => $e.map_err(Fault::from),
            Medium::Mem($s) => $e.map_err(Fault::from),
        }
    };
}

impl Storage for Store {
    type Error = Fault;
    type Sidecar = Side;

    async fn len(&self) -> Result<u64, Fault> {
        on!(&self.medium, s => s.len().await)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Fault> {
        if self.stop.reading.load(Relaxed) && self.stop.tick() {
            return Err(Fault::Interrupted);
        }
        on!(&self.medium, s => s.read_at(offset, buf).await)
    }

    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), Fault> {
        // (An empty file's first page is held in memory, `LazyFile`: a
        // read-only one takes it and is never written.)
        if self.read_only && !(offset == 0 && self.len().await? == 0) {
            return Err(Fault::ReadOnly);
        }
        on!(&mut self.medium, s => s.write_at(offset, buf).await)
    }

    async fn set_len(&mut self, len: u64) -> Result<(), Fault> {
        self.writable()?;
        on!(&mut self.medium, s => s.set_len(len).await)
    }

    async fn sync(&mut self) -> Result<(), Fault> {
        on!(&mut self.medium, s => s.sync().await)
    }

    async fn sidecar(&mut self, kind: Sidecar) -> Result<Side, Fault> {
        match &mut self.medium {
            Medium::File(s) => Ok(Side::File(s.sidecar(kind).await?)),
            Medium::Mem(s) => Ok(Side::Mem(s.sidecar(kind).await?)),
        }
    }

    fn file_name(&self) -> &[u8] {
        match &self.medium {
            Medium::File(s) => s.file_name(),
            Medium::Mem(s) => s.file_name(),
        }
    }

    fn locks(&self) -> Option<Rc<dyn FileLocks>> {
        match &self.medium {
            Medium::File(s) => s.locks(),
            // (This connection's alone.)
            Medium::Mem(_) => None,
        }
    }

    async fn busy_wait(&self, ms: u32) -> bool {
        match &self.medium {
            Medium::File(s) => s.busy_wait(ms).await,
            Medium::Mem(_) => false,
        }
    }

    fn log_beside(&self) -> bool {
        match &self.medium {
            Medium::File(s) => s.log_beside(),
            Medium::Mem(s) => s.log_beside(),
        }
    }

    fn claim_wal(&mut self) -> bool {
        match &mut self.medium {
            Medium::File(s) => s.claim_wal(),
            Medium::Mem(s) => s.claim_wal(),
        }
    }

    fn release_wal(&mut self) {
        match &mut self.medium {
            Medium::File(s) => s.release_wal(),
            Medium::Mem(s) => s.release_wal(),
        }
    }

    fn is_memory(&self) -> bool {
        match &self.medium {
            Medium::File(s) => s.is_memory(),
            Medium::Mem(s) => s.is_memory(),
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn open_attached(&self, target: AttachTarget<'_>) -> Option<Self> {
        let stop = Arc::clone(&self.stop);
        match target {
            AttachTarget::Memory => Some(Self::memory(MemStorage::memory_db(), false, stop)),
            AttachTarget::Temporary => Some(Self::memory(MemStorage::new(), false, stop)),
            AttachTarget::File(name) => {
                let uri = self.stop.uri.load(Relaxed);
                let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;
                let name = crate::uri::parse(name, flags, uri).ok()?;
                name.open(stop).ok()
            }
        }
    }

    async fn open_named(&mut self, name: &[u8]) -> Result<Option<Side>, Fault> {
        match &mut self.medium {
            Medium::File(s) => Ok(s.open_named(name).await?.map(Side::File)),
            Medium::Mem(_) => Ok(None),
        }
    }
}

/// A file name's bytes as a path; `None` when the system cannot name it.
pub fn bytes_path(name: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(name)))
    }
    #[cfg(not(unix))]
    core::str::from_utf8(name).ok().map(PathBuf::from)
}

/// A journal or log beside a [`Store`].
pub enum Side {
    File(FileSidecar),
    Mem(MemSidecar),
}

macro_rules! side {
    ($m:expr, $s:ident => $e:expr) => {
        match $m {
            Side::File($s) => $e.map_err(Fault::from),
            Side::Mem($s) => $e.map_err(Fault::from),
        }
    };
}

impl SidecarFile for Side {
    type Error = Fault;

    fn existed(&self) -> bool {
        match self {
            Self::File(s) => s.existed(),
            Self::Mem(s) => s.existed(),
        }
    }
    fn locks(&mut self) -> Option<Rc<dyn FileLocks>> {
        match self {
            Self::File(s) => s.locks(),
            Self::Mem(_) => None,
        }
    }
    async fn len(&self) -> Result<u64, Fault> {
        side!(self, s => s.len().await)
    }
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Fault> {
        side!(self, s => s.read_at(offset, buf).await)
    }
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), Fault> {
        side!(self, s => s.write_at(offset, buf).await)
    }
    async fn set_len(&mut self, len: u64) -> Result<(), Fault> {
        side!(self, s => s.set_len(len).await)
    }
    async fn sync(&mut self) -> Result<(), Fault> {
        side!(self, s => s.sync().await)
    }
    async fn delete(&mut self) -> Result<(), Fault> {
        side!(self, s => s.delete().await)
    }
}
