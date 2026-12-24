//! SQLite's file-lock protocol (`locking`, ADR 0012): the levels a
//! connection climbs on the database file, the read transaction those
//! levels bracket, and the busy schedule.
//!
//! ```mermaid
//! stateDiagram-v2
//!     None --> Shared: read
//!     Shared --> Reserved: first write
//!     Reserved --> Pending: commit
//!     Shared --> Reserved: hot journal
//!     Pending --> Exclusive: last reader gone
//!     Exclusive --> None: transaction over
//!     Reserved --> None: rollback
//!     Shared --> None: read over
//! ```
//!
//! The ranges are the pin's (`os.h`), so its processes and hipp's
//! exclude each other: a reader holds a shared lock on one 510-byte
//! range, taken while it briefly shares the pending byte; a writer
//! holds the reserved byte beside the readers, then the pending byte
//! (no new readers), then the whole range (no readers at all).
//!
//! [`DbLocks`] is shared between the pager and every live statement,
//! because a statement dropped part-way must end its read without
//! awaiting anything.

use crate::storage::{FileLocks, LockKind};
use alloc::rc::Rc;
use core::cell::{Cell, RefCell};

const PENDING_BYTE: u64 = 0x4000_0000;
const RESERVED_BYTE: u64 = PENDING_BYTE + 1;
const SHARED_FIRST: u64 = PENDING_BYTE + 2;
const SHARED_SIZE: u64 = 510;

/// The `-shm` file's lock bytes (the pin's `UNIX_SHM_BASE`), and the
/// slot numbers within them.
const SHM_BASE: u64 = 120;
pub const WAL_WRITE: u8 = 0;
pub const WAL_CKPT: u8 = 1;
pub const WAL_RECOVER: u8 = 2;
/// The first of the `WAL_NREADER` read marks' slots.
pub const WAL_READ0: u8 = 3;
/// The byte every user of the `-shm` file shares while it is open.
pub const WAL_DMS: u8 = 8;

/// How much of the database file a connection has locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    /// Reading.
    Shared,
    /// Writing to its cache and journal; others may still read.
    Reserved,
    /// Waiting for the readers to finish; no new ones may start.
    Pending,
    /// Alone: the file may change.
    Exclusive,
}

/// The locks one connection holds on one database.
pub struct DbLocks {
    file: Rc<dyn FileLocks>,
    level: Cell<Level>,
    /// The `-shm` file's locks, while the database is in WAL mode with
    /// a shared wal-index.
    shm: RefCell<Option<Rc<dyn FileLocks>>>,
    /// The read mark slot held (0 to 4).
    mark: Cell<Option<u8>>,
    wal_write: Cell<bool>,
    /// A read transaction is open: what is cached is what is on file.
    reading: Cell<bool>,
    /// The statements using that read transaction.
    users: Cell<u32>,
    /// An explicit transaction is open, which keeps it once they end.
    keep: Cell<bool>,
    /// Something has been written that no commit or rollback has ended.
    dirty: Cell<bool>,
    /// `PRAGMA locking_mode = EXCLUSIVE`: file locks only climb.
    exclusive: Cell<bool>,
}

impl DbLocks {
    pub fn new(file: Rc<dyn FileLocks>) -> DbLocks {
        DbLocks {
            file,
            level: Cell::new(Level::None),
            shm: RefCell::new(None),
            mark: Cell::new(None),
            wal_write: Cell::new(false),
            reading: Cell::new(false),
            users: Cell::new(0),
            keep: Cell::new(false),
            dirty: Cell::new(false),
            exclusive: Cell::new(false),
        }
    }

    pub fn level(&self) -> Level {
        self.level.get()
    }

    /// NONE to SHARED. (Any higher level already includes it.)
    pub fn shared(&self) -> bool {
        if self.level.get() >= Level::Shared {
            return true;
        }
        if !self.file.set(PENDING_BYTE, 1, LockKind::Shared) {
            return false;
        }
        let ok = self.file.set(SHARED_FIRST, SHARED_SIZE, LockKind::Shared);
        self.file.set(PENDING_BYTE, 1, LockKind::Unlock);
        if ok {
            self.level.set(Level::Shared);
        }
        ok
    }

    /// SHARED to RESERVED.
    pub fn reserve(&self) -> bool {
        if self.level.get() >= Level::Reserved {
            return true;
        }
        let ok = self.level.get() == Level::Shared
            && self.file.set(RESERVED_BYTE, 1, LockKind::Exclusive);
        if ok {
            self.level.set(Level::Reserved);
        }
        ok
    }

    /// Any level from SHARED up to EXCLUSIVE. Refused, it stays at
    /// PENDING once it got that far, so that the readers in the way
    /// drain and no new one starts.
    pub fn exclusive(&self) -> bool {
        match self.level.get() {
            Level::None => return false,
            Level::Exclusive => return true,
            _ => {}
        }
        // (From SHARED, for a hot journal, too: a writer about to begin
        // is in the way like any other.)
        if !self.reserve() {
            return false;
        }
        if self.level.get() < Level::Pending {
            if !self.file.set(PENDING_BYTE, 1, LockKind::Exclusive) {
                return false;
            }
            self.level.set(Level::Pending);
        }
        let ok = self
            .file
            .set(SHARED_FIRST, SHARED_SIZE, LockKind::Exclusive);
        if ok {
            self.level.set(Level::Exclusive);
        }
        ok
    }

    /// Back down to SHARED or NONE.
    pub fn unlock(&self, to: Level) {
        if self.level.get() <= to {
            return;
        }
        if to == Level::Shared {
            self.file.set(SHARED_FIRST, SHARED_SIZE, LockKind::Shared);
        } else {
            self.file.set(SHARED_FIRST, SHARED_SIZE, LockKind::Unlock);
        }
        // (Each range as it was locked: Windows unlocks no other.)
        self.file.set(RESERVED_BYTE, 1, LockKind::Unlock);
        self.file.set(PENDING_BYTE, 1, LockKind::Unlock);
        self.level.set(to);
    }

    /// Another connection is writing (RESERVED or above), so a journal
    /// on disk is its own and not a crashed one's.
    pub fn writer_elsewhere(&self) -> bool {
        self.level.get() < Level::Reserved && self.file.held(RESERVED_BYTE, 1)
    }

    /// The database is in WAL mode, its wal-index shared through a
    /// `-shm` file with these locks; `None` when it left.
    pub fn set_shm(&self, l: Option<Rc<dyn FileLocks>>) {
        *self.shm.borrow_mut() = l;
        self.mark.set(None);
        self.wal_write.set(false);
    }

    /// Set `n` slots of the `-shm` file from `slot` on.
    pub fn slot(&self, slot: u8, n: u8, kind: LockKind) -> bool {
        match &*self.shm.borrow() {
            Some(l) => l.set(SHM_BASE + u64::from(slot), u64::from(n), kind),
            None => false,
        }
    }

    pub fn mark(&self) -> Option<u8> {
        self.mark.get()
    }
    pub fn set_mark(&self, m: Option<u8>) {
        self.mark.set(m);
    }
    /// Give up the read mark.
    pub fn drop_mark(&self) {
        if let Some(m) = self.mark.take() {
            self.slot(WAL_READ0 + m, 1, LockKind::Unlock);
        }
    }

    pub fn wal_write(&self) -> bool {
        self.wal_write.get()
    }
    /// Take (or give up) the log's write lock.
    pub fn set_wal_write(&self, on: bool) -> bool {
        if on == self.wal_write.get() {
            return true;
        }
        let kind = if on {
            LockKind::Exclusive
        } else {
            LockKind::Unlock
        };
        let ok = self.slot(WAL_WRITE, 1, kind);
        self.wal_write.set(on && ok);
        ok
    }

    pub fn reading(&self) -> bool {
        self.reading.get()
    }
    pub fn set_reading(&self) {
        self.reading.set(true);
    }

    /// A write transaction is open: its commit or rollback must come
    /// before the locks go.
    pub fn set_dirty(&self, on: bool) {
        self.dirty.set(on);
    }

    /// End the read (and any write) transaction: every lock goes,
    /// except the shared one a WAL-mode connection keeps while it is
    /// open (so nobody takes the file out of WAL mode under it) and
    /// what EXCLUSIVE locking keeps.
    pub fn release(&self) {
        self.reading.set(false);
        self.set_wal_write(false);
        self.drop_mark();
        if !self.exclusive.get() {
            self.unlock(if self.shm.borrow().is_some() {
                Level::Shared
            } else {
                Level::None
            });
        }
    }

    pub fn keep(&self, on: bool) {
        self.keep.set(on);
    }
    pub fn kept(&self) -> bool {
        self.keep.get()
    }
    pub fn users(&self) -> u32 {
        self.users.get()
    }

    pub fn set_exclusive(&self, on: bool) {
        self.exclusive.set(on);
    }
    pub fn is_exclusive(&self) -> bool {
        self.exclusive.get()
    }
}

/// Slots of the `-shm` file locked exclusively for a moment, given up
/// on drop (so by a future dropped part-way too).
pub struct Slots {
    locks: Rc<DbLocks>,
    slot: u8,
    n: u8,
}

impl Slots {
    pub fn lock(locks: &Rc<DbLocks>, slot: u8, n: u8) -> Option<Slots> {
        locks.slot(slot, n, LockKind::Exclusive).then(|| Slots {
            locks: Rc::clone(locks),
            slot,
            n,
        })
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        self.locks.slot(self.slot, self.n, LockKind::Unlock);
    }
}

/// One statement's use of a database's read transaction. Dropping it
/// ends the transaction if nothing else needs it, unless a write is
/// under way: that ends with its commit or rollback.
pub struct ReadUse {
    locks: Rc<DbLocks>,
    /// Ends the read even inside an explicit transaction: it began for
    /// a `prepare`, which does not count as reading.
    brief: bool,
}

impl ReadUse {
    pub fn new(locks: &Rc<DbLocks>, brief: bool) -> ReadUse {
        locks.users.set(locks.users.get().saturating_add(1));
        ReadUse {
            locks: Rc::clone(locks),
            brief,
        }
    }
}

impl Drop for ReadUse {
    fn drop(&mut self) {
        let l = &self.locks;
        l.users.set(l.users.get().saturating_sub(1));
        if l.users.get() == 0 && !l.dirty.get() && (self.brief || !l.keep.get()) {
            l.release();
        }
    }
}

/// The wait before retry `n` (from 0) under a busy timeout of
/// `timeout` ms, or `None` once it is used up: the pin's
/// `sqliteDefaultBusyCallback`.
pub fn busy_delay(n: u32, timeout: u32) -> Option<u32> {
    const DELAYS: [u32; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];
    let (mut prior, mut delay) = (0u32, 100);
    for (i, d) in DELAYS.iter().enumerate() {
        if i as u32 == n {
            delay = *d;
            break;
        }
        prior += d;
    }
    prior = prior.saturating_add(n.saturating_sub(DELAYS.len() as u32).saturating_mul(100));
    let left = timeout.checked_sub(prior).filter(|l| *l > 0)?;
    Some(delay.min(left))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MemStorage, Storage};
    use alloc::vec::Vec;

    fn conns(n: usize) -> Vec<DbLocks> {
        let m = MemStorage::new();
        (0..n)
            .map(|_| DbLocks::new(m.connect().locks().expect("locks")))
            .collect()
    }

    /// The states two connections may be in together (the pin's
    /// compatibility table).
    fn compatible(a: Level, b: Level) -> bool {
        use Level as L;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        match (lo, hi) {
            (L::None, _) => true,
            (L::Shared, h) => h != L::Exclusive,
            _ => false,
        }
    }

    /// Every state three connections can reach by any order of the
    /// protocol's moves keeps the invariant: at most one writer, and
    /// nobody beside an exclusive holder.
    #[test]
    fn every_reachable_state_excludes() {
        // A move: (connection, operation). States are reached by
        // replaying their path on fresh locks.
        let mut seen: Vec<Vec<Level>> = Vec::new();
        let mut queue: Vec<Vec<(usize, u8)>> = alloc::vec![Vec::new()];
        while let Some(path) = queue.pop() {
            let c = conns(3);
            for &(i, op) in &path {
                match op {
                    0 => _ = c[i].shared(),
                    1 => _ = c[i].reserve(),
                    2 => _ = c[i].exclusive(),
                    3 => c[i].unlock(Level::Shared),
                    _ => c[i].unlock(Level::None),
                }
            }
            let state: Vec<Level> = c.iter().map(DbLocks::level).collect();
            for i in 0..3 {
                for j in 0..i {
                    assert!(compatible(state[i], state[j]), "{path:?}: {state:?}");
                }
            }
            if seen.contains(&state) {
                continue;
            }
            seen.push(state);
            for i in 0..3 {
                for op in 0..5 {
                    let mut p = path.clone();
                    p.push((i, op));
                    queue.push(p);
                }
            }
        }
        // All (None | Shared)^3 states, plus one connection at
        // Reserved or Pending beside each of the other two at None or
        // Shared, plus one alone at Exclusive.
        assert_eq!(seen.len(), 8 + 3 * 2 * 4 + 3);
    }

    #[test]
    fn pending_keeps_new_readers_out() {
        let c = conns(3);
        assert!(c[0].shared() && c[1].shared() && c[1].reserve());
        assert!(!c[1].exclusive(), "a reader is in the way");
        assert_eq!(c[1].level(), Level::Pending);
        assert!(!c[2].shared(), "no new reader");
        assert!(c[0].writer_elsewhere());
        c[0].unlock(Level::None);
        assert!(c[1].exclusive());
        c[1].unlock(Level::None);
        assert!(c[2].shared() && !c[2].writer_elsewhere());
    }

    #[test]
    fn the_busy_schedule_is_the_pins() {
        let all = |t| -> Vec<u32> { (0..).map_while(|n| busy_delay(n, t)).collect() };
        assert_eq!(all(0), []);
        assert_eq!(all(10), [1, 2, 5, 2]);
        let long = all(1000);
        assert_eq!(long.iter().sum::<u32>(), 1000);
        assert_eq!(
            long[..13],
            [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100, 100]
        );
    }
}
