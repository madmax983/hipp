//! A database file shared with other connections (`locking`, ADR
//! 0010): the pager under SQLite's lock protocol.
//!
//! Every statement brackets its use of the file. [`Pager::enter`]
//! starts a read transaction (and takes the write lock for a
//! statement that writes): the file is locked, a crashed writer's
//! journal rolled back, and the cache dropped if another connection
//! has committed since. [`Pager::settle`] gives the locks up once no
//! transaction needs them. On storage without `Storage::locks` all of
//! this is a no-op and one connection owns the file, as before.

use super::{
    Checkpoint, CommitStage, DbHeader, Error, Frame, Pager, Result, Sidecar, SidecarFile, Storage,
    initial_page1, parse_db_header, put_be_u32,
};
use crate::arena::{AVec, Arena};
use crate::lock::{DbLocks, Level, ReadUse, Slots, WAL_CKPT, WAL_READ0, WAL_WRITE, busy_delay};
use crate::wal::Wal;
use crate::wal::shm::{Begin, Mark, Shm};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// What a statement is about to do (`Pager::enter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    Read,
    Write,
    /// `BEGIN EXCLUSIVE`, `VACUUM`: in rollback mode, no readers
    /// beside it either.
    Exclusive,
}

/// A boxed future of a type of its own: a caller's future holds a
/// pointer, and its layout ends there.
pub type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

#[inline(never)]
pub fn boxed<'x, T>(f: impl core::future::Future<Output = T> + 'x) -> Boxed<'x, T> {
    Box::pin(f)
}

/// What to do about another connection's lock.
#[derive(Clone, Default)]
pub struct Busy {
    /// Keep trying for this many milliseconds.
    pub timeout: u32,
    /// Or ask, with the number of tries so far, whether to try again
    /// (`Connection::set_busy_handler`).
    pub handler: Option<Rc<dyn Fn(u32) -> bool>>,
}

/// The pager's side of the protocol.
#[derive(Default)]
pub struct Share {
    lk: Option<Rc<DbLocks>>,
    /// Page 1's bytes 24 to 39 as last seen: every commit in rollback
    /// mode changes them.
    vers: [u8; 16],
    /// `header` and the cache came from the file.
    loaded: bool,
    /// EXCLUSIVE locking kept the lock since the cache was last found
    /// good, so it still is.
    sure: bool,
    /// The file is empty: page 1 exists in memory until a commit.
    pub(super) virgin: bool,
    /// ... but this transaction has already spilled page 1 into it.
    page1_out: bool,
    /// An automatic checkpoint waits for the locks to go.
    pub(super) ckpt_due: bool,
    pub busy: Busy,
}

fn vers_of(h: &DbHeader) -> [u8; 16] {
    let mut v = [0u8; 16];
    put_be_u32(&mut v, 0, h.change_counter);
    put_be_u32(&mut v, 4, h.page_count);
    put_be_u32(&mut v, 8, h.freelist_trunk);
    put_be_u32(&mut v, 12, h.freelist_count);
    v
}

impl<S: Storage> Pager<S> {
    /// `Pager::open` on storage with locks: nothing is written to an
    /// empty file. A file that is locked right now opens all the same,
    /// as on the pin: the first statement meets the lock.
    pub(super) async fn open_shared(
        storage: S,
        locks: Rc<dyn crate::storage::FileLocks>,
        cache_cap: usize,
        new_page_size: u32,
        nonce_seed: u64,
        txn_arena: Arena,
    ) -> Result<(Pager<S>, bool), S::Error> {
        let img = initial_page1(new_page_size);
        let header = parse_db_header::<S::Error>(&img, img.len() as u64)?;
        let mut p = assemble!(
            storage, header, 0, false, None, None, cache_cap, nonce_seed, txn_arena, true
        );
        p.share.lk = Some(Rc::new(DbLocks::new(locks)));
        p.share.virgin = true;
        match boxed(p.enter(Access::Read)).await {
            Ok(()) | Err(Error::DatabaseBusy) => {}
            Err(e) => return Err(e),
        }
        p.quit(false);
        let new = p.share.virgin;
        Ok((p, new))
    }

    /// The file is shared through locks.
    pub fn shared(&self) -> bool {
        self.share.lk.is_some()
    }

    /// The header and cache came from the file (false: it was locked
    /// at the open, and not read since).
    pub fn loaded(&self) -> bool {
        self.share.loaded || self.share.lk.is_none()
    }

    /// A read transaction is open (always, without locks).
    pub fn reading(&self) -> bool {
        self.share.lk.as_ref().is_none_or(|l| l.reading())
    }

    /// The file is empty: page 1 is only in memory.
    pub fn is_empty_file(&self) -> bool {
        self.share.virgin
    }

    /// Hold the read transaction `enter` opened for as long as the
    /// guard lives (`lock::ReadUse`).
    pub fn hold(&self, brief: bool) -> Option<ReadUse> {
        self.share.lk.as_ref().map(|l| ReadUse::new(l, brief))
    }

    /// Whether an explicit transaction is open, which keeps the locks
    /// between statements.
    pub fn keep(&self, on: bool) {
        if let Some(l) = &self.share.lk {
            l.keep(on);
        }
    }

    /// The write transaction's state, for guards dropped without the
    /// pager.
    pub(super) fn note_stage(&self) {
        if let Some(l) = &self.share.lk {
            l.set_dirty(self.stage != CommitStage::Idle);
        }
    }

    /// Give the locks up unless a statement or transaction uses them.
    fn quit(&self, brief: bool) {
        if let Some(l) = &self.share.lk
            && l.users() == 0
            && self.stage == CommitStage::Idle
            && (brief || !l.kept())
        {
            l.release();
        }
    }

    /// A statement ended: release what no transaction needs, then run
    /// the automatic checkpoint its commit asked for.
    pub async fn settle(&mut self) {
        self.quit(false);
        self.close_journal();
        if self.share.ckpt_due && self.stage == CommitStage::Idle && !self.reading() {
            self.share.ckpt_due = false;
            let _ = self.checkpoint_shared(Some(Checkpoint::Passive)).await;
        }
    }

    /// Wait before try `n + 1` for a lock another connection has.
    /// `false`: give up.
    async fn wait(&self, n: u32) -> bool {
        if let Some(h) = &self.share.busy.handler {
            return h(n);
        }
        match busy_delay(n, self.share.busy.timeout) {
            Some(ms) => self.storage.busy_wait(ms).await,
            None => false,
        }
    }

    /// Open a read transaction and take `want`'s lock, waiting as the
    /// busy settings say, unless a read transaction was open already:
    /// then waiting could be for a connection that waits for this one,
    /// so it fails at once (`sqlite3BtreeBeginTrans`).
    pub async fn enter(&mut self, want: Access) -> Result<(), S::Error> {
        let Some(lk) = self.share.lk.clone() else {
            return Ok(());
        };
        // (A read-only file is only read: BEGIN IMMEDIATE begins a read
        // transaction, and a write is refused for itself.)
        let want = if self.storage.read_only() {
            Access::Read
        } else {
            want
        };
        let fresh = !lk.reading();
        let mut n = 0;
        loop {
            let r = match self.try_read(&lk).await {
                Ok(()) if want > Access::Read => self.try_write(&lk, want).await,
                r => r,
            };
            match r {
                Err(e) if fresh => {
                    lk.release();
                    if !matches!(e, Error::DatabaseBusy | Error::BusySnapshot)
                        || !self.wait(n).await
                    {
                        return Err(e);
                    }
                }
                r => return r,
            }
            n += 1;
        }
    }

    async fn try_read(&mut self, lk: &Rc<DbLocks>) -> Result<(), S::Error> {
        if lk.reading() {
            return Ok(());
        }
        if self.wal.is_none() {
            // Locks kept by EXCLUSIVE locking: nobody else has been
            // here.
            if self.share.sure && lk.is_exclusive() && lk.level() >= Level::Shared {
                lk.set_reading();
                return Ok(());
            }
            if !lk.shared() {
                return Err(Error::DatabaseBusy);
            }
            self.recover_hot(lk).await?;
            self.refresh().await?;
        }
        if let Some(w) = self.wal.as_mut().filter(|w| w.is_shared()) {
            // (A checkpoint abandoned part-way may have left it.)
            w.set_ckpt(false, false);
            self.begin_wal_read().await?;
        }
        self.share.sure = lk.is_exclusive();
        lk.set_reading();
        Ok(())
    }

    /// Whether the file looks as this connection last saw it: a hint,
    /// from one unlocked read, that spares `prepare` the locks. A
    /// statement that runs checks under them.
    pub async fn unchanged(&self) -> bool {
        if !self.share.loaded {
            return false;
        }
        if let Some(w) = &self.wal {
            return !w.is_shared() || w.unchanged().await;
        }
        if self.share.virgin {
            return self.storage.len().await.is_ok_and(|n| n == 0);
        }
        let mut v = [0u8; 16];
        self.storage.read_at(24, &mut v).await.is_ok() && v == self.share.vers
    }

    /// Take the write lock inside a read transaction. The cache may be
    /// written to from here on.
    async fn try_write(&mut self, lk: &Rc<DbLocks>, want: Access) -> Result<(), S::Error> {
        if let Some(w) = self.wal.as_mut() {
            if w.is_shared() && ((lk.is_exclusive() && !lk.exclusive()) || !w.begin_write().await?)
            {
                return Err(Error::DatabaseBusy);
            }
        } else {
            if !lk.reserve() || (want == Access::Exclusive && !lk.exclusive()) {
                return Err(Error::DatabaseBusy);
            }
        }
        // The journal file seen when the read began may have been
        // another writer's, deleted since.
        if self.stage == CommitStage::Idle {
            self.open_journal().await?;
        }
        Ok(())
    }

    /// `begin_write`'s lock, for a write no `enter` announced.
    pub(super) async fn lock_write(&mut self) -> Result<(), S::Error> {
        let Some(lk) = self.share.lk.clone() else {
            return Ok(());
        };
        let held = lk.reading()
            && if self.wal.is_some() {
                lk.wal_write() || !self.wal.as_ref().is_some_and(Wal::is_shared)
            } else {
                lk.level() >= Level::Reserved
            };
        if held && self.sidecar.is_some() {
            return Ok(());
        }
        self.enter(Access::Write).await
    }

    /// Close the journal file while this connection does not write:
    /// Windows may keep the name of a file another connection deletes
    /// until its last handle goes, and a journal still there after its
    /// commit would undo that commit.
    fn close_journal(&mut self) {
        if self.stage == CommitStage::Idle
            && self.share.lk.as_ref().is_some_and(|l| !l.is_exclusive())
        {
            self.sidecar = None;
        }
    }

    async fn open_journal(&mut self) -> Result<(), S::Error> {
        let sc = self
            .storage
            .sidecar(Sidecar::RollbackJournal)
            .await
            .map_err(Error::Storage)?;
        self.sidecar = Some(sc);
        Ok(())
    }

    /// Before the database file changes: no readers, in rollback mode.
    /// Waits for them as the busy settings say. Refused, the
    /// transaction stays as it was and new readers are kept out, so a
    /// retry gets there.
    pub async fn lock_commit(&mut self) -> Result<(), S::Error> {
        let Some(lk) = self.share.lk.clone() else {
            return Ok(());
        };
        if self.wal.is_some() || lk.level() < Level::Reserved {
            return Ok(());
        }
        let mut n = 0;
        while !lk.exclusive() {
            if !self.wait(n).await {
                return Err(Error::DatabaseBusy);
            }
            n += 1;
        }
        Ok(())
    }

    /// `lock_commit`, once: whether a page may be spilled to the file.
    pub(super) fn may_spill(&self) -> bool {
        self.wal.is_some() || self.share.lk.as_ref().is_none_or(|l| l.exclusive())
    }

    /// One more cache frame, for a page that cannot be spilled yet
    /// (given back when the transaction ends).
    pub(super) fn grow_pool(&mut self) -> Result<usize, S::Error> {
        let n = self.header.page_size as usize;
        let mut data = Vec::new();
        if data.try_reserve_exact(n).is_err() || self.frames.try_reserve(1).is_err() {
            return Err(Error::CacheExhausted);
        }
        data.resize(n, 0);
        self.frames.push(Frame {
            #[cfg(any(feature = "write", feature = "indexes"))]
            skip: false,
            page: 0,
            data,
            dirty: false,
            clock_ref: true,
        });
        Ok(self.frames.len() - 1)
    }

    /// The write transaction is over: committed (the file now holds
    /// `header`) or rolled back. Only the read lock stays.
    pub(super) fn write_over(&mut self, committed: bool) {
        self.note_stage();
        let Some(lk) = self.share.lk.clone() else {
            return;
        };
        self.frames.truncate(self.cache_cap);
        self.share.page1_out = false;
        if committed {
            self.share.vers = vers_of(&self.header);
            self.share.virgin = false;
            self.share.loaded = true;
        }
        self.close_journal();
        lk.set_wal_write(false);
        if !lk.is_exclusive() {
            lk.unlock(Level::Shared);
        }
    }

    /// Roll back a journal its writer left behind (`hasHotJournal`,
    /// `sqlite3PagerSharedLock`), with a shared lock held.
    async fn recover_hot(&mut self, lk: &Rc<DbLocks>) -> Result<(), S::Error> {
        let r = self.recover_journal(lk).await;
        self.close_journal();
        r
    }

    async fn recover_journal(&mut self, lk: &Rc<DbLocks>) -> Result<(), S::Error> {
        self.open_journal().await?;
        let there = self.sidecar.as_ref().is_some_and(SidecarFile::existed);
        if !there || lk.writer_elsewhere() {
            return Ok(());
        }
        let err = Error::Storage;
        if self.storage.len().await.map_err(err)? == 0 {
            // Of a database deleted since.
            if lk.reserve() {
                if let Some(sc) = self.sidecar.as_mut() {
                    sc.delete().await.map_err(err)?;
                }
                lk.unlock(Level::Shared);
            }
            return Ok(());
        }
        let Some(sc) = self.sidecar.as_mut() else {
            return Ok(());
        };
        let mut first = [0u8; 1];
        if sc.len().await.map_err(err)? > 0 {
            // (Its writer may have emptied it since: then it is over.)
            if let Err(e) = sc.read_at(0, &mut first).await
                && sc.len().await.is_ok_and(|n| n > 0)
            {
                return Err(err(e));
            }
        }
        if first[0] == 0 {
            return Ok(());
        }
        if self.storage.read_only() {
            // (The pin's SQLITE_READONLY_ROLLBACK.)
            return Err(Error::Schema {
                kind: crate::error::SchemaKind::ReadOnlyDatabase,
            });
        }
        if !lk.exclusive() {
            return Err(Error::DatabaseBusy);
        }
        // Another connection may have rolled it back meanwhile.
        self.open_journal().await?;
        if let Some(sc) = self.sidecar.as_mut()
            && sc.existed()
        {
            let n = sc.len().await.map_err(err)?;
            if n > 0 {
                super::roll_back_hot(&mut self.storage, sc, n).await?;
            }
        }
        self.share.loaded = false;
        if !lk.is_exclusive() {
            lk.unlock(Level::Shared);
        }
        Ok(())
    }

    /// With a shared lock held in rollback mode: drop the cache if the
    /// file changed since it was filled, and open the log if the
    /// database is in WAL mode.
    async fn refresh(&mut self) -> Result<(), S::Error> {
        let err = Error::Storage;
        let len = self.storage.len().await.map_err(err)?;
        let mut log = self.storage.sidecar(Sidecar::Wal).await.map_err(err)?;
        if len == 0 {
            if log.existed() {
                log.delete().await.map_err(err)?;
            }
            if !self.share.virgin {
                let img = initial_page1(self.header.page_size);
                let h = parse_db_header::<S::Error>(&img, img.len() as u64)?;
                self.adopt(h, &img)?;
                self.share.virgin = true;
                self.created = true;
            }
            self.share.loaded = true;
            return Ok(());
        }
        let mut probe = [0u8; 100];
        if len < 100 {
            return Err(Error::TruncatedHeader);
        }
        self.storage.read_at(0, &mut probe).await.map_err(err)?;
        // (An empty log is none, as the pin's `unixAccess` has it.)
        if probe[18] == 2 || probe[19] == 2 || (log.existed() && log.len().await.map_err(err)? > 0)
        {
            let ps = parse_db_header::<S::Error>(&probe, len)?.page_size;
            return self.open_shared_log(log, ps).await;
        }
        if self.share.loaded && !self.share.virgin && probe[24..40] == self.share.vers {
            return Ok(());
        }
        let h = parse_db_header::<S::Error>(&probe, len)?;
        if u64::from(h.page_count) > len.div_ceil(u64::from(h.page_size)) {
            return Err(Error::CorruptPage { page: 1.into() });
        }
        self.adopt(h, &probe)
    }

    /// Open the log of a WAL-mode database: shared, or this
    /// connection's own under EXCLUSIVE locking (as the pin's heap
    /// wal-index: the file is locked for good and no `-shm` is made).
    async fn open_shared_log(&mut self, mut log: S::Sidecar, ps: u32) -> Result<(), S::Error> {
        let Some(lk) = self.share.lk.clone() else {
            return Ok(());
        };
        if lk.is_exclusive() {
            if !lk.exclusive() {
                return Err(Error::DatabaseBusy);
            }
            let w = Wal::recover(log, ps).await?;
            let r = self.adopt_log(w).await;
            if r.is_err() {
                self.wal = None;
            }
            return r;
        }
        let file = self
            .storage
            .sidecar(Sidecar::Shm)
            .await
            .map_err(Error::Storage)?;
        let Some(shm) = Shm::open(file, lk).await? else {
            return Err(Error::DatabaseBusy);
        };
        // The log exists from here on (a write of nothing creates it):
        // another connection may be the one to fill it.
        log.write_at(0, &[]).await.map_err(Error::Storage)?;
        self.wal = Some(Wal::shared(log, ps, shm));
        self.share.loaded = false;
        Ok(())
    }

    /// Start a read transaction on the shared log, and drop the cache
    /// if the log moved since the last one.
    async fn begin_wal_read(&mut self) -> Result<(), S::Error> {
        let mut n = 0u32;
        let changed = loop {
            let Some(w) = self.wal.as_mut() else {
                return Ok(());
            };
            match w.try_begin_read(false).await? {
                Begin::Open(c) => break c,
                Begin::Busy => return Err(Error::DatabaseBusy),
                Begin::Retry => {}
            }
            // Another connection is mid-way through something short
            // (`walTryBeginRead`'s schedule, in whole milliseconds).
            n += 1;
            if n > 100 {
                return Err(Error::DatabaseBusy);
            }
            if n > 5 {
                self.storage.busy_wait((n / 10).max(1)).await;
            }
        };
        if !changed && self.share.loaded {
            return Ok(());
        }
        self.share.loaded = false;
        let Some(w) = self.wal.take() else {
            return Ok(());
        };
        self.adopt_log(w).await
    }

    /// Read page 1 through the log `w`, and take both.
    async fn adopt_log(&mut self, w: Wal<S::Sidecar>) -> Result<(), S::Error> {
        let err = Error::Storage;
        let w = self.wal.insert(w);
        let len = self.storage.len().await.map_err(err)?;
        let ps = w.page_size();
        let mut img = alloc::vec![0u8; ps as usize];
        match w.lookup(1) {
            Some(f) => w.read_page(f, &mut img).await?,
            None if len >= u64::from(ps) => {
                self.storage.read_at(0, &mut img).await.map_err(err)?;
            }
            None => return Err(Error::TruncatedHeader),
        }
        let n = if w.n_page > 0 {
            w.n_page
        } else {
            len.div_ceil(u64::from(ps)) as u32
        };
        let mut h = parse_db_header::<S::Error>(&img, u64::from(n) * u64::from(ps))?;
        if h.page_size != ps {
            if w.mx_frame > 0 {
                return Err(Error::CorruptPage { page: 1.into() });
            }
            // A log without frames says nothing of the page size.
            w.set_page_size(h.page_size);
            h.page_count = len.div_ceil(u64::from(h.page_size)) as u32;
        } else if w.n_page > 0 {
            h.page_count = n;
        }
        self.adopt(h, &img)
    }

    /// Start over from header `h` (`page1`'s first bytes): another
    /// connection wrote the file.
    fn adopt(&mut self, h: DbHeader, page1: &[u8]) -> Result<(), S::Error> {
        #[cfg(feature = "utf16")]
        let mut h = h;
        // An encoding this connection chose for a database without one
        // stands until something fixes it.
        #[cfg(feature = "utf16")]
        if h.enc_unset {
            h.text_enc = self.header.text_enc;
        }
        if h.page_size != self.header.page_size {
            for f in self.frames.iter_mut() {
                f.data = alloc::vec![0u8; h.page_size as usize];
            }
        }
        for f in self.frames.iter_mut() {
            f.page = 0;
            f.dirty = false;
        }
        self.reserved_bytes = page1.get(20).copied().unwrap_or(0);
        self.ptrmaps = page1.get(52..56).is_some_and(|b| b != [0; 4]);
        #[cfg(feature = "autovacuum")]
        {
            self.av_mode = if self.ptrmaps { h.auto_vacuum } else { 0 };
        }
        self.share.vers = vers_of(&h);
        self.header = h;
        self.orig_page_count = h.page_count;
        if self.share.loaded {
            self.data_version = self.data_version.wrapping_add(1);
        }
        self.share.virgin = false;
        self.created = false;
        self.share.loaded = true;
        Ok(())
    }

    /// Page 1 of a file with nothing in it yet.
    pub(super) fn note_spill(&mut self, page: u32) {
        self.share.page1_out |= page == 1;
    }
    pub(super) fn virgin_page(&mut self, page: u32, vi: usize) -> bool {
        if !self.share.virgin || self.share.page1_out || page != 1 {
            return false;
        }
        let img = initial_page1(self.header.page_size);
        if let Some(f) = self.frames.get_mut(vi) {
            f.data.copy_from_slice(&img);
        }
        true
    }

    /// Lock `n` slots of the `-shm` file from `slot` on, waiting as the
    /// busy settings say when `wait` is set.
    async fn slots(&self, slot: u8, n: u8, wait: bool) -> Option<Slots> {
        let lk = self.share.lk.as_ref()?;
        let mut tries = 0;
        loop {
            if let Some(s) = Slots::lock(lk, slot, n) {
                return Some(s);
            }
            if !wait || !self.wait(tries).await {
                return None;
            }
            tries += 1;
        }
    }

    /// `PRAGMA wal_checkpoint` on a shared log
    /// (`sqlite3WalCheckpoint`; `None` is NOOP): the pin's `busy, log,
    /// checkpointed`. Other connections may read and write meanwhile;
    /// frames a reader still needs the old pages under stay.
    pub async fn checkpoint_shared(
        &mut self,
        mode: Option<Checkpoint>,
    ) -> Result<(bool, i64, i64), S::Error> {
        if self.stage != CommitStage::Idle {
            return Err(Error::OperationInFlight);
        }
        if !self.wal.as_ref().is_some_and(Wal::is_shared) {
            return Ok((false, -1, -1));
        }
        let Some(_ckpt) = self.slots(WAL_CKPT, 1, false).await else {
            return Ok((true, -1, -1));
        };
        let mut wait = !matches!(mode, None | Some(Checkpoint::Passive));
        // The modes that wait also keep writers out; without that lock
        // they do what PASSIVE does, and say so.
        let mut writer = None;
        let mut full = wait;
        if wait {
            writer = self.slots(WAL_WRITE, 1, true).await;
            full = writer.is_some();
            wait = full;
        }
        let r = self
            .checkpoint_locked(mode, wait, full, writer.is_some())
            .await;
        if let Some(w) = self.wal.as_mut() {
            w.set_ckpt(false, false);
        }
        drop(writer);
        let (busy, log, done) = r?;
        let busy = busy || (!full && !matches!(mode, None | Some(Checkpoint::Passive)));
        Ok((busy, i64::from(log), i64::from(done)))
    }

    async fn checkpoint_locked(
        &mut self,
        mode: Option<Checkpoint>,
        mut wait: bool,
        full: bool,
        writer: bool,
    ) -> Result<(bool, u32, u32), S::Error> {
        let err = Error::Storage;
        let sync = self.wal_cfg.sync >= 2;
        let salt = self.rand_u32();
        macro_rules! wal {
            () => {
                self.wal.as_mut().ok_or(Error::OperationInFlight)?
            };
        }
        wal!().set_ckpt(true, writer);
        if !wal!().ckpt_begin().await? {
            return Ok((true, 0, 0));
        }
        let (mx, n_page, ps) = (wal!().mx_frame, wal!().n_page, wal!().page_size());
        if mode.is_some() && wal!().backfill < mx {
            // How far no reader's snapshot is in the way.
            let (mut i, mut safe, mut tries) = (1, mx, 0);
            loop {
                match wal!().ckpt_marks(i, safe).await? {
                    Mark::Safe(s) => {
                        safe = s;
                        break;
                    }
                    Mark::Wait(at, to) => {
                        i = at;
                        if !wait || !self.wait(tries).await {
                            (safe, wait) = (to, false);
                        }
                        tries += 1;
                    }
                }
            }
            // Readers of the database file alone must not see it
            // change.
            if wal!().backfill < safe
                && let Some(_r0) = self.slots(WAL_READ0, 1, wait).await
                && wal!().ckpt_attempt(safe).await?
            {
                let w = self.wal.as_mut().ok_or(Error::OperationInFlight)?;
                let from = w.backfill;
                if sync {
                    w.sync().await?;
                }
                let mut buf: AVec<u8> = AVec::new();
                buf.extend_from_slice(&alloc::vec![0u8; ps as usize]);
                for &(page, frame) in w.committed_frames() {
                    if frame <= from || frame > safe || page > n_page || page == 0 {
                        continue;
                    }
                    w.read_page(frame, buf.as_mut_slice()).await?;
                    self.storage
                        .write_at(u64::from(page - 1) * u64::from(ps), buf.as_slice())
                        .await
                        .map_err(err)?;
                }
                if safe == w.live_mx().await? {
                    let want = u64::from(n_page) * u64::from(ps);
                    if self.storage.len().await.map_err(err)? != want {
                        self.storage.set_len(want).await.map_err(err)?;
                    }
                    if sync {
                        self.storage.sync().await.map_err(err)?;
                    }
                }
                w.ckpt_done(safe).await?;
            }
        }
        let mut busy = false;
        if full {
            if wal!().live_backfill().await? < mx {
                busy = true;
            } else if matches!(mode, Some(Checkpoint::Restart | Checkpoint::Truncate)) {
                match self.slots(WAL_READ0 + 1, 4, wait).await {
                    Some(_r) => {
                        if mode == Some(Checkpoint::Truncate) {
                            wal!().ckpt_truncate(salt).await?;
                        }
                    }
                    None => busy = true,
                }
            }
        }
        let w = wal!();
        Ok((busy, w.mx_frame, w.live_backfill().await?))
    }

    /// `enter_wal` with locks: the version bytes change in an ordinary
    /// transaction, then the next read opens the log.
    pub(super) async fn enter_wal_shared(&mut self) -> Result<(), S::Error> {
        self.enter(Access::Write).await?;
        let r = self.set_file_version(2).await;
        // A journal PERSIST or EXCLUSIVE locking kept goes: the pin is
        // in WAL mode already when it ends this transaction.
        if r.is_ok()
            && self.keeps_journal()
            && self.open_journal().await.is_ok()
            && let Some(sc) = self.sidecar.as_mut()
        {
            let _ = sc.delete().await;
        }
        if let Some(lk) = self.share.lk.clone() {
            lk.release();
        }
        r?;
        self.share.sure = false;
        if self.share.loaded {
            // (Read again even under a lock EXCLUSIVE locking kept.)
            self.share.loaded = false;
            self.data_version = self.data_version.wrapping_add(1);
        }
        self.enter(Access::Read).await?;
        self.wal_fresh = true;
        Ok(())
    }

    /// Checkpoint and delete the log if this is its last user, which
    /// the EXCLUSIVE lock proves (`sqlite3WalClose`): every other one
    /// holds the shared lock. Returns whether it was.
    async fn retire_shared(&mut self) -> Result<bool, S::Error> {
        let Some(lk) = self.share.lk.clone() else {
            return Ok(false);
        };
        lk.release();
        if !lk.exclusive() {
            lk.unlock(Level::Shared);
            return Ok(false);
        }
        let err = Error::Storage;
        if self.wal.as_ref().is_some_and(Wal::is_shared) {
            let (_, log, done) = self.checkpoint_shared(Some(Checkpoint::Passive)).await?;
            if log != done {
                return Err(Error::DatabaseBusy);
            }
        } else {
            self.checkpoint(Checkpoint::Passive).await?;
        }
        let Some(mut w) = self.wal.take() else {
            return Ok(true);
        };
        let shm = w.take_shm();
        lk.set_shm(None);
        w.file.delete().await.map_err(err)?;
        if let Some(s) = shm {
            s.delete().await?;
        }
        self.share.loaded = false;
        Ok(true)
    }

    /// `leave_wal` with locks. `DatabaseBusy` while another connection
    /// has the database open.
    pub(super) async fn leave_wal_shared(&mut self) -> Result<(), S::Error> {
        if self.wal.is_none() {
            return Ok(());
        }
        if !self.retire_shared().await? {
            return Err(Error::DatabaseBusy);
        }
        // The file is this connection's alone until the version bytes
        // are written.
        self.refresh_kept().await?;
        self.set_file_version(1).await
    }

    /// Reload under the EXCLUSIVE lock `retire_shared` took. (Page 1
    /// still says WAL, and the log is gone: `refresh` would make a new
    /// one.)
    async fn refresh_kept(&mut self) -> Result<(), S::Error> {
        let err = Error::Storage;
        let len = self.storage.len().await.map_err(err)?;
        let mut probe = [0u8; 100];
        if len < 100 {
            return Err(Error::TruncatedHeader);
        }
        self.storage.read_at(0, &mut probe).await.map_err(err)?;
        let h = parse_db_header::<S::Error>(&probe, len)?;
        self.adopt(h, &probe)?;
        if let Some(lk) = &self.share.lk {
            lk.set_reading();
        }
        Ok(())
    }

    /// Close with locks: the last user of a log checkpoints it and
    /// takes it away, any other leaves it.
    pub(super) async fn close_shared(&mut self) -> Result<(), S::Error> {
        let r = if self.wal.is_some() {
            self.retire_shared().await.map(|_| ())
        } else {
            Ok(())
        };
        self.wal = None;
        if let Some(lk) = self.share.lk.take() {
            lk.set_exclusive(false);
            lk.set_shm(None);
            lk.release();
        }
        r
    }

    /// `PRAGMA locking_mode` with locks. A log opened under EXCLUSIVE
    /// has no wal-index to share, so that connection stays exclusive,
    /// as on the pin.
    pub(super) fn set_locking(&mut self, exclusive: bool) -> bool {
        let Some(lk) = &self.share.lk else {
            return true;
        };
        if !exclusive && self.wal.as_ref().is_some_and(|w| !w.is_shared()) {
            return false;
        }
        lk.set_exclusive(exclusive);
        true
    }
}
