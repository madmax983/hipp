//! The shell's storage (v0.17, #65): a file (`lazy::LazyFile`) or a
//! database in memory. One type for both, so that a database in memory
//! can `ATTACH` a file and the other way round, as in the pin's shell,
//! and a name in `ATTACH` is read as a URI like the one `.open` takes.

use std::rc::Rc;

use hipp::storage::{
    FileError, FileLocks, FileSidecar, MemError, MemSidecar, Sidecar, SidecarFile,
};
use hipp::{AttachTarget, FileStorage, MemStorage, Storage};

use crate::db::{Options, open_file, uri};
use crate::lazy::LazyFile;

pub enum Store {
    /// A file, written only once something is.
    File(LazyFile),
    /// One in memory, and whether it was opened `--readonly`.
    Mem(MemStorage, bool),
}

impl Store {
    /// `LazyFile::commit_empty`, for a file.
    pub fn commit_empty(&self) {
        if let Store::File(s) = self {
            s.commit_empty();
        }
    }
}

pub enum Side {
    File(FileSidecar),
    Mem(MemSidecar),
}

fn lost(_: MemError) -> FileError {
    FileError
}

/// The same call on whichever kind it is, with the file's error type.
macro_rules! each {
    ($t:ident, $me:expr, $s:ident => $e:expr) => {
        match $me {
            $t::File($s) => $e,
            $t::Mem($s, ..) => $e.map_err(lost),
        }
    };
}

impl SidecarFile for Side {
    type Error = FileError;

    fn existed(&self) -> bool {
        match self {
            Side::File(s) => s.existed(),
            Side::Mem(s) => s.existed(),
        }
    }

    async fn len(&self) -> Result<u64, FileError> {
        each!(Side, self, s => s.len().await)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), FileError> {
        each!(Side, self, s => s.read_at(offset, buf).await)
    }

    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), FileError> {
        each!(Side, self, s => s.write_at(offset, buf).await)
    }

    async fn set_len(&mut self, len: u64) -> Result<(), FileError> {
        each!(Side, self, s => s.set_len(len).await)
    }

    async fn sync(&mut self) -> Result<(), FileError> {
        each!(Side, self, s => s.sync().await)
    }

    async fn delete(&mut self) -> Result<(), FileError> {
        each!(Side, self, s => s.delete().await)
    }

    fn locks(&mut self) -> Option<Rc<dyn FileLocks>> {
        match self {
            Side::File(s) => s.locks(),
            Side::Mem(s) => s.locks(),
        }
    }
}

impl Storage for Store {
    type Error = FileError;
    type Sidecar = Side;

    async fn len(&self) -> Result<u64, FileError> {
        each!(Store, self, s => s.len().await)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), FileError> {
        each!(Store, self, s => s.read_at(offset, buf).await)
    }

    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), FileError> {
        each!(Store, self, s => s.write_at(offset, buf).await)
    }

    async fn set_len(&mut self, len: u64) -> Result<(), FileError> {
        each!(Store, self, s => s.set_len(len).await)
    }

    async fn sync(&mut self) -> Result<(), FileError> {
        each!(Store, self, s => s.sync().await)
    }

    async fn sidecar(&mut self, kind: Sidecar) -> Result<Side, FileError> {
        Ok(match self {
            Store::File(s) => Side::File(s.sidecar(kind).await?),
            Store::Mem(s, _) => Side::Mem(s.sidecar(kind).await.map_err(lost)?),
        })
    }

    fn file_name(&self) -> &[u8] {
        match self {
            Store::File(s) => s.file_name(),
            Store::Mem(s, _) => s.file_name(),
        }
    }

    fn locks(&self) -> Option<Rc<dyn FileLocks>> {
        match self {
            Store::File(s) => s.locks(),
            Store::Mem(s, _) => s.locks(),
        }
    }

    async fn busy_wait(&self, ms: u32) -> bool {
        match self {
            Store::File(s) => s.busy_wait(ms).await,
            Store::Mem(s, _) => s.busy_wait(ms).await,
        }
    }

    fn log_beside(&self) -> bool {
        match self {
            Store::File(s) => s.log_beside(),
            Store::Mem(s, _) => s.log_beside(),
        }
    }

    fn claim_wal(&mut self) -> bool {
        match self {
            Store::File(s) => s.claim_wal(),
            Store::Mem(s, _) => s.claim_wal(),
        }
    }

    fn release_wal(&mut self) {
        match self {
            Store::File(s) => s.release_wal(),
            Store::Mem(s, _) => s.release_wal(),
        }
    }

    fn read_only(&self) -> bool {
        match self {
            Store::File(s) => s.read_only(),
            Store::Mem(_, read_only) => *read_only,
        }
    }

    fn is_memory(&self) -> bool {
        match self {
            Store::File(s) => s.is_memory(),
            Store::Mem(s, _) => s.is_memory(),
        }
    }

    fn open_attached(&self, target: AttachTarget<'_>) -> Option<Store> {
        match target {
            AttachTarget::Memory => Some(Store::Mem(MemStorage::memory_db(), self.read_only())),
            AttachTarget::Temporary => FileStorage::anonymous(false)
                .ok()
                .map(|f| Store::File(LazyFile::new(f, self.read_only()))),
            AttachTarget::File(name) => {
                // (A name that is not UTF-8 is a plain file name.)
                let Ok(name) = std::str::from_utf8(name) else {
                    return match self {
                        Store::File(s) => s.open_attached(target).map(Store::File),
                        Store::Mem(..) => None,
                    };
                };
                let how = Options {
                    read_only: self.read_only(),
                    ..Options::default()
                };
                open_file(&uri(name).ok()?, how).ok()
            }
        }
    }

    async fn open_named(&mut self, name: &[u8]) -> Result<Option<Side>, FileError> {
        Ok(match self {
            Store::File(s) => s.open_named(name).await?.map(Side::File),
            Store::Mem(..) => None,
        })
    }
}
