//! The wal-index shared by every connection on a WAL-mode database
//! (`locking`, ADR 0012): the pin's `-shm` file, byte for byte, so its
//! processes and hipp's read, write and checkpoint one log together.
//!
//! The file is 32 KiB blocks. Each maps a run of log frames: the page
//! number of every frame, then a hash table from page to frame. The
//! first block gives up its first 136 bytes to two copies of the
//! 48-byte header (what the log holds; a writer writes the second copy
//! first, a reader takes them only when they agree) and the checkpoint
//! state (frames copied back so far, five read marks). Integers are in
//! host byte order.
//!
//! SQLite maps the file into memory. hipp reads and writes it, which
//! the systems with locks (`crate::oslock`) keep coherent with the
//! mappings, and so needs no `unsafe`. It keeps its own page-to-frame
//! index in memory (`FrameIndex`), extended from the page numbers of
//! the frames added since its last read transaction; the hash tables
//! are written for SQLite alone.
//!
//! The functions follow wal.c by name; the reasons for their order are
//! told there.

use super::{Wal, checksum, get_u32, put_u32};
use crate::arena::AVec;
use crate::error::{Error, Result};
use crate::lock::{DbLocks, Slots, WAL_CKPT, WAL_DMS, WAL_READ0, WAL_RECOVER, WAL_WRITE};
use crate::storage::{LockKind, SidecarFile};
use alloc::rc::Rc;
use alloc::vec::Vec;

/// Bytes of one block.
const BLOCK: usize = 32768;
/// Page numbers in a block, and hash slots after them.
const NPAGE: u32 = 4096;
const NSLOT: usize = 8192;
/// The headers and checkpoint state in front of the first block.
const HDR: usize = 136;
/// Page numbers in the first block.
const NPAGE_ONE: u32 = NPAGE - (HDR as u32) / 4;
/// The checkpoint state's fields.
const BACKFILL: u64 = 96;
const MARK0: u64 = 100;
const ATTEMPTED: u64 = 128;
/// Read marks (the pin's `WAL_NREADER`).
const NREADER: u8 = 5;
/// A read mark nobody uses.
const UNUSED: u32 = u32::MAX;

/// One copy of the wal-index header, as its twelve words.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Hdr([u32; 12]);

impl Hdr {
    const CHANGE: usize = 2;
    const MX_FRAME: usize = 4;
    const N_PAGE: usize = 5;

    fn from_bytes(b: &[u8]) -> Hdr {
        let mut h = Hdr::default();
        for (w, c) in h.0.iter_mut().zip(b.chunks_exact(4)) {
            *w = ne32(c, 0);
        }
        h
    }
    fn to_bytes(self) -> [u8; 48] {
        let mut b = [0u8; 48];
        for (c, w) in b.chunks_exact_mut(4).zip(self.0) {
            c.copy_from_slice(&w.to_ne_bytes());
        }
        b
    }
    fn sum(&self) -> [u32; 2] {
        let mut s = [0u32; 2];
        for w in self.0[..10].chunks_exact(2) {
            s[0] = s[0].wrapping_add(w[0]).wrapping_add(s[1]);
            s[1] = s[1].wrapping_add(w[1]).wrapping_add(s[0]);
        }
        s
    }
    /// Bytes 12 to 15: initialised, big-endian checksums, page size.
    fn flags(&self) -> [u8; 4] {
        self.0[3].to_ne_bytes()
    }
    fn page_size(&self) -> u32 {
        let [_, _, a, b] = self.flags();
        let v = u32::from(u16::from_ne_bytes([a, b]));
        (v & 0xfe00) + ((v & 1) << 16)
    }
    fn set_flags(&mut self, big_endian: bool, page_size: u32) {
        let v = ((page_size & 0xff00) | (page_size >> 16)) as u16;
        let [a, b] = v.to_ne_bytes();
        self.0[3] = u32::from_ne_bytes([1, u8::from(big_endian), a, b]);
    }
    /// The log's salts, which the header holds as the log's bytes.
    fn salt(&self) -> [u32; 2] {
        [
            u32::from_be_bytes(self.0[8].to_ne_bytes()),
            u32::from_be_bytes(self.0[9].to_ne_bytes()),
        ]
    }
    fn set_salt(&mut self, s: [u32; 2]) {
        self.0[8] = u32::from_ne_bytes(s[0].to_be_bytes());
        self.0[9] = u32::from_ne_bytes(s[1].to_be_bytes());
    }
}

fn ne32(b: &[u8], off: usize) -> u32 {
    match b.get(off..off + 4) {
        Some(&[a, b, c, d]) => u32::from_ne_bytes([a, b, c, d]),
        _ => 0,
    }
}

/// The block holding frame `f`, and the last frame before the block.
fn block_of(f: u32) -> (u32, u32) {
    if f <= NPAGE_ONE {
        return (0, 0);
    }
    let b = (f - NPAGE_ONE - 1) / NPAGE;
    (b + 1, NPAGE_ONE + b * NPAGE)
}

/// Where a block's page numbers start in the file.
fn pgno_off(block: u32) -> u64 {
    u64::from(block) * BLOCK as u64 + if block == 0 { HDR as u64 } else { 0 }
}

/// The wal-index of one connection's open log.
pub struct Shm<F> {
    file: F,
    locks: Rc<DbLocks>,
    /// The header this connection's transaction goes by.
    hdr: Hdr,
    /// The header moved since `Wal`'s own fields were taken from it.
    stale: bool,
    /// The generation (salts) and last frame `Wal::committed` covers.
    indexed: ([u32; 2], u32),
    /// The page of each frame the open transaction appended.
    pub(super) tx_pages: AVec<u32>,
    /// The file is at least this long.
    len: core::cell::Cell<u64>,
    /// The checkpoint lock is held.
    ckpt: bool,
    /// ... and the write lock beside it.
    ckpt_writer: bool,
}

/// How an attempt to start a read transaction went.
pub enum Begin {
    /// It is open; whether the database changed since the last one.
    Open(bool),
    /// Something moved meanwhile: try again.
    Retry,
    Busy,
}

/// How reading the header went.
enum Read {
    Got,
    Busy,
}

/// How a checkpoint's locks went (`Wal::ckpt_*`).
pub enum Mark {
    /// Frames up to here may be copied.
    Safe(u32),
    /// A reader still needs mark `.0`; frames past `.1` must wait.
    Wait(u8, u32),
}

impl<F: SidecarFile> Shm<F> {
    /// Open the wal-index in `file`. The first user empties it (what a
    /// crash left there describes no log). `None`: that is happening
    /// right now elsewhere.
    pub async fn open(mut file: F, locks: Rc<DbLocks>) -> Result<Option<Shm<F>>, F::Error> {
        let Some(l) = file.locks() else {
            return Err(Error::Unsupported);
        };
        locks.set_shm(Some(l));
        if locks.slot(WAL_DMS, 1, LockKind::Exclusive) {
            // (3 bytes, as the pin leaves it: not yet a header.)
            if let Err(e) = file.set_len(3).await {
                locks.set_shm(None);
                return Err(Error::Storage(e));
            }
        }
        if !locks.slot(WAL_DMS, 1, LockKind::Shared) {
            locks.set_shm(None);
            return Ok(None);
        }
        Ok(Some(Shm {
            file,
            locks,
            hdr: Hdr::default(),
            stale: true,
            indexed: ([0, 0], 0),
            tx_pages: AVec::new(),
            len: core::cell::Cell::new(0),
            ckpt: false,
            ckpt_writer: false,
        }))
    }

    pub async fn delete(mut self) -> Result<(), F::Error> {
        self.file.delete().await.map_err(Error::Storage)
    }

    /// Read at `off`; what the file does not hold yet is zero.
    async fn get(&self, off: u64, buf: &mut [u8]) -> Result<(), F::Error> {
        // (The file only grows while anyone has it open.)
        let mut len = self.len.get();
        if len < off + buf.len() as u64 {
            len = self.file.len().await.map_err(Error::Storage)?;
            self.len.set(len);
        }
        buf.fill(0);
        let n = len.saturating_sub(off).min(buf.len() as u64) as usize;
        if let Some(b) = buf.get_mut(..n).filter(|b| !b.is_empty()) {
            self.file.read_at(off, b).await.map_err(Error::Storage)?;
        }
        Ok(())
    }
    async fn put(&mut self, off: u64, buf: &[u8]) -> Result<(), F::Error> {
        self.file.write_at(off, buf).await.map_err(Error::Storage)
    }
    async fn get32(&self, off: u64) -> Result<u32, F::Error> {
        let mut b = [0u8; 4];
        self.get(off, &mut b).await?;
        Ok(u32::from_ne_bytes(b))
    }
    async fn put32(&mut self, off: u64, v: u32) -> Result<(), F::Error> {
        self.put(off, &v.to_ne_bytes()).await
    }

    /// How far a checkpoint may have got (`nBackfillAttempted`; only
    /// the pin's optional snapshots read it). Best effort: the word
    /// shares a byte with the lock every user holds, and Windows
    /// refuses writes to locked bytes.
    async fn attempted(&mut self, v: u32) {
        let _ = self.put32(ATTEMPTED, v).await;
    }

    /// The header, if both copies agree and check out
    /// (`walIndexTryHdr`).
    async fn try_hdr(&self) -> Result<Option<Hdr>, F::Error> {
        let mut b = [0u8; 96];
        self.get(0, &mut b).await?;
        let h = Hdr::from_bytes(&b[..48]);
        Ok((b[..48] == b[48..] && h.flags()[0] != 0 && h.sum() == [h.0[10], h.0[11]]).then_some(h))
    }
    /// The header on file is still the one this connection goes by.
    async fn current(&self) -> Result<bool, F::Error> {
        let mut b = [0u8; 48];
        self.get(0, &mut b).await?;
        Ok(b == self.hdr.to_bytes())
    }
    /// Publish `hdr` (`walIndexWriteHdr`).
    async fn write_hdr(&mut self) -> Result<(), F::Error> {
        self.hdr.0[0] = super::WAL_VERSION;
        let [_, be, a, b] = self.hdr.flags();
        self.hdr.0[3] = u32::from_ne_bytes([1, be, a, b]);
        [self.hdr.0[10], self.hdr.0[11]] = self.hdr.sum();
        let b = self.hdr.to_bytes();
        self.put(48, &b).await?;
        self.put(0, &b).await
    }

    /// Enter the pages of frames `first ..` (`walIndexAppend`), after
    /// clearing what a transaction that never committed left there.
    async fn append(&mut self, first: u32, pages: &[u32]) -> Result<(), F::Error> {
        let mut frame = first;
        let mut rest = pages;
        while !rest.is_empty() {
            let (block, zero) = block_of(frame);
            let cap = if block == 0 { NPAGE_ONE } else { NPAGE };
            // Entries of this block before the new ones.
            let used = (frame - zero - 1) as usize;
            let n = rest.len().min(cap as usize - used);
            let (now, later) = rest.split_at(n);
            let base = pgno_off(block);
            let hash = cap as usize * 4;
            let mut b: Vec<u8> = alloc::vec![0u8; hash + NSLOT * 2];
            let mut whole = used == 0;
            if !whole {
                self.get(base, &mut b).await?;
                for s in b[hash..].chunks_exact_mut(2) {
                    if usize::from(u16::from_ne_bytes([s[0], s[1]])) > used {
                        s.fill(0);
                        whole = true;
                    }
                }
                if b[used * 4..hash].iter().any(|x| *x != 0) {
                    b[used * 4..hash].fill(0);
                    whole = true;
                }
            }
            let (mut lo, mut hi) = (NSLOT, 0);
            for (i, &page) in now.iter().enumerate() {
                let idx = used + i;
                b[idx * 4..idx * 4 + 4].copy_from_slice(&page.to_ne_bytes());
                let mut k = page.wrapping_mul(383) as usize & (NSLOT - 1);
                // (Never full: a block has twice the slots.)
                while b[hash + k * 2..hash + k * 2 + 2] != [0, 0] {
                    k = (k + 1) & (NSLOT - 1);
                }
                b[hash + k * 2..hash + k * 2 + 2]
                    .copy_from_slice(&((idx + 1) as u16).to_ne_bytes());
                (lo, hi) = (lo.min(k), hi.max(k + 1));
            }
            // The page numbers before the slots that lead to them.
            let (p, h) = if whole {
                (0..hash, 0..NSLOT)
            } else {
                (used * 4..(used + n) * 4, lo..hi)
            };
            self.put(base + p.start as u64, &b[p]).await?;
            let at = hash + h.start * 2;
            self.put(base + at as u64, &b[at..hash + h.end * 2]).await?;
            frame += n as u32;
            rest = later;
        }
        Ok(())
    }
}

impl<F: SidecarFile> Wal<F> {
    /// The log in `file`, read through the wal-index `shm`: nothing is
    /// known of it until a read transaction begins.
    pub fn shared(file: F, page_size: u32, shm: Shm<F>) -> Wal<F> {
        let mut w = Wal::new(file, page_size);
        w.shm = Some(shm);
        w
    }

    pub fn is_shared(&self) -> bool {
        self.shm.is_some()
    }

    /// The newest header is the one this connection's cache goes by.
    pub async fn unchanged(&self) -> bool {
        match &self.shm {
            Some(s) => !s.stale && s.current().await.is_ok_and(|c| c),
            None => true,
        }
    }

    /// A checkpoint holds its lock (and the write lock).
    pub fn set_ckpt(&mut self, on: bool, writer: bool) {
        if let Some(s) = &mut self.shm {
            s.ckpt = on;
            s.ckpt_writer = writer;
        }
    }

    fn sh(&mut self) -> Result<&mut Shm<F>, F::Error> {
        self.shm.as_mut().ok_or(Error::OperationInFlight)
    }

    /// The database file alone holds this read transaction's pages.
    pub(super) fn bypassed(&self) -> bool {
        self.shm.as_ref().is_some_and(|s| s.locks.mark() == Some(0))
    }

    /// Take the current header, rebuilding the wal-index first when it
    /// has none (`walIndexReadHdr`).
    async fn read_hdr(&mut self) -> Result<Read, F::Error> {
        let s = self.sh()?;
        let mut got = s.try_hdr().await?;
        if got.is_none() {
            let locks = Rc::clone(&s.locks);
            let guard = if locks.wal_write() || s.ckpt_writer {
                None
            } else {
                match Slots::lock(&locks, WAL_WRITE, 1) {
                    Some(g) => Some(g),
                    None => return Ok(Read::Busy),
                }
            };
            got = s.try_hdr().await?;
            if got.is_none() {
                return self.rebuild().await;
            }
            drop(guard);
        }
        let s = self.sh()?;
        if let Some(h) = got
            && h != s.hdr
        {
            if h.0[0] != super::WAL_VERSION {
                return Err(Error::WalUnsupported);
            }
            s.hdr = h;
            s.stale = true;
        }
        Ok(Read::Got)
    }

    /// Rebuild the wal-index from the log (`walIndexRecover`; the
    /// caller holds the write lock).
    async fn rebuild(&mut self) -> Result<Read, F::Error> {
        let locks = Rc::clone(&self.sh()?.locks);
        let (slot, n) = if self.sh()?.ckpt {
            (WAL_RECOVER, 1)
        } else {
            (WAL_CKPT, 2)
        };
        let Some(_all) = Slots::lock(&locks, slot, n) else {
            return Ok(Read::Busy);
        };
        let mut pages = AVec::new();
        self.scan(Some(&mut pages)).await?;
        let mx = self.mx_frame;
        let (be, ps, n_page, ck, salt) = (
            self.big_endian,
            self.page_size,
            self.n_page,
            self.mx_ck,
            self.salt,
        );
        let s = self.sh()?;
        s.hdr = Hdr::default();
        s.stale = true;
        s.hdr.set_flags(be, if mx > 0 { ps } else { 0 });
        s.hdr.0[Hdr::MX_FRAME] = mx;
        s.hdr.0[Hdr::N_PAGE] = n_page;
        if mx > 0 {
            [s.hdr.0[6], s.hdr.0[7]] = ck;
        }
        s.hdr.set_salt(salt);
        if s.file.len().await.map_err(Error::Storage)? < BLOCK as u64 {
            s.file.set_len(BLOCK as u64).await.map_err(Error::Storage)?;
        }
        s.append(1, pages.as_slice().get(..mx as usize).unwrap_or_default())
            .await?;
        s.write_hdr().await?;
        s.put32(BACKFILL, 0).await?;
        s.attempted(mx).await;
        s.put32(MARK0, 0).await?;
        for i in 1..NREADER {
            if let Some(_m) = Slots::lock(&locks, WAL_READ0 + i, 1) {
                let v = if i == 1 && mx > 0 { mx } else { UNUSED };
                s.put32(MARK0 + 4 * u64::from(i), v).await?;
            }
        }
        Ok(Read::Got)
    }

    /// Try to start a read transaction (`walTryBeginRead`): take the
    /// newest header, and share a read mark no older than its last
    /// frame, so that no checkpoint overwrites what this transaction
    /// reads. `writer`: the write lock is held and the header is
    /// already the newest, and the mark must be one that reads the log.
    pub async fn try_begin_read(&mut self, writer: bool) -> Result<Begin, F::Error> {
        if !writer && matches!(self.read_hdr().await?, Read::Busy) {
            let l = &self.sh()?.locks;
            // The holder of the write lock is recovering, or it was a
            // moment's coincidence.
            return Ok(if l.slot(WAL_RECOVER, 1, LockKind::Shared) {
                l.slot(WAL_RECOVER, 1, LockKind::Unlock);
                Begin::Retry
            } else {
                Begin::Busy
            });
        }
        let s = self.sh()?;
        let locks = Rc::clone(&s.locks);
        let mx = s.hdr.0[Hdr::MX_FRAME];
        if !writer && s.get32(BACKFILL).await? == mx && locks.slot(WAL_READ0, 1, LockKind::Shared) {
            locks.set_mark(Some(0));
            if !s.current().await? {
                locks.drop_mark();
                return Ok(Begin::Retry);
            }
            return self.opened().await;
        }
        let (mut best, mut at) = (0u32, 0u8);
        let mut marks = [0u8; 4 * (NREADER as usize - 1)];
        s.get(MARK0 + 4, &mut marks).await?;
        for i in 1..NREADER {
            let m = ne32(&marks, 4 * (usize::from(i) - 1));
            if best <= m && m <= mx {
                (best, at) = (m, i);
            }
        }
        if best < mx || at == 0 {
            for i in 1..NREADER {
                if let Some(_m) = Slots::lock(&locks, WAL_READ0 + i, 1) {
                    s.put32(MARK0 + 4 * u64::from(i), mx).await?;
                    (best, at) = (mx, i);
                    break;
                }
            }
        }
        if at == 0 || !locks.slot(WAL_READ0 + at, 1, LockKind::Shared) {
            return Ok(Begin::Retry);
        }
        locks.set_mark(Some(at));
        if s.get32(MARK0 + 4 * u64::from(at)).await? != best || !s.current().await? {
            locks.drop_mark();
            return Ok(Begin::Retry);
        }
        self.opened().await
    }

    /// A read transaction began: take the header's facts.
    async fn opened(&mut self) -> Result<Begin, F::Error> {
        let s = self.sh()?;
        let (h, changed) = (s.hdr, s.stale);
        if changed {
            if h.page_size() != 0 {
                self.page_size = h.page_size();
            }
            self.big_endian = h.flags()[1] != 0;
            self.salt = h.salt();
            self.mx_frame = h.0[Hdr::MX_FRAME];
            self.mx_ck = [h.0[6], h.0[7]];
            self.n_page = h.0[Hdr::N_PAGE];
            self.pending.clear();
            self.tx_started = false;
            self.tx_end = self.mx_frame;
            self.tx_ck = self.mx_ck;
            self.re_ck = None;
        }
        if !self.bypassed() {
            self.sync_index().await?;
        }
        self.sh()?.stale = false;
        Ok(Begin::Open(changed))
    }

    /// Bring the page-to-frame index up to the header's last frame.
    async fn sync_index(&mut self) -> Result<(), F::Error> {
        let mx = self.mx_frame;
        let salt = self.salt;
        let s = self.sh()?;
        let (gen_, done) = s.indexed;
        let from = if gen_ == salt && done <= mx { done } else { 0 };
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut f = from + 1;
        while f <= mx {
            let (block, zero) = block_of(f);
            let last = mx.min(zero + if block == 0 { NPAGE_ONE } else { NPAGE });
            let mut b = alloc::vec![0u8; (last - f + 1) as usize * 4];
            let off = pgno_off(block) + u64::from(f - zero - 1) * 4;
            s.get(off, &mut b).await?;
            for (i, c) in b.chunks_exact(4).enumerate() {
                out.push((ne32(c, 0), f + i as u32));
            }
            f = last + 1;
        }
        s.indexed = (salt, mx);
        if from == 0 {
            self.committed.clear();
        }
        for (p, f) in out {
            self.committed.set(p, f);
        }
        Ok(())
    }

    /// Take the write lock (`sqlite3WalBeginWriteTransaction`).
    /// `false`: another connection writes. `BusySnapshot`: one has
    /// committed since this read transaction began.
    pub async fn begin_write(&mut self) -> Result<bool, F::Error> {
        let s = self.sh()?;
        if s.locks.wal_write() {
            return Ok(true);
        }
        if !s.locks.set_wal_write(true) {
            return Ok(false);
        }
        if s.current().await? {
            return Ok(true);
        }
        s.locks.set_wal_write(false);
        Err(Error::BusySnapshot)
    }

    /// Before the transaction's first frame (`walRestartLog`, and the
    /// log header `walFrames` writes): a transaction that reads no
    /// frame starts the log over if nobody else reads one, then moves
    /// to a read mark that covers what it appends.
    pub(super) async fn start_shared(&mut self, rand: u64, sync: bool) -> Result<(), F::Error> {
        if self.bypassed() {
            let s = self.sh()?;
            let locks = Rc::clone(&s.locks);
            if s.get32(BACKFILL).await? > 0
                && let Some(_r) = Slots::lock(&locks, WAL_READ0 + 1, NREADER - 1)
            {
                self.restart_hdr(rand as u32).await?;
            }
            locks.drop_mark();
            let mut n = 0;
            while matches!(self.try_begin_read(true).await?, Begin::Retry) {
                n += 1;
                if n > 100 {
                    return Err(Error::DatabaseBusy);
                }
            }
        }
        if self.mx_frame == 0 {
            if self.seq == 0 {
                self.salt = [(rand >> 32) as u32, rand as u32];
            }
            self.write_log_hdr(sync).await?;
            self.truncate_on_commit = true;
        }
        self.tx_started = true;
        Ok(())
    }

    /// Start a new generation of the log (`walRestartHdr`; the caller
    /// has every read mark but the first).
    async fn restart_hdr(&mut self, salt1: u32) -> Result<(), F::Error> {
        self.seq = self.seq.wrapping_add(1);
        self.salt = [self.salt[0].wrapping_add(1), salt1];
        self.mx_frame = 0;
        self.tx_end = 0;
        self.committed.clear();
        let salt = self.salt;
        let s = self.sh()?;
        s.indexed = (salt, 0);
        s.hdr.0[Hdr::MX_FRAME] = 0;
        s.hdr.set_salt(salt);
        s.write_hdr().await?;
        s.put32(BACKFILL, 0).await?;
        s.attempted(0).await;
        s.put32(MARK0 + 4, 0).await?;
        for i in 2..NREADER {
            s.put32(MARK0 + 4 * u64::from(i), UNUSED).await?;
        }
        Ok(())
    }

    /// Show the open transaction's frames, whose last is its commit
    /// frame, to every connection (the end of `walFrames`): from here
    /// on it is committed. A failure leaves it unpublished.
    pub async fn publish(&mut self, n_page: u32) -> Result<(), F::Error> {
        let (first, end, ck, salt, be, ps) = (
            self.mx_frame + 1,
            self.tx_end,
            self.tx_ck,
            self.salt,
            self.big_endian,
            self.page_size,
        );
        let s = self.sh()?;
        let pages = core::mem::take(&mut s.tx_pages);
        let r = s.append(first, pages.as_slice()).await;
        s.tx_pages = pages;
        r?;
        let before = s.hdr;
        s.hdr.set_flags(be, ps);
        s.hdr.0[Hdr::MX_FRAME] = end;
        s.hdr.0[Hdr::N_PAGE] = n_page;
        s.hdr.0[Hdr::CHANGE] = s.hdr.0[Hdr::CHANGE].wrapping_add(1);
        [s.hdr.0[6], s.hdr.0[7]] = ck;
        s.hdr.set_salt(salt);
        if let Err(e) = s.write_hdr().await {
            s.hdr = before;
            return Err(e);
        }
        s.indexed = (salt, end);
        s.tx_pages.clear();
        Ok(())
    }

    /// Take the newest header for a checkpoint, which reads the log
    /// without a read transaction. `false`: busy.
    pub async fn ckpt_begin(&mut self) -> Result<bool, F::Error> {
        if matches!(self.read_hdr().await?, Read::Busy) {
            return Ok(false);
        }
        // What was cached is older than the header now taken.
        let s = self.sh()?;
        let stale = s.stale;
        self.opened().await?;
        self.sync_index().await?;
        self.sh()?.stale = stale;
        self.backfill = self.sh()?.get32(BACKFILL).await?;
        Ok(true)
    }

    /// The next read mark, from `i` on, that holds a checkpoint below
    /// frame `safe`; a mark nobody holds is moved out of the way.
    pub async fn ckpt_marks(&mut self, mut i: u8, safe: u32) -> Result<Mark, F::Error> {
        let s = self.sh()?;
        let locks = Rc::clone(&s.locks);
        while i < NREADER {
            let at = MARK0 + 4 * u64::from(i);
            let y = s.get32(at).await?;
            if safe > y {
                match Slots::lock(&locks, WAL_READ0 + i, 1) {
                    Some(_m) => s.put32(at, if i == 1 { safe } else { UNUSED }).await?,
                    None => return Ok(Mark::Wait(i, y)),
                }
            }
            i += 1;
        }
        Ok(Mark::Safe(safe))
    }

    /// The log has not started over since `ckpt_begin`: note that
    /// frames up to `safe` are about to be copied.
    pub async fn ckpt_attempt(&mut self, safe: u32) -> Result<bool, F::Error> {
        let salt = self.salt;
        let s = self.sh()?;
        let mut b = [0u8; 48];
        s.get(0, &mut b).await?;
        if Hdr::from_bytes(&b).salt() != salt {
            return Ok(false);
        }
        s.attempted(safe).await;
        Ok(true)
    }

    /// The last frame committed by anyone.
    pub async fn live_mx(&self) -> Result<u32, F::Error> {
        match &self.shm {
            Some(s) => s.get32(4 * Hdr::MX_FRAME as u64).await,
            None => Ok(self.mx_frame),
        }
    }

    /// Frames up to `safe` are in the database file.
    pub async fn ckpt_done(&mut self, safe: u32) -> Result<(), F::Error> {
        self.sh()?.put32(BACKFILL, safe).await?;
        self.backfill = safe;
        Ok(())
    }

    /// TRUNCATE: start the log over and empty its file (the caller has
    /// every read mark but the first).
    pub async fn ckpt_truncate(&mut self, rand: u32) -> Result<(), F::Error> {
        self.restart_hdr(rand).await?;
        self.backfill = 0;
        self.file.set_len(0).await.map_err(Error::Storage)
    }

    /// The frames copied back so far, by any connection.
    pub async fn live_backfill(&self) -> Result<u32, F::Error> {
        match &self.shm {
            Some(s) => s.get32(BACKFILL).await,
            None => Ok(self.backfill),
        }
    }

    /// Give up the wal-index, to delete its file.
    pub fn take_shm(&mut self) -> Option<Shm<F>> {
        self.shm.take()
    }

    /// Write this generation's log header.
    async fn write_log_hdr(&mut self, sync: bool) -> Result<(), F::Error> {
        self.big_endian = false;
        let mut hdr = [0u8; super::WAL_HDR as usize];
        put_u32(&mut hdr, 0, super::WAL_MAGIC);
        put_u32(&mut hdr, 4, super::WAL_VERSION);
        put_u32(&mut hdr, 8, self.page_size);
        put_u32(&mut hdr, 12, self.seq);
        put_u32(&mut hdr, 16, self.salt[0]);
        put_u32(&mut hdr, 20, self.salt[1]);
        let ck = checksum(false, &hdr[..24], [0, 0]);
        put_u32(&mut hdr, 24, ck[0]);
        put_u32(&mut hdr, 28, ck[1]);
        debug_assert_eq!(get_u32(&hdr, 0), super::WAL_MAGIC);
        self.file.write_at(0, &hdr).await.map_err(Error::Storage)?;
        if sync {
            self.file.sync().await.map_err(Error::Storage)?;
        }
        self.hdr_ok = true;
        self.mx_ck = ck;
        self.tx_ck = ck;
        self.tx_end = 0;
        Ok(())
    }
}
