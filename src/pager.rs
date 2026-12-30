//! Pager: page cache, database header, rollback-journal protocol,
//! and the resumable commit stage machine (SPEC §5.2, §5.3).
//!
//! All page access goes through the pager; nothing above this layer
//! touches `Storage`. Dirty-page images live in the fixed page pool
//! (frames), never in an arena (SPEC §7.5.5).

use alloc::vec::Vec;

#[cfg(any(feature = "sql", feature = "vm"))]
use crate::arena::AVec;
use crate::arena::Arena;
use crate::error::{Error, Result};
use crate::storage::{Sidecar, SidecarFile, Storage};

pub const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
/// The pin's lock byte offset (`PENDING_BYTE`): a super-journal
/// pointer record is tagged with the page holding it, plus one.
pub const PENDING_BYTE: u32 = 0x4000_0000;

/// The pin's checksum of a super-journal name (`writeSuperJournal` /
/// `readSuperJournal`): each byte added as a signed `char`, as on
/// x86-64.
pub fn super_cksum(name: &[u8]) -> u32 {
    name.iter()
        .fold(0u32, |c, &b| c.wrapping_add(i32::from(b as i8) as u32))
}
pub const SECTOR_SIZE: u32 = 512;

/// The pin's largest page number (`SQLITE_MAX_PAGE_COUNT`), the
/// default `PRAGMA max_page_count` (v0.17, `sql`).
#[cfg(feature = "sql")]
pub const MAX_PAGE_COUNT: u32 = 0xffff_fffe;
/// SQLITE_VERSION_NUMBER written into header offset 96 (D1 pin).
pub const PIN_VERSION_NUMBER: u32 = 3_054_001;

pub fn be_u16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}
pub fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
pub fn put_be_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_be_bytes());
}
pub fn put_be_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

/// The journal record checksum (SQFMT §3, verified against the
/// format documentation): start from the nonce, sample single bytes
/// at `page_size-200`, stepping down by 200 while the index is >= 0.
pub fn journal_checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut x = nonce;
    let mut i: i64 = page.len() as i64 - 200;
    while i >= 0 {
        x = x.wrapping_add(u32::from(page[i as usize]));
        i -= 200;
    }
    x
}

/// Parsed database header fields the engine tracks (SQFMT §1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbHeader {
    pub page_size: u32,
    pub change_counter: u32,
    pub page_count: u32,
    pub freelist_trunk: u32,
    pub freelist_count: u32,
    pub schema_cookie: u32,
    /// The user version (offset 60, v0.16 `sql`: `PRAGMA
    /// user_version`).
    #[cfg(feature = "sql")]
    pub user_version: u32,
    /// The application id (offset 68, v0.16 `sql`).
    #[cfg(feature = "sql")]
    pub application_id: u32,
    /// The auto-vacuum mode (v0.16 `sql`): 0 none, 1 full, 2
    /// incremental (offsets 52 and 64).
    #[cfg(feature = "sql")]
    pub auto_vacuum: u8,
    /// The text encoding (offset 56; v0.16, `utf16`). A field still
    /// 0 reads as UTF-8, as on the pin.
    #[cfg(feature = "utf16")]
    pub text_enc: crate::record::TextEnc,
    /// The encoding field is still 0 (v0.16, `utf16`): the pin's
    /// file after only header writes, whose encoding `PRAGMA
    /// encoding` may still choose.
    #[cfg(feature = "utf16")]
    pub enc_unset: bool,
}

fn parse_page_size_field<E>(raw: u16) -> Result<u32, E> {
    if raw == 1 {
        return Ok(65536);
    }
    let v = u32::from(raw);
    if (512..=32768).contains(&v) && v.is_power_of_two() {
        Ok(v)
    } else {
        Err(Error::UnsupportedPageSize)
    }
}

/// Validate + parse the 100-byte header probe (SPEC §5.2's order).
pub fn parse_db_header<E>(probe: &[u8], file_len: u64) -> Result<DbHeader, E> {
    if probe.len() < 100 {
        return Err(Error::TruncatedHeader);
    }
    if &probe[0..16] != b"SQLite format 3\0" {
        return Err(Error::BadMagic);
    }
    let page_size = parse_page_size_field::<E>(be_u16(probe, 16))?;
    // Write version at 18, read version at 19; 2 means WAL (read
    // through the log with the `wal` leaf, v0.16; refused without
    // it, never read stale).
    #[cfg(not(feature = "wal"))]
    if probe[18] == 2 || probe[19] == 2 {
        return Err(Error::WalUnsupported);
    }
    if probe[21] != 64 || probe[22] != 32 || probe[23] != 32 {
        return Err(Error::CorruptPage { page: 1.into() });
    }
    let encoding = be_u32(probe, 56);
    // v0.16 (`sql`): the pin reads the encoding's low two bits: 0 —
    // not set yet, as in its file after only a header write
    // (`PRAGMA user_version = N` on a new file) — and 1 are UTF-8.
    #[cfg(feature = "sql")]
    let encoding = match encoding & 3 {
        0 => 1,
        e => e,
    };
    #[cfg(feature = "utf16")]
    let text_enc = match encoding {
        2 => crate::record::TextEnc::Utf16le,
        3 => crate::record::TextEnc::Utf16be,
        _ => crate::record::TextEnc::Utf8,
    };
    #[cfg(not(feature = "utf16"))]
    if encoding == 2 || encoding == 3 {
        return Err(Error::UnsupportedEncoding);
    }
    #[cfg(not(feature = "utf16"))]
    if encoding != 1 {
        return Err(Error::CorruptPage { page: 1.into() });
    }
    #[cfg(feature = "utf16")]
    if !(1..=3).contains(&encoding) {
        return Err(Error::CorruptPage { page: 1.into() });
    }
    let change_counter = be_u32(probe, 24);
    let in_header_size = be_u32(probe, 28);
    let version_valid_for = be_u32(probe, 92);
    let page_count = if in_header_size != 0 && change_counter == version_valid_for {
        in_header_size
    } else {
        // Trust the file's actual length instead (SQFMT §1.3.7).
        if !file_len.is_multiple_of(u64::from(page_size)) {
            return Err(Error::CorruptPage { page: 1.into() });
        }
        (file_len / u64::from(page_size)) as u32
    };
    Ok(DbHeader {
        page_size,
        change_counter,
        page_count,
        freelist_trunk: be_u32(probe, 32),
        freelist_count: be_u32(probe, 36),
        schema_cookie: be_u32(probe, 40),
        #[cfg(feature = "sql")]
        user_version: be_u32(probe, 60),
        #[cfg(feature = "sql")]
        application_id: be_u32(probe, 68),
        #[cfg(feature = "sql")]
        auto_vacuum: if be_u32(probe, 52) == 0 {
            0
        } else if be_u32(probe, 64) != 0 {
            2
        } else {
            1
        },
        #[cfg(feature = "utf16")]
        text_enc,
        #[cfg(feature = "utf16")]
        enc_unset: be_u32(probe, 56) == 0,
    })
}

/// The header's offset-56 value for `enc` (v0.16, `utf16`).
#[cfg(feature = "utf16")]
pub fn enc_code(enc: crate::record::TextEnc) -> u32 {
    match enc {
        crate::record::TextEnc::Utf8 => 1,
        crate::record::TextEnc::Utf16le => 2,
        crate::record::TextEnc::Utf16be => 3,
    }
}

/// Build a fresh page-1 image: database header + empty
/// `sqlite_schema` leaf root (SPEC §9.1.1).
pub fn initial_page1(page_size: u32) -> Vec<u8> {
    let mut p = alloc::vec![0u8; page_size as usize];
    p[0..16].copy_from_slice(b"SQLite format 3\0");
    put_be_u16(
        &mut p,
        16,
        if page_size == 65536 {
            1
        } else {
            page_size as u16
        },
    );
    p[18] = 1; // legacy (rollback) write version
    p[19] = 1; // legacy read version
    p[20] = 0; // reserved bytes
    p[21] = 64;
    p[22] = 32;
    p[23] = 32;
    // Change counter (24) and version-valid-for (92) stay 0: the
    // pin's new file has no page 1 until its first commit, which
    // writes counter 1 (`finalise_page1` increments; #66).
    put_be_u32(&mut p, 28, 1); // size in pages
    put_be_u32(&mut p, 40, 0); // schema cookie
    // Schema format 4, UTF-8. With `utf16` (v0.16) both stay 0 as
    // in the pin's new file, until the first schema change sets
    // them (`commit`): a file that only got header writes (`PRAGMA
    // user_version`) may still choose its encoding.
    #[cfg(not(feature = "utf16"))]
    {
        put_be_u32(&mut p, 44, 4);
        put_be_u32(&mut p, 56, 1);
    }
    put_be_u32(&mut p, 96, PIN_VERSION_NUMBER);
    // B-tree leaf header at offset 100.
    p[100] = 0x0D;
    put_be_u16(&mut p, 103, 0); // cell count
    put_be_u16(
        &mut p,
        105,
        if page_size == 65536 {
            0
        } else {
            page_size as u16
        },
    ); // cell content start
    p
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitStage {
    /// No transaction is open.
    Idle,
    /// Transaction is open; pages are being dirtied, journal records
    /// are being appended. Commit has not begun.
    Writing,
    /// Commit: journal must be synced before any data page moves.
    SyncJournal,
    /// Commit: writing dirty page `next` of the dirty list.
    WritePages { next: usize },
    /// Commit: main file sync.
    SyncData,
    /// Commit: deleting the journal — the commit point.
    DeleteJournal,
    /// WAL-mode commit (v0.16, `wal`): appending dirty page `next`
    /// of the (page-sorted) dirty list as a frame; the last one is
    /// the commit frame — the commit point once it is on the file.
    #[cfg(feature = "wal")]
    WalFrames { next: usize },
    /// WAL-mode commit: syncing the log (`synchronous` FULL or
    /// EXTRA), then publishing the frames.
    #[cfg(feature = "wal")]
    WalSync,
}

/// A `PRAGMA wal_checkpoint` mode (v0.16, `wal`). hipp is the only
/// process on the file, so no checkpoint ever waits on a reader:
/// PASSIVE, FULL and RESTART all copy every committed frame (the
/// next write then restarts the log); TRUNCATE also empties the
/// `-wal` file.
#[cfg(feature = "wal")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checkpoint {
    Passive,
    Full,
    Restart,
    Truncate,
}

/// The WAL-related settings of one database (v0.16, `wal`).
#[cfg(feature = "wal")]
#[derive(Debug, Clone, Copy)]
pub struct WalCfg {
    /// The pin's safety level (`PRAGMA synchronous` + 1): 1 OFF (no
    /// syncs), 2 NORMAL (the log synced only by checkpoints), 3 FULL
    /// (the default; the log synced at every commit), 4 and above
    /// EXTRA (as FULL).
    pub sync: u8,
    /// Checkpoint after a commit leaves this many frames in the log
    /// (`PRAGMA wal_autocheckpoint`; 0: never).
    pub autocheckpoint: u32,
    /// `PRAGMA journal_size_limit` in bytes (-1: none).
    pub size_limit: i64,
}

#[cfg(feature = "wal")]
impl Default for WalCfg {
    fn default() -> WalCfg {
        WalCfg {
            sync: 3,
            autocheckpoint: crate::wal::DEFAULT_AUTOCHECKPOINT,
            size_limit: -1,
        }
    }
}

/// A rollback-journal mode (v0.17, `journal_modes`; `PRAGMA
/// journal_mode`), numbered as the pin's `PAGER_JOURNALMODE_*`. WAL is
/// `Pager::wal_mode`, not a value here.
#[cfg(feature = "journal_modes")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    /// The journal file is deleted when the transaction ends.
    Delete = 0,
    /// The journal's header is zeroed when the transaction ends.
    Persist = 1,
    // 2 is the pin's OFF, which its defensive shell (and so hipp)
    // never enters: `PRAGMA journal_mode = OFF` is a query.
    /// The journal file is truncated to zero bytes when the
    /// transaction ends.
    Truncate = 3,
    /// The journal is kept in memory: no crash recovery.
    Memory = 4,
}

#[cfg(feature = "journal_modes")]
impl JournalMode {
    /// The pin's name for the mode.
    pub fn name(self) -> &'static [u8] {
        match self {
            JournalMode::Delete => b"delete",
            JournalMode::Persist => b"persist",
            JournalMode::Truncate => b"truncate",
            JournalMode::Memory => b"memory",
        }
    }
}

/// Where a MEMORY-mode journal's savepoint area starts (v0.17,
/// `journal_modes`): offsets from here go to `MemJournal::sp`, so the
/// area needs no room reserved past the largest rollback journal.
#[cfg(feature = "journal_modes")]
const MEM_SP_BASE: u64 = 1 << 48;

/// A MEMORY-mode journal (v0.17, `journal_modes`): the rollback
/// journal and the savepoint area as two buffers, read and written
/// through the sidecar interface so replay is the file's code path.
/// It never fails: the pager reserves room before every write
/// (`Pager::mem_reserve`), and a read past the end reads zeros.
#[cfg(feature = "journal_modes")]
pub struct MemJournal<E> {
    j: Vec<u8>,
    sp: Vec<u8>,
    _e: core::marker::PhantomData<E>,
}

#[cfg(feature = "journal_modes")]
impl<E> MemJournal<E> {
    fn new() -> MemJournal<E> {
        MemJournal {
            j: Vec::new(),
            sp: Vec::new(),
            _e: core::marker::PhantomData,
        }
    }

    fn buf(&self, off: u64) -> (&Vec<u8>, usize) {
        if off >= MEM_SP_BASE {
            (&self.sp, (off - MEM_SP_BASE) as usize)
        } else {
            (&self.j, off as usize)
        }
    }

    fn buf_mut(&mut self, off: u64) -> (&mut Vec<u8>, usize) {
        if off >= MEM_SP_BASE {
            (&mut self.sp, (off - MEM_SP_BASE) as usize)
        } else {
            (&mut self.j, off as usize)
        }
    }

    /// Make room for `n` bytes at `off`, or fail (the caller's
    /// out-of-memory error).
    fn reserve(&mut self, off: u64, n: usize) -> bool {
        let (v, at) = self.buf_mut(off);
        let want = at.saturating_add(n);
        want <= v.len() || v.try_reserve(want - v.len()).is_ok()
    }
}

#[cfg(feature = "journal_modes")]
impl<E> SidecarFile for MemJournal<E> {
    type Error = E;
    fn existed(&self) -> bool {
        false
    }
    async fn len(&self) -> core::result::Result<u64, E> {
        Ok(self.j.len() as u64)
    }
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> core::result::Result<(), E> {
        let (v, at) = self.buf(offset);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = v.get(at + i).copied().unwrap_or(0);
        }
        Ok(())
    }
    async fn write_at(&mut self, offset: u64, buf: &[u8]) -> core::result::Result<(), E> {
        let (v, at) = self.buf_mut(offset);
        let end = at + buf.len();
        if v.len() < end {
            v.resize(end, 0);
        }
        if let Some(d) = v.get_mut(at..end) {
            d.copy_from_slice(buf);
        }
        Ok(())
    }
    async fn set_len(&mut self, len: u64) -> core::result::Result<(), E> {
        self.j.truncate(len as usize);
        Ok(())
    }
    async fn sync(&mut self) -> core::result::Result<(), E> {
        Ok(())
    }
    async fn delete(&mut self) -> core::result::Result<(), E> {
        self.j = Vec::new();
        self.sp = Vec::new();
        Ok(())
    }
}

/// A pager over its parts, with an empty cache. (A macro, not a
/// function: that cost the smaller profiles 180 B.)
macro_rules! assemble {
    (
        $storage:expr, $header:expr, $reserved_bytes:expr, $ptrmaps:expr, $sidecar:expr,
        $wal:expr, $cache_cap:expr, $nonce_seed:expr, $txn_arena:expr, $is_new:expr
    ) => {{
        #[cfg(feature = "journal_modes")]
        let memdb = $storage.is_memory();
        let frames = (0..$cache_cap)
            .map(|_| Frame {
                #[cfg(any(feature = "write", feature = "indexes"))]
                skip: false,
                page: 0,
                data: alloc::vec![0u8; $header.page_size as usize],
                dirty: false,
                clock_ref: true,
            })
            .collect();
        Pager {
            storage: $storage,
            header: $header,
            reserved_bytes: $reserved_bytes,
            ptrmaps: $ptrmaps,
            #[cfg(feature = "autovacuum")]
            av_mode: if $ptrmaps { $header.auto_vacuum } else { 0 },
            frames,
            cache_cap: $cache_cap,
            sidecar: $sidecar,
            stage: $crate::pager::CommitStage::Idle,
            spilled: false,
            txn_header: None,
            orig_page_count: $header.page_count,
            #[cfg(any(feature = "write", feature = "indexes"))]
            kept: Vec::new(),
            #[cfg(any(feature = "write", feature = "indexes"))]
            kept_max: 0,
            dirty: Vec::new(),
            journaled: Vec::new(),
            journal_len: 0,
            nonce: 0,
            nonce_counter: 0,
            nonce_seed: $nonce_seed,
            txn_arena: $txn_arena,
            #[cfg(feature = "sql")]
            created: $is_new,
            #[cfg(feature = "sql")]
            layout_fixed: false,
            #[cfg(feature = "sql")]
            unborn: false,
            #[cfg(feature = "utf16")]
            schema_changed: false,
            #[cfg(feature = "sql")]
            sp: AVec::new(),
            #[cfg(feature = "sql")]
            sub: AVec::new(),
            #[cfg(feature = "sql")]
            sub_off: 0,
            #[cfg(feature = "without_rowid")]
            wr: crate::wr::WrState::default(),
            #[cfg(feature = "fts5")]
            txn_gen: 0,
            #[cfg(feature = "wal")]
            wal: $wal,
            #[cfg(feature = "wal")]
            wal_cfg: $crate::pager::WalCfg::default(),
            #[cfg(feature = "wal")]
            sp_file: false,
            #[cfg(feature = "wal")]
            touched: false,
            #[cfg(feature = "wal")]
            wal_fresh: false,
            #[cfg(feature = "attach")]
            super_name: None,
            #[cfg(feature = "attach")]
            hold: false,
            #[cfg(feature = "journal_modes")]
            jmode: if memdb {
                $crate::pager::JournalMode::Memory
            } else {
                $crate::pager::JournalMode::Delete
            },
            #[cfg(feature = "journal_modes")]
            mem_j: None,
            #[cfg(feature = "journal_modes")]
            exclusive: false,
            #[cfg(feature = "journal_modes")]
            kept_len: 0,
            #[cfg(feature = "sql")]
            max_pages: $crate::pager::MAX_PAGE_COUNT,
            #[cfg(feature = "sql")]
            secure_delete: 0,
            #[cfg(feature = "sql")]
            query_only: false,
            #[cfg(feature = "sql")]
            data_version: 1,
            #[cfg(feature = "locking")]
            share: $crate::pager::share::Share::default(),
        }
    }};
}

// (Below the macro it uses.)
#[cfg(feature = "locking")]
pub mod share;

/// Roll back the hot journal `$sidecar`, or delete it unplayed when
/// its multi-database commit completed: whether it was played. (A
/// macro: one more future around it cost the smaller profiles 300 B.)
#[cfg(feature = "sql")]
macro_rules! roll_back_hot {
    ($storage:expr, $sidecar:expr, $jlen:expr) => {{
        let sup = read_super($sidecar, $jlen).await?;
        let hot = match &sup {
            None => true,
            Some(n) => $storage
                .open_named(n.as_slice())
                .await
                .map_err(Error::Storage)?
                .is_none_or(|f| f.existed()),
        };
        if !hot {
            $sidecar.delete().await.map_err(Error::Storage)?;
        }
        let recovered = hot && replay_journal($storage, $sidecar, $jlen).await?;
        if recovered && let Some(n) = &sup {
            del_super($storage, n.as_slice()).await?;
        }
        recovered
    }};
}

/// The journal file a pager method reads and writes (v0.17,
/// `journal_modes`): the MEMORY-mode buffer while there is one, else
/// the rollback-journal sidecar. Expands to field accesses, so the
/// frames can be borrowed alongside.
#[cfg(feature = "sql")]
macro_rules! jfile {
    ($p:ident) => {{
        #[cfg(feature = "journal_modes")]
        {
            match $p.mem_j.as_mut() {
                Some(m) => JFile::Mem(m),
                None => JFile::Disk($p.sidecar.as_mut().ok_or(Error::OperationInFlight)?),
            }
        }
        #[cfg(not(feature = "journal_modes"))]
        {
            JFile::Disk($p.sidecar.as_mut().expect("sidecar from open"))
        }
    }};
}

/// See `jfile!`.
/// One journal call: through `JFile` with `journal_modes`, straight
/// to the sidecar without it (no wrapper state machine in tiny).
macro_rules! jcall {
    ($p:ident . $m:ident ( $($a:expr),* )) => {{
        #[cfg(feature = "journal_modes")]
        {
            jfile!($p).$m($($a),*).await?
        }
        #[cfg(not(feature = "journal_modes"))]
        {
            $p.sidecar
                .as_mut()
                .expect("sidecar from open")
                .$m($($a),*)
                .await
                .map_err(Error::Storage)?
        }
    }};
}

/// End the transaction's journal: `Pager::end_journal` with
/// `journal_modes`, a plain delete without it.
macro_rules! end_journal {
    ($p:ident) => {{
        #[cfg(feature = "journal_modes")]
        {
            $p.end_journal().await
        }
        #[cfg(not(feature = "journal_modes"))]
        {
            $p.sidecar
                .as_mut()
                .expect("sidecar from open")
                .delete()
                .await
                .map_err(Error::Storage)
        }
    }};
}

#[cfg(feature = "sql")]
enum JFile<'a, F: SidecarFile> {
    Disk(&'a mut F),
    #[cfg(feature = "journal_modes")]
    Mem(&'a mut MemJournal<F::Error>),
}

#[cfg(feature = "sql")]
impl<F: SidecarFile> JFile<'_, F> {
    async fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<(), F::Error> {
        match self {
            JFile::Disk(f) => f.write_at(off, buf).await.map_err(Error::Storage),
            #[cfg(feature = "journal_modes")]
            JFile::Mem(m) => {
                if !m.reserve(off, buf.len()) {
                    return Err(Error::ArenaExhausted {
                        scope: crate::error::Scope::Transaction,
                        needed: buf.len().into(),
                    });
                }
                m.write_at(off, buf).await.map_err(Error::Storage)
            }
        }
    }
    #[cfg(feature = "sql")]
    async fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), F::Error> {
        match self {
            JFile::Disk(f) => f.read_at(off, buf).await.map_err(Error::Storage),
            #[cfg(feature = "journal_modes")]
            JFile::Mem(m) => m.read_at(off, buf).await.map_err(Error::Storage),
        }
    }
    async fn sync(&mut self) -> Result<(), F::Error> {
        match self {
            JFile::Disk(f) => f.sync().await.map_err(Error::Storage),
            #[cfg(feature = "journal_modes")]
            JFile::Mem(_) => Ok(()),
        }
    }
    #[cfg(any(feature = "attach", feature = "journal_modes"))]
    async fn len(&mut self) -> Result<u64, F::Error> {
        match self {
            JFile::Disk(f) => f.len().await.map_err(Error::Storage),
            #[cfg(feature = "journal_modes")]
            JFile::Mem(m) => m.len().await.map_err(Error::Storage),
        }
    }
    #[cfg(feature = "attach")]
    async fn set_len(&mut self, n: u64) -> Result<(), F::Error> {
        match self {
            JFile::Disk(f) => f.set_len(n).await.map_err(Error::Storage),
            #[cfg(feature = "journal_modes")]
            JFile::Mem(m) => m.set_len(n).await.map_err(Error::Storage),
        }
    }
}

struct Frame {
    page: u32,
    data: Vec<u8>,
    dirty: bool,
    clock_ref: bool,
    /// A dirty page freed since it was last written to, whose bytes no
    /// commit needs (the pin's `PGHDR_DONT_WRITE`).
    #[cfg(any(feature = "write", feature = "indexes"))]
    skip: bool,
}

/// One savepoint level (v0.16, `sql`): a named `SAVEPOINT`, or
/// the anonymous statement savepoint a write statement inside a
/// transaction runs under (so a failed statement undoes only
/// itself, as on the pin).
#[cfg(feature = "sql")]
struct SpMark {
    /// The savepoint's name as written (dequoted); `None` for a
    /// statement savepoint.
    name: Option<AVec<u8>>,
    /// The savepoint opened the transaction (`SAVEPOINT` outside
    /// `BEGIN`): releasing it commits.
    starts_txn: bool,
    /// Sub-journal length when the savepoint opened: the records
    /// from here on undo what happened since.
    sub_len: usize,
    /// The header as it stood when the savepoint opened.
    header: DbHeader,
}

/// One sub-journal record (v0.16, `sql`): `page`'s image as it was
/// when it was first changed after the then-newest savepoint, at
/// sidecar offset `off`. A page the transaction had not touched
/// yet points at its rollback-journal record's image; any other
/// was copied into the journal file's savepoint area
/// (`Pager::sp_area`), past the largest rollback journal the
/// transaction can write, so recovery never reaches it (it stops
/// at the zero record in between, as the pin's does).
#[cfg(feature = "sql")]
struct SubRec {
    page: u32,
    off: u64,
}

pub struct Pager<S: Storage> {
    storage: S,
    header: DbHeader,
    reserved_bytes: u8,
    /// The file is an auto-vacuum database (header offset 52
    /// non-zero; v0.16 review fix, ungated): it carries pointer-map
    /// pages hipp does not maintain, so every write is refused
    /// (`Error::AutoVacuumUnsupported`) — before, writes left the
    /// maps stale and the pin then found the file corrupt.
    ptrmaps: bool,
    /// The auto-vacuum mode as the connection knows it (v0.16,
    /// `autovacuum`; the pin's in-memory `autoVacuum` /
    /// `incrVacuum`): set by `PRAGMA auto_vacuum` on an empty
    /// database it survives a ROLLBACK, and the next write puts it
    /// back into the header, as the pin's does.
    #[cfg(feature = "autovacuum")]
    av_mode: u8,
    frames: Vec<Frame>,
    cache_cap: usize,
    sidecar: Option<S::Sidecar>,
    stage: CommitStage,
    /// A dirty frame was spilled to the main file mid-transaction
    /// to free a cache slot (v0.5; see `spill_one`). While set, a
    /// rollback must replay the journal — the cheap
    /// nothing-has-moved path no longer holds.
    spilled: bool,
    /// Header snapshot taken when the write txn opens (v0.2): a
    /// rollback from the `Writing` stage restores schema cookie,
    /// freelist and page count in memory too, not just via the
    /// journal image on disk. (The commit-begun rollback path
    /// re-reads the header from page 1 instead.)
    txn_header: Option<DbHeader>,
    orig_page_count: u32,
    /// The freelist leaves this transaction freed, a bit each, for the
    /// pages up to `kept_max` (0: none freed yet): the pin's
    /// `pHasContent`. Such a page comes back from `alloc_page` with its
    /// old bytes; any other leaf comes back zeroed.
    #[cfg(any(feature = "write", feature = "indexes"))]
    kept: Vec<u8>,
    #[cfg(any(feature = "write", feature = "indexes"))]
    kept_max: u32,
    dirty: Vec<u32>,
    journaled: Vec<u32>,
    journal_len: u64,
    nonce: u32,
    nonce_counter: u64,
    nonce_seed: u64,
    pub txn_arena: Arena,
    /// This open created the file (v0.16, `sql`): until its first
    /// commit the database is "empty" in the pin's sense, so
    /// `PRAGMA page_size` may still change.
    #[cfg(feature = "sql")]
    created: bool,
    /// A write transaction has begun since the open (v0.16, `sql`):
    /// the pin's `BTS_PAGESIZE_FIXED`, which a ROLLBACK does not
    /// clear — the page size, encoding and auto-vacuum mode of an
    /// empty database are fixed from then on.
    #[cfg(feature = "sql")]
    layout_fixed: bool,
    /// A `BEGIN IMMEDIATE` on a never-committed file is open (v0.17,
    /// #66, `begin_unborn`).
    #[cfg(feature = "sql")]
    unborn: bool,
    /// A schema change has been made since the open (v0.16, `utf16`;
    /// a ROLLBACK does not clear it): as on the pin, the text
    /// encoding is fixed from then on, though a file that only got
    /// header writes may still choose it.
    #[cfg(feature = "utf16")]
    schema_changed: bool,
    /// Open savepoints, oldest first (v0.16, `sql`).
    #[cfg(feature = "sql")]
    sp: AVec<SpMark>,
    /// The savepoint sub-journal (v0.16, `sql`): page images to
    /// restore on `ROLLBACK TO`, in the order they were recorded.
    /// It lives in memory; the rollback journal alone keeps crash
    /// recovery exact (a crash undoes the whole transaction).
    #[cfg(feature = "sql")]
    sub: AVec<SubRec>,
    /// The next free offset of the savepoint area (0: not placed
    /// yet in this transaction; see `SubRec`).
    #[cfg(feature = "sql")]
    sub_off: u64,
    /// The WITHOUT ROWID trees' layouts and the statement's row
    /// handles (v0.16, `without_rowid`; see `crate::wr`).
    #[cfg(feature = "without_rowid")]
    pub wr: crate::wr::WrState,
    /// Rollbacks so far (v0.16, `fts5`): a full-text table's pending
    /// terms belong to the transaction they were written in.
    #[cfg(feature = "fts5")]
    pub txn_gen: u64,
    /// The write-ahead log, while the database is in WAL mode
    /// (v0.16, `wal`).
    #[cfg(feature = "wal")]
    wal: Option<crate::wal::Wal<S::Sidecar>>,
    /// The WAL settings (v0.16, `wal`).
    #[cfg(feature = "wal")]
    pub wal_cfg: WalCfg,
    /// In WAL mode the savepoint area lives in the journal file
    /// (v0.16, `wal`): set once this transaction wrote there, so the
    /// file is deleted when it ends.
    #[cfg(feature = "wal")]
    sp_file: bool,
    /// A page has been read since `clear_touched` (v0.16, `wal`:
    /// the pin refuses a checkpoint inside a transaction that has
    /// read the database).
    #[cfg(feature = "wal")]
    touched: bool,
    /// WAL mode was entered and no page has been read since (v0.16,
    /// `wal`): the pin has not opened its log yet, and its first
    /// checkpoint opens it with a read transaction.
    #[cfg(feature = "wal")]
    wal_fresh: bool,
    /// The super-journal this commit's journal points at (v0.16,
    /// `attach`; `commit_phase_one`): written at the journal's end
    /// before it is synced.
    #[cfg(feature = "attach")]
    super_name: Option<AVec<u8>>,
    /// Stop the commit before the journal is deleted (v0.16,
    /// `attach`: phase one of a multi-database commit).
    #[cfg(feature = "attach")]
    hold: bool,
    /// The rollback-journal mode (v0.17, `journal_modes`).
    #[cfg(feature = "journal_modes")]
    jmode: JournalMode,
    /// MEMORY mode's journal (v0.17, `journal_modes`): `Some` while a
    /// file database is in MEMORY mode.
    #[cfg(feature = "journal_modes")]
    mem_j: Option<MemJournal<S::Error>>,
    /// `PRAGMA locking_mode = EXCLUSIVE` (v0.17, `journal_modes`): a
    /// DELETE-mode journal is kept with a zeroed header, as PERSIST
    /// keeps it (the pin's `pager_end_transaction`).
    #[cfg(feature = "journal_modes")]
    exclusive: bool,
    /// A kept journal's length when this transaction began (v0.17,
    /// `journal_modes`): older records may lie past this one's end.
    #[cfg(feature = "journal_modes")]
    kept_len: u64,
    /// `PRAGMA max_page_count` (v0.17, `sql`): growing the file past
    /// it is the pin's "database or disk is full".
    #[cfg(feature = "sql")]
    pub max_pages: u32,
    /// `PRAGMA secure_delete` (v0.17, `sql`): 0 off, 1 on, 2 FAST.
    /// Non-zero zeroes a page as it is freed.
    #[cfg(feature = "sql")]
    pub secure_delete: u8,
    /// `PRAGMA query_only` (v0.17, `sql`): no write transaction
    /// begins (the pin's "attempt to write a readonly database").
    #[cfg(feature = "sql")]
    pub query_only: bool,
    /// `PRAGMA data_version` (v0.17, `sql`): the pin's counter, which
    /// moves when the pager resets its cache (on entering WAL mode,
    /// and with `locking` when another connection has committed).
    #[cfg(feature = "sql")]
    pub data_version: u32,
    /// The locks that let other connections use the file (`locking`).
    #[cfg(feature = "locking")]
    pub share: share::Share,
}

impl<S: Storage> Pager<S> {
    /// Usable bytes per page (page size minus reserved bytes).
    pub fn usable(&self) -> u32 {
        self.page_size() - u32::from(self.reserved_bytes)
    }

    pub fn page_size(&self) -> u32 {
        self.header.page_size
    }
    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }
    pub fn schema_cookie(&self) -> u32 {
        self.header.schema_cookie
    }
    pub fn stage(&self) -> CommitStage {
        self.stage
    }
    pub fn in_txn(&self) -> bool {
        self.stage != CommitStage::Idle
    }
    pub fn in_commit(&self) -> bool {
        !matches!(self.stage, CommitStage::Idle | CommitStage::Writing)
    }
    pub fn into_storage(self) -> S {
        self.storage
    }
    pub fn storage(&self) -> &S {
        &self.storage
    }

    /// Open (or create) the database on `storage`. Handles header
    /// validation and hot-journal recovery (SPEC §5.2/§5.3).
    /// Returns the pager plus whether the file was created new.
    pub async fn open(
        mut storage: S,
        cache_cap: usize,
        new_page_size: u32,
        nonce_seed: u64,
        txn_arena: Arena,
    ) -> Result<(Pager<S>, bool), S::Error> {
        #[cfg(feature = "locking")]
        if let Some(l) = storage.locks() {
            return share::boxed(Pager::open_shared(
                storage,
                l,
                cache_cap,
                new_page_size,
                nonce_seed,
                txn_arena,
            ))
            .await;
        }
        let file_len = storage.len().await.map_err(Error::Storage)?;
        let mut is_new = false;
        // Without `wal`, a non-empty log beside the file is refused
        // whatever page 1 says (v0.16 review fix: it was read stale,
        // and written under the log's frames): the pin opens such a
        // database in WAL mode, so its committed pages may be in the
        // log (`Storage::log_beside`).
        #[cfg(not(feature = "wal"))]
        if storage.log_beside() {
            return Err(Error::WalUnsupported);
        }
        // A log beside an empty database belongs to no database: the
        // pin deletes it (v0.16, `wal`).
        #[cfg(feature = "wal")]
        if file_len == 0 {
            let mut w = storage
                .sidecar(Sidecar::Wal)
                .await
                .map_err(Error::Storage)?;
            if w.existed() {
                w.delete().await.map_err(Error::Storage)?;
            }
        }
        if file_len == 0 {
            // Create-new: header + empty schema leaf, then a sync.
            // A crash here leaves a zero/garbage file that fails
            // validation on next open — never a torn database.
            let img = initial_page1(new_page_size);
            storage.write_at(0, &img).await.map_err(Error::Storage)?;
            storage.sync().await.map_err(Error::Storage)?;
            is_new = true;
        }
        let mut probe = [0u8; 100];
        let file_len = storage.len().await.map_err(Error::Storage)?;
        if file_len < 100 {
            return Err(Error::TruncatedHeader);
        }
        storage
            .read_at(0, &mut probe)
            .await
            .map_err(Error::Storage)?;
        let mut header = parse_db_header::<S::Error>(&probe, file_len)?;
        #[cfg(not(feature = "wal"))]
        let reserved_bytes = probe[20];

        // Hot-journal recovery: a journal that exists, is well-formed
        // (magic), and holds checksummed records is rolled back
        // before the first read (SPEC §5.3.4).
        let mut sidecar = storage
            .sidecar(Sidecar::RollbackJournal)
            .await
            .map_err(Error::Storage)?;
        let jlen = sidecar.len().await.map_err(Error::Storage)?;
        if sidecar.existed() && jlen > 0 {
            // A journal pointing at a super-journal that is gone
            // belongs to a multi-database commit that completed: it
            // is not hot, and is deleted unplayed (the pin's
            // `pager_playback` / `pager_end_transaction`). One whose
            // super-journal is still there is rolled back, and the
            // super-journal deleted once no journal names it (v0.16,
            // `sql`; below it every hot journal is rolled back).
            #[cfg(feature = "sql")]
            let recovered = roll_back_hot!(&mut storage, &mut sidecar, jlen);
            #[cfg(not(feature = "sql"))]
            let recovered = replay_journal(&mut storage, &mut sidecar, jlen).await?;
            if recovered {
                // Header fields may have been rolled back too.
                storage
                    .read_at(0, &mut probe)
                    .await
                    .map_err(Error::Storage)?;
                let fl = storage.len().await.map_err(Error::Storage)?;
                header = parse_db_header::<S::Error>(&probe, fl)?;
            }
        }
        // WAL mode (v0.16, `wal`): the committed frames of the log
        // replace their pages, page 1's header included.
        #[cfg(feature = "wal")]
        let wal = open_wal(&mut storage, &mut probe, &mut header).await?;
        #[cfg(feature = "wal")]
        let reserved_bytes = probe[20];
        #[cfg(feature = "wal")]
        let in_log = wal.as_ref().is_some_and(|w| w.mx_frame > 0);
        #[cfg(not(feature = "wal"))]
        let in_log = false;
        let ptrmaps = probe[52..56] != [0; 4];
        // A header that claims more pages than the file holds is
        // the pin's "malformed" (v0.16, `sql`: hipp read past the
        // end as empty pages, which integrity_check reported).
        #[cfg(feature = "sql")]
        let fl = storage.len().await.map_err(Error::Storage)?;
        #[cfg(feature = "sql")]
        if !in_log && u64::from(header.page_count) > fl.div_ceil(u64::from(header.page_size)) {
            return Err(Error::CorruptPage { page: 1.into() });
        }
        let _ = in_log;

        Ok((
            assemble!(
                storage,
                header,
                reserved_bytes,
                ptrmaps,
                Some(sidecar),
                wal,
                cache_cap,
                nonce_seed,
                txn_arena,
                is_new
            ),
            is_new,
        ))
    }

    fn check_page(&self, page: u32) -> Result<(), S::Error> {
        if page == 0 || page > self.header.page_count {
            return Err(Error::PageOutOfRange { page: page.into() });
        }
        Ok(())
    }

    fn find_frame(&self, page: u32) -> Option<usize> {
        self.frames.iter().position(|f| f.page == page)
    }

    /// Load `page` into the cache (evicting by CLOCK if needed) and
    /// return its frame index. Frames are addressed by index, never
    /// by pointer, so pins survive everything (SPEC §5.2).
    pub async fn load(&mut self, page: u32) -> Result<usize, S::Error> {
        // Every statement opens its read transaction itself
        // (`share::enter`); this is for a read outside one.
        #[cfg(feature = "locking")]
        if !self.reading() {
            share::boxed(self.enter(share::Access::Read)).await?;
        }
        self.check_page(page)?;
        #[cfg(feature = "wal")]
        {
            self.touched = true;
            self.wal_fresh = false;
        }
        if let Some(i) = self.find_frame(page) {
            self.frames[i].clock_ref = true;
            return Ok(i);
        }
        // Pick a victim: empty first, then CLOCK over clean frames.
        let victim = {
            let mut chosen = None;
            if let Some(i) = self.frames.iter().position(|f| f.page == 0) {
                chosen = Some(i);
            } else {
                for _ in 0..2 * self.frames.len() {
                    let i = self
                        .frames
                        .iter()
                        .position(|f| !f.dirty)
                        .unwrap_or(usize::MAX);
                    if i == usize::MAX {
                        break;
                    }
                    if self.frames[i].clock_ref {
                        self.frames[i].clock_ref = false;
                    } else {
                        chosen = Some(i);
                        break;
                    }
                }
            }
            chosen
        };
        let vi = match victim {
            Some(i) => i,
            None => match self.spill_one().await? {
                Some(i) => i,
                None => return Err(Error::CacheExhausted),
            },
        };
        let ps = self.header.page_size as usize;
        let off = u64::from(page - 1) * ps as u64;
        // In WAL mode (v0.16, `wal`) a page with a frame in the log
        // is read from its newest one.
        #[cfg(feature = "wal")]
        let from_log = match self.wal.as_ref() {
            Some(w) => match w.lookup(page) {
                Some(fr) => {
                    w.read_page(fr, &mut self.frames[vi].data).await?;
                    true
                }
                None => false,
            },
            None => false,
        };
        #[cfg(not(feature = "wal"))]
        let from_log = false;
        #[cfg(feature = "locking")]
        let from_log = from_log || self.virgin_page(page, vi);
        // Disjoint field borrows (frames vs storage): the read lands
        // directly in the frame — no copy, no allocation (SPEC §5.2).
        if !from_log {
            self.storage
                .read_at(off, &mut self.frames[vi].data)
                .await
                .map_err(Error::Storage)?;
        }
        self.frames[vi].page = page;
        self.frames[vi].dirty = false;
        #[cfg(any(feature = "write", feature = "indexes"))]
        {
            self.frames[vi].skip = false;
        }
        self.frames[vi].clock_ref = true;
        Ok(vi)
    }

    /// Spill one dirty frame to the main file to free a cache
    /// slot (SPEC §5.2's spill, landed in v0.5): the page's
    /// original is already in the rollback journal, so writing
    /// its current image early is exactly SQLite's protocol —
    /// a crash is recovered from the journal, a rollback replays
    /// it, and commit writes the final image regardless. The
    /// page stays in the dirty list; only the frame is released.
    /// Returns the freed frame index, or None when no frame is
    /// dirty (the cache is genuinely exhausted).
    async fn spill_one(&mut self) -> Result<Option<usize>, S::Error> {
        let Some(i) = self.frames.iter().position(|f| f.dirty) else {
            return Ok(None);
        };
        let page = self.frames[i].page;
        // In WAL mode (v0.16, `wal`) the page goes to the log as a
        // frame of the open transaction (no commit marker), as the
        // pin spills: the database file never changes outside a
        // checkpoint.
        #[cfg(feature = "wal")]
        if self.wal.is_some() {
            let rand = self.rand64();
            let sync = self.wal_cfg.sync >= 3;
            if let Some(w) = self.wal.as_mut() {
                w.append(page, &self.frames[i].data, 0, rand, sync).await?;
            }
            self.frames[i].dirty = false;
            return Ok(Some(i));
        }
        // Readers of the file keep a page from being spilled: the
        // cache grows instead, as the pin's does.
        #[cfg(feature = "locking")]
        if !self.may_spill() {
            return self.grow_pool().map(Some);
        }
        let off = u64::from(page - 1) * u64::from(self.header.page_size);
        self.storage
            .write_at(off, &self.frames[i].data)
            .await
            .map_err(Error::Storage)?;
        self.frames[i].dirty = false;
        self.spilled = true;
        #[cfg(feature = "locking")]
        self.note_spill(page);
        Ok(Some(i))
    }

    /// Frame access after `load` (no I/O).
    pub fn frame_data(&self, idx: usize) -> &[u8] {
        &self.frames[idx].data
    }
    pub fn frame_data_mut(&mut self, idx: usize) -> &mut [u8] {
        &mut self.frames[idx].data
    }
    pub fn frame_page(&self, idx: usize) -> u32 {
        self.frames[idx].page
    }

    /// The sync, storage-free view of the page cache the VM reads
    /// through (ADR 0005 Stage 2, `vm`; `PagerCore`).
    #[cfg(feature = "vm")]
    pub(crate) fn vm_core(&mut self) -> PagerCore<'_> {
        PagerCore {
            page_count: self.header.page_count,
            usable: self.usable(),
            enc: self.text_enc(),
            frames: self.frames.as_mut_slice(),
            #[cfg(feature = "wal")]
            touched: &mut self.touched,
            #[cfg(feature = "wal")]
            wal_fresh: &mut self.wal_fresh,
        }
    }

    /// Do the I/O a VM opcode is waiting for (ADR 0005 Stage 2,
    /// `vm`): load the page it missed, or spill a dirty frame to
    /// make room. Any frame may be the victim: the pages the opcode
    /// read before its miss are copied into its `Held` set
    /// (`PagerCore::get`). Dropping the future part-way leaves
    /// nothing the VM depends on: the opcode runs again and asks
    /// again.
    #[cfg(feature = "vm")]
    pub(crate) async fn vm_service(&mut self, io: Io) -> Result<(), S::Error> {
        match io {
            Io::Read(page) => self.load(page).await.map(|_| ()),
            Io::Spill => match self.spill_one().await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(Error::CacheExhausted),
                Err(e) => Err(e),
            },
        }
    }

    /// Begin the (single, autocommit) write transaction if none is
    /// open: open the journal sidecar and write its header sector.
    pub async fn begin_write(&mut self) -> Result<(), S::Error> {
        if self.reserved_bytes != 0 {
            return Err(Error::ReservedBytesUnsupported);
        }
        // Without `autovacuum` an auto-vacuum file is never written
        // (v0.16; with it the pointer maps are kept: `crate::autovac`).
        #[cfg(not(feature = "autovacuum"))]
        if self.ptrmaps {
            return Err(Error::AutoVacuumUnsupported);
        }
        match self.stage {
            CommitStage::Idle => {}
            CommitStage::Writing => return Ok(()),
            _ => return Err(Error::OperationInFlight),
        }
        // `PRAGMA query_only` (v0.17, `sql`), or a read-only file.
        #[cfg(feature = "sql")]
        if self.query_only || self.storage.read_only() {
            return Err(Error::Schema {
                kind: crate::error::SchemaKind::ReadOnlyDatabase,
            });
        }
        #[cfg(feature = "locking")]
        if self.shared() {
            share::boxed(self.lock_write()).await?;
        }
        // Charge the transaction arena for per-txn bookkeeping
        // (dirty/journal lists sized by the page pool) — this is the
        // A9 enforcement point for the transaction scope (SPEC
        // §7.5.4): it fails before anything is written anywhere.
        self.txn_arena.charge(self.cache_cap * 4 + 64)?;
        #[cfg(feature = "sql")]
        {
            self.layout_fixed = true;
        }
        // Fresh nonce per transaction (SPEC §5.3; R2's entropy note:
        // the seed is Config-supplied; targets with real entropy
        // should seed it — a counter mix is the documented floor).
        self.nonce_counter += 1;
        let mut x = self.nonce_seed ^ self.nonce_counter.wrapping_mul(0x9e37_79b1_85eb_ca87);
        x ^= x >> 33;
        self.nonce = (x as u32) | 1;
        #[cfg(any(feature = "write", feature = "indexes"))]
        {
            self.kept_max = 0;
        }
        self.orig_page_count = self.header.page_count;
        // Nothing on file yet: page 1 has no original.
        #[cfg(feature = "locking")]
        if self.share.virgin {
            self.orig_page_count = 0;
        }
        // WAL mode (v0.16, `wal`): no rollback journal — the log's
        // frames past the last commit frame are the transaction.
        #[cfg(feature = "wal")]
        if self.wal.is_some() {
            self.txn_header = Some(self.header);
            self.stage = CommitStage::Writing;
            #[cfg(feature = "locking")]
            self.note_stage();
            return Ok(());
        }
        // Journal header sector: magic, page-count = -1 (single
        // segment, "to end of file"), nonce, original size, sector
        // size, page size; zero-padded to one sector.
        let mut hdr = [0u8; SECTOR_SIZE as usize];
        hdr[0..8].copy_from_slice(&JOURNAL_MAGIC);
        put_be_u32(&mut hdr, 8, u32::MAX);
        put_be_u32(&mut hdr, 12, self.nonce);
        put_be_u32(&mut hdr, 16, self.orig_page_count);
        put_be_u32(&mut hdr, 20, SECTOR_SIZE);
        put_be_u32(&mut hdr, 24, self.header.page_size);
        #[cfg(feature = "journal_modes")]
        let kept = self.keeps_journal();
        jcall!(self.write_at(0, &hdr));
        // A kept journal (PERSIST, or EXCLUSIVE locking; v0.17,
        // `journal_modes`) may hold an older transaction's records past
        // this one's: a zero page number ends replay before them
        // (written only over such bytes, so the file does not grow).
        #[cfg(feature = "journal_modes")]
        {
            let mut jf = jfile!(self);
            self.kept_len = if kept { jf.len().await? } else { 0 };
            if self.kept_len >= u64::from(SECTOR_SIZE) + 4 {
                jf.write_at(u64::from(SECTOR_SIZE), &[0u8; 4]).await?;
            }
        }
        self.journal_len = u64::from(SECTOR_SIZE);
        self.txn_header = Some(self.header);
        self.stage = CommitStage::Writing;
        #[cfg(feature = "locking")]
        self.note_stage();
        Ok(())
    }

    /// Ensure `page`'s original image is in the journal (appending a
    /// record if this transaction has not journaled it yet).
    async fn journal_original(&mut self, page: u32, frame_idx: usize) -> Result<(), S::Error> {
        // A page past the original size has no original: recovery
        // truncates it away. (v0.16 fix, ungated: a page this
        // transaction allocated, spilled and then changed again
        // was journaled, and replay stops at such a record — the
        // records after it were lost to a crash.)
        if self.journaled.contains(&page) || page > self.orig_page_count {
            return Ok(());
        }
        // WAL mode keeps no rollback journal (v0.16, `wal`).
        #[cfg(feature = "wal")]
        if self.wal.is_some() {
            return Ok(());
        }
        #[cfg(feature = "journal_modes")]
        let kept = self.kept_len;
        let ps = self.header.page_size as usize;
        let cksum = journal_checksum(self.nonce, &self.frames[frame_idx].data);
        let mut tail = [0u8; 8];
        put_be_u32(&mut tail, 0, page);
        let off = self.journal_len;
        #[cfg(feature = "journal_modes")]
        let mut jf = jfile!(self);
        #[cfg(not(feature = "journal_modes"))]
        let jf = self.sidecar.as_mut().expect("sidecar from open");
        // `JFile` maps its errors; a bare sidecar's need mapping.
        #[cfg(feature = "journal_modes")]
        macro_rules! w {
            ($e:expr) => {
                $e.await?
            };
        }
        #[cfg(not(feature = "journal_modes"))]
        macro_rules! w {
            ($e:expr) => {
                $e.await.map_err(Error::Storage)?
            };
        }
        w!(jf.write_at(off, &tail[0..4]));
        // Write the page image directly from the frame (disjoint
        // field borrows).
        let img_ptr: &[u8] = &self.frames[frame_idx].data;
        w!(jf.write_at(off + 4, img_ptr));
        put_be_u32(&mut tail, 0, cksum);
        w!(jf.write_at(off + 4 + ps as u64, &tail[0..4]));
        // The kept journal's end marker (see `begin_write`).
        #[cfg(feature = "journal_modes")]
        if kept >= off + 12 + ps as u64 {
            w!(jf.write_at(off + 8 + ps as u64, &[0u8; 4]));
        }
        self.journal_len = off + 8 + ps as u64;
        self.journaled.push(page);
        Ok(())
    }

    /// Mark `page` dirty for this transaction, journalling its
    /// original image first (SPEC §5.3.1). Returns the frame index.
    pub async fn dirty_page(&mut self, page: u32) -> Result<usize, S::Error> {
        self.begin_write().await?;
        let idx = self.load(page).await?;
        #[cfg(feature = "sql")]
        self.sp_note(page, idx).await?;
        #[cfg(any(feature = "write", feature = "indexes"))]
        {
            self.frames[idx].skip = false;
        }
        if !self.frames[idx].dirty {
            self.journal_original(page, idx).await?;
            self.frames[idx].dirty = true;
            self.dirty.push(page);
        }
        Ok(idx)
    }

    /// Maximum leaf page numbers one freelist trunk page holds
    /// (SQFMT §1.3.8): the array starts at offset 8, 4 bytes each.
    fn trunk_capacity(&self) -> u32 {
        (self.usable() - 8) / 4
    }

    /// Whether freed bytes are zeroed (`PRAGMA secure_delete` ON or
    /// FAST).
    pub(crate) fn wipes(&self) -> bool {
        #[cfg(feature = "sql")]
        return self.secure_delete != 0;
        #[cfg(not(feature = "sql"))]
        false
    }

    /// Whether the file has pointer maps (auto-vacuum).
    pub(crate) fn maps(&self) -> bool {
        #[cfg(feature = "autovacuum")]
        return self.ptrmaps;
        #[cfg(not(feature = "autovacuum"))]
        false
    }

    /// Allocate a page: pop the freelist first (consuming foreign
    /// freelist pages correctly), else grow the file (SPEC §5.4).
    /// The returned frame is dirty; a page new to the file is NOT
    /// journaled (it has no original; rollback truncates it away).
    ///
    /// Of the first trunk's leaves the one nearest to `near` is taken
    /// (0: the first), as the pin's `allocateBtreePage` does, and the
    /// last takes its slot. The frame is zeroed unless the pin's would
    /// not be (a trunk page, or a leaf freed by this transaction): the
    /// caller writes a header and does not count on the rest.
    ///
    /// Freelist hardening (v0.3): every value read out of a trunk
    /// page is untrusted input (RISKS R1/R8) — the leaf count is
    /// bounded by the trunk capacity, a leaf may not name the trunk
    /// itself, page 1, an out-of-range page, or a duplicate of
    /// another leaf in the same trunk (a duplicate would hand one
    /// page out twice and silently corrupt two B-trees), and a
    /// trunk chain link being followed is validated end to end
    /// (range, no cycles, per-trunk counts) before it is trusted.
    pub async fn alloc_page(&mut self, near: u32) -> Result<(u32, usize), S::Error> {
        self.begin_write().await?;
        if self.header.freelist_count > 0 {
            let trunk = self.header.freelist_trunk;
            if trunk < 2 || trunk > self.header.page_count {
                return Err(Error::CorruptPage { page: trunk.into() });
            }
            let ti = self.load(trunk).await?;
            let (next_trunk, leaf_count) = {
                let d = &self.frames[ti].data;
                (be_u32(d, 0), be_u32(d, 4))
            };
            if leaf_count > self.trunk_capacity() {
                return Err(Error::CorruptPage { page: trunk.into() });
            }
            if leaf_count > 0 {
                // (`leaf_count` is within the trunk's capacity.)
                let last_off = 8 + 4 * (leaf_count as usize - 1);
                let d = &self.frames[ti].data;
                let moved = be_u32(d, last_off);
                let (mut leaf_off, mut leaf, mut seen) = (8, be_u32(d, 8), 1u32);
                for o in (12..=last_off).step_by(4) {
                    let l = be_u32(d, o);
                    if near > 0 && l.abs_diff(near) < leaf.abs_diff(near) {
                        (leaf_off, leaf, seen) = (o, l, 1);
                    } else if l == leaf {
                        seen += 1;
                    }
                }
                // The leaf must appear exactly once in this trunk's
                // array (see the hardening note above).
                if seen != 1 || leaf < 2 || leaf > self.header.page_count || leaf == trunk {
                    return Err(Error::CorruptPage { page: leaf.into() });
                }
                // Decrement the trunk's leaf count (a journaled,
                // dirtying write to the trunk page).
                let ti = self.dirty_page(trunk).await?;
                put_be_u32(&mut self.frames[ti].data, leaf_off, moved);
                put_be_u32(&mut self.frames[ti].data, 4, leaf_count - 1);
                self.header.freelist_count -= 1;
                // A leaf freed earlier in this transaction still
                // holds a page the rolled-back state references:
                // journal it (and note it for savepoints) before
                // reuse. (v0.16 fix, ungated where pages can be
                // freed: a crash after its new image landed tore
                // the restored B-tree.) Leaves past the original
                // size have no original to keep.
                #[cfg(any(feature = "write", feature = "indexes"))]
                if leaf <= self.orig_page_count || self.dirty.contains(&leaf) {
                    let li = self.dirty_page(leaf).await?;
                    if !self.keeps(leaf) {
                        self.frames[li].data.fill(0);
                    }
                    return Ok((leaf, li));
                }
                return self.fresh_frame(leaf).await;
            }
            // The trunk page itself becomes the allocated page. The
            // chain link is about to become the header's trunk, so
            // validate the whole remaining chain first (it is the
            // only moment the chain is walked): every link in
            // range, no repeats (a cycle hands pages out forever),
            // every trunk's leaf count within capacity, and the
            // walked page total must not exceed the header's
            // freelist count.
            if next_trunk != 0 {
                if next_trunk < 2 || next_trunk > self.header.page_count || next_trunk == trunk {
                    return Err(Error::CorruptPage {
                        page: next_trunk.into(),
                    });
                }
                let mut walked: Vec<u32> = alloc::vec![trunk];
                let mut total = 1u32; // the trunk being consumed
                let mut cur = next_trunk;
                loop {
                    if walked.contains(&cur) {
                        return Err(Error::CorruptPage { page: cur.into() });
                    }
                    walked.push(cur);
                    let ci = self.load(cur).await?;
                    let (nxt, cnt) = {
                        let d = &self.frames[ci].data;
                        (be_u32(d, 0), be_u32(d, 4))
                    };
                    if cnt > self.trunk_capacity() {
                        return Err(Error::CorruptPage { page: cur.into() });
                    }
                    total += 1 + cnt;
                    if total > self.header.freelist_count {
                        return Err(Error::CorruptPage { page: cur.into() });
                    }
                    if nxt == 0 {
                        break;
                    }
                    if nxt < 2 || nxt > self.header.page_count {
                        return Err(Error::CorruptPage { page: nxt.into() });
                    }
                    cur = nxt;
                }
            }
            self.header.freelist_trunk = next_trunk;
            self.header.freelist_count -= 1;
            // Journal its trunk image before overwriting.
            let ti = self.dirty_page(trunk).await?;
            return Ok((trunk, ti));
        }
        // An auto-vacuum file skips its pointer-map pages (v0.16).
        #[cfg(feature = "autovacuum")]
        if self.ptrmaps {
            return self.grow_page().await;
        }
        // Grow: page_count + 1.
        let page = self.header.page_count + 1;
        #[cfg(feature = "sql")]
        self.check_max_page(page)?;
        self.header.page_count = page;
        self.fresh_frame(page).await
    }

    /// Note that `page`, now a freelist leaf, has content a rollback
    /// needs (`btreeSetHasContent`).
    #[cfg(any(feature = "write", feature = "indexes"))]
    fn note_freed(&mut self, page: u32) {
        if self.kept_max == 0 {
            self.kept_max = self.header.page_count;
            self.kept.clear();
            self.kept.resize(self.kept_max as usize / 8 + 1, 0);
        }
        if page <= self.kept_max {
            self.kept[page as usize / 8] |= 1 << (page % 8);
        }
    }

    /// `btreeGetHasContent`.
    #[cfg(any(feature = "write", feature = "indexes"))]
    fn keeps(&self, page: u32) -> bool {
        self.kept_max != 0
            && (page > self.kept_max || self.kept[page as usize / 8] & (1 << (page % 8)) != 0)
    }

    /// Return `page` to the freelist (SQFMT §1.3.8; v0.3 — the
    /// first producer was DROP INDEX; v0.5 adds DELETE / DROP
    /// TABLE). The format's rules, mirrored from observed oracle
    /// behaviour:
    /// - an empty freelist: the page becomes the trunk (next = 0,
    ///   leaf count = 0);
    /// - a trunk with room: the page is appended to its leaf array
    ///   and its own bytes are left untouched — a freelist leaf
    ///   carries no information, and leaving the image intact is
    ///   what makes rollback of the freeing transaction restore
    ///   the page for free (its linkage lives in page 1 + the
    ///   trunk, both journaled);
    /// - a full trunk: the page becomes the new trunk, pointing
    ///   at the old one.
    ///
    /// A page turned into a trunk IS modified (its first 8
    /// bytes), so it goes through `dirty_page` and is journaled
    /// first.
    pub async fn free_page(&mut self, page: u32) -> Result<(), S::Error> {
        if page < 2 || page > self.header.page_count {
            return Err(Error::PageOutOfRange { page: page.into() });
        }
        self.begin_write().await?;
        // `PRAGMA secure_delete` (v0.17, `sql`): the freed page's
        // content is overwritten with zeros, as the pin's `freePage2`
        // does (the trunk paths below then write their 8 bytes). FAST
        // (2) leaves freed pages as they are, as there.
        #[cfg(feature = "sql")]
        if self.secure_delete == 1 {
            let idx = self.dirty_page(page).await?;
            self.frames[idx].data.fill(0);
        }
        if self.header.freelist_count == 0 {
            let idx = self.dirty_page(page).await?;
            let d = &mut self.frames[idx].data;
            put_be_u32(d, 0, 0);
            put_be_u32(d, 4, 0);
            self.header.freelist_trunk = page;
            self.header.freelist_count = 1;
            return Ok(());
        }
        let trunk = self.header.freelist_trunk;
        if trunk < 2 || trunk > self.header.page_count {
            return Err(Error::CorruptPage { page: trunk.into() });
        }
        let ti = self.load(trunk).await?;
        let leaf_count = be_u32(&self.frames[ti].data, 4);
        if leaf_count > self.trunk_capacity() {
            return Err(Error::CorruptPage { page: trunk.into() });
        }
        // The pin fills a trunk to `usable/4 - 8` leaves only (its
        // `freePage2`, for files older versions read; v0.16 fix,
        // ungated: hipp filled it to capacity, so its freelists, and
        // the pages auto-vacuum moves into them, differed).
        // (`leaf_count` is at most the capacity, checked above;
        // capacity - 6 is usable/4 - 8.)
        if leaf_count + 6 < self.trunk_capacity() {
            // Append as a leaf of the current trunk.
            let ti = self.dirty_page(trunk).await?;
            put_be_u32(&mut self.frames[ti].data, 8 + 4 * leaf_count as usize, page);
            put_be_u32(&mut self.frames[ti].data, 4, leaf_count + 1);
            self.header.freelist_count += 1;
            #[cfg(any(feature = "write", feature = "indexes"))]
            self.note_freed(page);
            // A named savepoint may still bring the page back. (So may a
            // failing statement: `sp_rollback` then drops the marks.)
            #[cfg(any(feature = "write", feature = "indexes"))]
            {
                #[cfg(feature = "sql")]
                let hold = self.secure_delete == 1 || self.sp.iter().any(|m| m.name.is_some());
                #[cfg(not(feature = "sql"))]
                let hold = false;
                if !hold && let Some(i) = self.find_frame(page) {
                    self.frames[i].skip = self.frames[i].dirty;
                }
            }
            return Ok(());
        }
        // Trunk is full: the freed page becomes the new trunk.
        let idx = self.dirty_page(page).await?;
        let d = &mut self.frames[idx].data;
        put_be_u32(d, 0, trunk);
        put_be_u32(d, 4, 0);
        self.header.freelist_trunk = page;
        self.header.freelist_count += 1;
        Ok(())
    }

    /// The file may grow to `page` pages (v0.17, `sql`): `PRAGMA
    /// max_page_count`, the pin's "database or disk is full" past it.
    #[cfg(feature = "sql")]
    fn check_max_page(&self, page: u32) -> Result<(), S::Error> {
        if page > self.max_pages {
            return Err(Error::Schema {
                kind: crate::error::SchemaKind::DatabaseFull,
            });
        }
        Ok(())
    }

    /// Create/get a zeroed dirty frame for a brand-new page (already
    /// counted in `header.page_count`; not journaled).
    async fn fresh_frame(&mut self, page: u32) -> Result<(u32, usize), S::Error> {
        // Find or make a frame slot without reading from the device.
        let idx = if let Some(i) = self.find_frame(page) {
            i
        } else if let Some(i) = self.frames.iter().position(|f| f.page == 0) {
            i
        } else {
            // Evict a clean frame; if there is none, spill a
            // dirty one (SPEC §5.2 spill, v0.5).
            match self.frames.iter().position(|f| !f.dirty) {
                Some(i) => i,
                None => match self.spill_one().await? {
                    Some(i) => i,
                    None => return Err(Error::CacheExhausted),
                },
            }
        };
        for b in self.frames[idx].data.iter_mut() {
            *b = 0;
        }
        self.frames[idx].page = page;
        self.frames[idx].dirty = true;
        #[cfg(any(feature = "write", feature = "indexes"))]
        {
            self.frames[idx].skip = false;
        }
        self.frames[idx].clock_ref = true;
        if !self.dirty.contains(&page) {
            self.dirty.push(page);
        }
        Ok((page, idx))
    }

    /// Find or make a frame slot for `page` without reading from
    /// the device: its own frame, an empty one, a clean one
    /// evicted, else a dirty one spilled (SPEC §5.2 spill, v0.5;
    /// v0.16 `sql`: `sp_rollback`'s restores).
    #[cfg(feature = "sql")]
    async fn frame_slot(&mut self, page: u32) -> Result<usize, S::Error> {
        if let Some(i) = self.find_frame(page) {
            return Ok(i);
        }
        if let Some(i) = self.frames.iter().position(|f| f.page == 0) {
            return Ok(i);
        }
        match self.frames.iter().position(|f| !f.dirty) {
            Some(i) => Ok(i),
            None => match self.spill_one().await? {
                Some(i) => Ok(i),
                None => Err(Error::CacheExhausted),
            },
        }
    }

    /// Finalise page 1's header fields inside its frame (change
    /// counter incremented, size, freelist, schema cookie,
    /// version-valid-for). Called once at commit start; page 1's
    /// original is journaled first by the usual path.
    async fn finalise_page1(&mut self) -> Result<(), S::Error> {
        // In WAL mode (v0.16, `wal`) page 1 is written only when the
        // transaction changed it or a header field, as on the pin
        // (whose change counter moves only then).
        #[cfg(feature = "wal")]
        if self.wal.is_some() && !self.dirty.contains(&1) && self.txn_header == Some(self.header) {
            return Ok(());
        }
        let idx = self.dirty_page(1).await?;
        let new_counter = self.header.change_counter + 1;
        self.header.change_counter = new_counter;
        let d = &mut self.frames[idx].data;
        put_be_u32(d, 24, new_counter);
        put_be_u32(d, 28, self.header.page_count);
        put_be_u32(d, 32, self.header.freelist_trunk);
        put_be_u32(d, 36, self.header.freelist_count);
        put_be_u32(d, 40, self.header.schema_cookie);
        put_be_u32(d, 92, new_counter);
        put_be_u32(d, 96, PIN_VERSION_NUMBER);
        // The first schema change on a file whose schema format and
        // encoding are still unset (0) sets them, as the pin's
        // CREATE TABLE / VIEW does (v0.16, `sql`: such a file opens
        // only there).
        #[cfg(feature = "sql")]
        if self
            .txn_header
            .is_some_and(|h| h.schema_cookie != self.header.schema_cookie)
            && be_u32(d, 44) == 0
        {
            put_be_u32(d, 44, 4);
            put_be_u32(d, 56, 1);
        }
        // The encoding `PRAGMA encoding` chose for the empty database
        // lands with its first schema change (v0.16, `utf16`).
        #[cfg(feature = "utf16")]
        if self
            .txn_header
            .is_some_and(|h| h.schema_cookie != self.header.schema_cookie)
        {
            put_be_u32(d, 56, enc_code(self.header.text_enc));
            self.header.enc_unset = false;
        }
        Ok(())
    }

    /// The parsed database header (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn header(&self) -> &DbHeader {
        &self.header
    }

    /// The database's text encoding (v0.16; always UTF-8 without
    /// `utf16`).
    #[inline]
    pub fn text_enc(&self) -> crate::record::TextEnc {
        #[cfg(feature = "utf16")]
        return self.header.text_enc;
        #[cfg(not(feature = "utf16"))]
        crate::record::TextEnc::Utf8
    }

    /// Choose the text encoding of an empty database (v0.16,
    /// `utf16`: `PRAGMA encoding = ...` while the encoding is not
    /// fixed); the header field is written with the first schema
    /// change. A TEMP database's pager takes its main database's
    /// encoding through this too.
    #[cfg(feature = "utf16")]
    pub fn set_text_enc(&mut self, enc: crate::record::TextEnc) {
        self.header.text_enc = enc;
        if let Some(h) = self.txn_header.as_mut() {
            h.text_enc = enc;
        }
        for m in self.sp.as_mut_slice().iter_mut() {
            m.header.text_enc = enc;
        }
    }

    /// The file is as this open created it (v0.16, `sql`): no
    /// transaction has committed and none is open — the pin's
    /// empty database, whose page size, encoding and auto-vacuum
    /// mode are not fixed yet.
    #[cfg(feature = "sql")]
    pub fn pristine(&self) -> bool {
        self.created
            && self.header.change_counter == 0
            && self.header.page_count == 1
            && self.stage == CommitStage::Idle
    }

    /// The empty database's layout (page size, encoding,
    /// auto-vacuum mode) may still change (v0.16, `sql`): it is
    /// `pristine` and no write transaction has begun since the open
    /// (`BEGIN IMMEDIATE` counts; see `fix_layout`).
    #[cfg(feature = "sql")]
    pub fn layout_open(&self) -> bool {
        self.pristine() && !self.layout_fixed
    }

    /// Fix the layout as a write transaction's start does (v0.16,
    /// `sql`: `BEGIN IMMEDIATE` / `EXCLUSIVE`, which take the
    /// pin's write lock at once).
    #[cfg(feature = "sql")]
    pub fn fix_layout(&mut self) {
        self.layout_fixed = true;
    }

    /// `BEGIN IMMEDIATE` / `EXCLUSIVE` (v0.17, #66): on a file no
    /// commit has written (change counter 0, one page) the pin's write
    /// transaction creates page 1 (`newDatabase`), so even an empty
    /// COMMIT writes it, with counter 1. The commit takes page 1 into
    /// the transaction (`drive_commit`); a rollback forgets this.
    #[cfg(feature = "sql")]
    pub fn begin_unborn(&mut self) {
        self.unborn = self.header.change_counter == 0 && self.header.page_count == 1;
    }

    /// Write a 32-bit header field of page 1 inside the current
    /// write transaction (v0.16, `sql`: `PRAGMA user_version` /
    /// `application_id`), opening one if needed. Offsets 60 and
    /// 68 also update the parsed header.
    #[cfg(feature = "sql")]
    pub async fn set_header_u32(&mut self, off: usize, v: u32) -> Result<(), S::Error> {
        let idx = self.dirty_page(1).await?;
        let d = &mut self.frames[idx].data;
        if d.len() < off + 4 {
            return Err(Error::CorruptPage { page: 1.into() });
        }
        put_be_u32(d, off, v);
        match off {
            60 => self.header.user_version = v,
            68 => self.header.application_id = v,
            _ => {}
        }
        Ok(())
    }

    /// Re-create a pristine file with another page size (v0.16,
    /// `sql`: `PRAGMA page_size` before the first write). The
    /// caller checks `pristine` and the size.
    #[cfg(feature = "sql")]
    pub async fn reformat(&mut self, page_size: u32) -> Result<(), S::Error> {
        if !self.layout_open() {
            return Err(Error::Unsupported);
        }
        let img = initial_page1(page_size);
        // (With `locking` the file is still empty.)
        #[cfg(feature = "locking")]
        let write = !self.share.virgin;
        #[cfg(not(feature = "locking"))]
        let write = true;
        if write {
            self.storage
                .set_len(u64::from(page_size))
                .await
                .map_err(Error::Storage)?;
            self.storage
                .write_at(0, &img)
                .await
                .map_err(Error::Storage)?;
            self.storage.sync().await.map_err(Error::Storage)?;
        }
        #[cfg(feature = "utf16")]
        let enc = self.header.text_enc;
        self.header = parse_db_header::<S::Error>(&img, u64::from(page_size))?;
        #[cfg(feature = "utf16")]
        {
            self.header.text_enc = enc;
        }
        self.orig_page_count = self.header.page_count;
        // The new page size is not transactional (the pin keeps it
        // across ROLLBACK TO): an open savepoint returns to the
        // reformatted empty file, not to the old page size.
        for m in self.sp.as_mut_slice().iter_mut() {
            m.header = self.header;
        }
        for f in self.frames.iter_mut() {
            f.page = 0;
            f.dirty = false;
            f.data = alloc::vec![0u8; page_size as usize];
        }
        Ok(())
    }

    pub fn bump_schema_cookie(&mut self) {
        self.header.schema_cookie = self.header.schema_cookie.wrapping_add(1);
        #[cfg(feature = "utf16")]
        {
            self.schema_changed = true;
        }
    }

    /// A schema change has been made since the open, even one rolled
    /// back (v0.16, `utf16`).
    #[cfg(feature = "utf16")]
    pub fn schema_changed(&self) -> bool {
        self.schema_changed
    }

    /// The text encoding may still be chosen (v0.16, `utf16`; the
    /// pin's encoding is not fixed yet): no schema change since the
    /// open, and the file is as created or its encoding field is
    /// still 0 (only header writes so far). The caller also checks
    /// that the database has no schema.
    #[cfg(feature = "utf16")]
    pub fn enc_open(&self) -> bool {
        !self.schema_changed && (self.layout_open() || self.header.enc_unset)
    }

    /// Drive the commit stage machine as far as the device allows.
    /// Every stage is idempotent, and the stage + next index live in
    /// the pager — dropping the driving future anywhere loses
    /// nothing (SPEC §5.1.1/§5.3). Also callable as `resume_txn`.
    pub async fn drive_commit(&mut self) -> Result<(), S::Error> {
        #[cfg(feature = "sql")]
        if core::mem::take(&mut self.unborn) && self.stage == CommitStage::Idle {
            self.dirty_page(1).await?;
        }
        // The readers of the file must be gone first, even when nothing
        // was written (as the pin's `vdbeCommit` has it). While they are
        // not, the transaction stays as it is, and the commit can be
        // tried again.
        #[cfg(feature = "locking")]
        if self.shared() {
            share::boxed(self.lock_commit()).await?;
        }
        match self.stage {
            CommitStage::Idle => return Ok(()),
            CommitStage::Writing => {
                // An auto-vacuum file's commit-time upkeep (v0.16,
                // `autovacuum`): FULL's page moves and truncation,
                // then the pointer map; pages cut off the end are
                // not written.
                #[cfg(feature = "autovacuum")]
                if self.ptrmaps && !self.dirty.is_empty() {
                    crate::autovac::pre_commit(self).await?;
                    let n = self.header.page_count;
                    for f in self.frames.iter_mut() {
                        if f.page > n {
                            f.page = 0;
                            f.dirty = false;
                        }
                    }
                    self.dirty.retain(|p| *p <= n);
                }
                self.finalise_page1().await?;
                self.stage = CommitStage::SyncJournal;
                // WAL mode (v0.16, `wal`): frames in page order, as
                // the pin writes them.
                // A page spilled to the log and not changed since is
                // there already; with none left in the cache the
                // commit frame is page 1's (the pin's rule).
                #[cfg(feature = "wal")]
                if let Some(w) = self.wal.as_ref() {
                    let frames = &self.frames;
                    self.dirty
                        .retain(|p| frames.iter().any(|f| f.page == *p && f.dirty));
                    if self.dirty.is_empty() && w.tx_frames() {
                        self.dirty.push(1);
                    }
                    crate::arena::sort_by(self.dirty.as_mut_slice(), &mut |a, b| a.cmp(b));
                    self.stage = CommitStage::WalFrames { next: 0 };
                }
            }
            _ => {}
        }
        loop {
            match self.stage {
                #[cfg(feature = "wal")]
                CommitStage::WalFrames { next } => {
                    let Some(&page) = self.dirty.get(next) else {
                        self.stage = CommitStage::WalSync;
                        continue;
                    };
                    let idx = self.load(page).await?;
                    let commit = if next + 1 == self.dirty.len() {
                        self.header.page_count
                    } else {
                        0
                    };
                    let rand = self.rand64();
                    let sync = self.wal_cfg.sync >= 3;
                    let Some(w) = self.wal.as_mut() else {
                        return Err(Error::OperationInFlight);
                    };
                    w.append(page, &self.frames[idx].data, commit, rand, sync)
                        .await?;
                    self.stage = CommitStage::WalFrames { next: next + 1 };
                }
                #[cfg(feature = "wal")]
                CommitStage::WalSync => {
                    let (sync, limit) = (self.wal_cfg.sync >= 3, self.wal_cfg.size_limit);
                    let n_page = self.header.page_count;
                    let Some(w) = self.wal.as_mut() else {
                        return Err(Error::OperationInFlight);
                    };
                    if w.tx_frames() {
                        if sync {
                            w.sync().await?;
                        }
                        #[cfg(feature = "locking")]
                        if w.is_shared() {
                            share::boxed(w.publish(n_page)).await?;
                        }
                        w.committed(n_page, limit).await;
                    }
                    // Commit point passed. Clean up.
                    self.end_txn().await;
                    self.auto_checkpoint().await;
                    return Ok(());
                }
                CommitStage::SyncJournal => {
                    // A multi-database commit's pointer to its
                    // super-journal (v0.16, `attach`).
                    #[cfg(feature = "attach")]
                    if let Some(name) = self.super_name.take() {
                        self.write_super(name.as_slice()).await?;
                    }
                    // `PRAGMA synchronous = OFF` skips every sync
                    // (v0.16, `wal`).
                    #[cfg(feature = "wal")]
                    let skip = self.wal_cfg.sync < 2;
                    #[cfg(not(feature = "wal"))]
                    let skip = false;
                    if !skip {
                        jcall!(self.sync());
                    }
                    self.stage = CommitStage::WritePages { next: 0 };
                }
                CommitStage::WritePages { next } => {
                    if next >= self.dirty.len() {
                        self.stage = CommitStage::SyncData;
                        continue;
                    }
                    let page = self.dirty[next];
                    // The page may have been spilled out of the
                    // cache mid-transaction; load restores it —
                    // its on-disk image is current (the spill
                    // wrote it, and nothing else writes the main
                    // file during a transaction).
                    #[cfg(any(feature = "write", feature = "indexes"))]
                    if self.frames.iter().any(|f| f.page == page && f.skip) {
                        self.stage = CommitStage::WritePages { next: next + 1 };
                        continue;
                    }
                    let idx = self.load(page).await?;
                    let ps = self.header.page_size as u64;
                    let off = u64::from(page - 1) * ps;
                    // Disjoint field borrows again: the frame image
                    // is written straight from the pool (SPEC §5.2).
                    self.storage
                        .write_at(off, &self.frames[idx].data)
                        .await
                        .map_err(Error::Storage)?;
                    self.stage = CommitStage::WritePages { next: next + 1 };
                }
                CommitStage::SyncData => {
                    let want = u64::from(self.header.page_count) * u64::from(self.header.page_size);
                    let cur = self.storage.len().await.map_err(Error::Storage)?;
                    // An auto-vacuum file that shrank is truncated
                    // only once the journal is gone (v0.16,
                    // `autovacuum`; the pin's `pager_end_transaction`):
                    // until then the cut-off pages are on disk for a
                    // rollback, so none of them needs a journal record.
                    #[cfg(feature = "autovacuum")]
                    let cur = if cur > want && self.ptrmaps {
                        want
                    } else {
                        cur
                    };
                    if cur != want {
                        self.storage.set_len(want).await.map_err(Error::Storage)?;
                    }
                    #[cfg(feature = "wal")]
                    let skip = self.wal_cfg.sync < 2;
                    #[cfg(not(feature = "wal"))]
                    let skip = false;
                    if !skip {
                        self.storage.sync().await.map_err(Error::Storage)?;
                    }
                    self.stage = CommitStage::DeleteJournal;
                    // Phase one of a multi-database commit ends here
                    // (v0.16, `attach`): the journal stays until the
                    // super-journal is gone.
                    #[cfg(feature = "attach")]
                    if self.hold {
                        return Ok(());
                    }
                }
                CommitStage::DeleteJournal => {
                    end_journal!(self)?;
                    // The deferred truncation of a shrunk auto-vacuum
                    // file (v0.16, `autovacuum`; see `SyncData`). The
                    // commit point has passed, so it is best effort: a
                    // longer file is still valid (its header gives the
                    // page count, as the pin's does after a crash here).
                    #[cfg(feature = "autovacuum")]
                    if self.ptrmaps {
                        let want =
                            u64::from(self.header.page_count) * u64::from(self.header.page_size);
                        if let Ok(cur) = self.storage.len().await
                            && cur > want
                        {
                            let _ = self.storage.set_len(want).await;
                        }
                    }
                    // Commit point passed. Clean up.
                    for f in self.frames.iter_mut() {
                        f.dirty = false;
                    }
                    self.dirty.clear();
                    self.journaled.clear();
                    self.journal_len = 0;
                    self.spilled = false;
                    self.txn_header = None;
                    self.stage = CommitStage::Idle;
                    self.txn_arena.reset();
                    #[cfg(feature = "sql")]
                    self.sp_clear();
                    #[cfg(feature = "locking")]
                    self.write_over(true);
                    return Ok(());
                }
                CommitStage::Idle | CommitStage::Writing => unreachable!(),
            }
        }
    }

    /// End the transaction's journal (the commit point, or the end
    /// of a rollback): delete the file, or as the mode says (v0.17,
    /// `journal_modes`, the pin's `pager_end_transaction`) truncate it
    /// (TRUNCATE), zero its header (PERSIST, or any mode but WAL under
    /// EXCLUSIVE locking; then cut to `journal_size_limit`), or drop
    /// the MEMORY buffer. Without the leaf, `end_journal!` deletes
    /// the file inline.
    #[cfg(feature = "journal_modes")]
    async fn end_journal(&mut self) -> Result<(), S::Error> {
        {
            if let Some(m) = self.mem_j.as_mut() {
                return m.delete().await.map_err(Error::Storage);
            }
            #[cfg(feature = "wal")]
            let (sync, limit) = (self.wal_cfg.sync >= 2, self.wal_cfg.size_limit);
            #[cfg(not(feature = "wal"))]
            let (sync, limit) = (true, -1i64);
            let written = self.journal_len > 0;
            let truncate = self.jmode == JournalMode::Truncate;
            let keep = self.keeps_journal();
            let sc = self.sidecar.as_mut().ok_or(Error::OperationInFlight)?;
            if truncate || (keep && limit == 0) {
                if written {
                    sc.set_len(0).await.map_err(Error::Storage)?;
                    if sync {
                        sc.sync().await.map_err(Error::Storage)?;
                    }
                }
                return Ok(());
            }
            if keep {
                if written {
                    sc.write_at(0, &[0u8; 28]).await.map_err(Error::Storage)?;
                    if sync {
                        sc.sync().await.map_err(Error::Storage)?;
                    }
                }
                if limit > 0 && sc.len().await.map_err(Error::Storage)? > limit as u64 {
                    sc.set_len(limit as u64).await.map_err(Error::Storage)?;
                }
                return Ok(());
            }
        }
        let sc = self.sidecar.as_mut().ok_or(Error::OperationInFlight)?;
        sc.delete().await.map_err(Error::Storage)
    }

    /// The journal file outlives its transaction, its header zeroed
    /// (v0.17, `journal_modes`): PERSIST, or EXCLUSIVE locking.
    #[cfg(feature = "journal_modes")]
    fn keeps_journal(&self) -> bool {
        self.mem_j.is_none() && (self.jmode == JournalMode::Persist || self.exclusive)
    }

    /// The rollback-journal mode (v0.17, `journal_modes`).
    #[cfg(feature = "journal_modes")]
    pub fn journal_mode(&self) -> JournalMode {
        self.jmode
    }

    /// Set the rollback-journal mode (v0.17, `journal_modes`), as the
    /// pin's `sqlite3PagerSetJournalMode`: an in-memory database takes
    /// only MEMORY; leaving PERSIST or TRUNCATE for a mode
    /// that keeps no file deletes the kept journal (unless locking is
    /// EXCLUSIVE). The caller has checked no transaction has written.
    #[cfg(feature = "journal_modes")]
    pub async fn set_journal_mode(&mut self, mode: JournalMode) -> JournalMode {
        let old = self.jmode;
        if self.storage.is_memory() && mode != JournalMode::Memory {
            return old;
        }
        if mode == old || self.stage != CommitStage::Idle {
            return old;
        }
        self.jmode = mode;
        // (Another connection may be using the journal: it is deleted
        // under the write lock, or left.)
        #[cfg(feature = "locking")]
        if self.shared()
            && share::boxed(self.enter(share::Access::Write))
                .await
                .is_err()
        {
            self.sidecar = None;
        }
        if !self.exclusive
            && matches!(old, JournalMode::Persist | JournalMode::Truncate)
            && matches!(mode, JournalMode::Delete | JournalMode::Memory)
            && let Some(sc) = self.sidecar.as_mut()
        {
            let _ = sc.delete().await;
        }
        self.mem_j = if mode == JournalMode::Memory && !self.storage.is_memory() {
            Some(MemJournal::new())
        } else {
            None
        };
        mode
    }

    /// The locking mode is EXCLUSIVE (v0.17, `journal_modes`).
    #[cfg(feature = "journal_modes")]
    pub fn exclusive(&self) -> bool {
        self.exclusive || self.storage.is_memory()
    }

    /// `PRAGMA locking_mode` (v0.17, `journal_modes`): `Some` sets
    /// EXCLUSIVE (true) or NORMAL; answers the mode in force. An
    /// in-memory database is always EXCLUSIVE, as the pin's temporary
    /// files are.
    #[cfg(feature = "journal_modes")]
    pub async fn locking_mode(&mut self, set: Option<bool>) -> bool {
        if self.storage.is_memory() {
            return true;
        }
        if let Some(x) = set {
            #[cfg(feature = "locking")]
            if !self.set_locking(x) {
                return self.exclusive;
            }
            if !x {
                self.drop_kept_journal().await;
            }
            self.exclusive = x;
        }
        self.exclusive
    }

    /// The journal a DELETE-mode transaction kept under EXCLUSIVE
    /// locking goes once the lock would be released (v0.17,
    /// `journal_modes`): on the switch back to NORMAL, and at close.
    #[cfg(feature = "journal_modes")]
    pub async fn drop_kept_journal(&mut self) {
        if self.exclusive
            && self.jmode == JournalMode::Delete
            && self.stage == CommitStage::Idle
            && let Some(sc) = self.sidecar.as_mut()
        {
            let _ = sc.delete().await;
        }
    }

    /// This pager's write transaction needs a super-journal when it
    /// commits with others (v0.16, `attach`; the pin's `aMJNeeded`):
    /// a rollback journal (not WAL), a database with a file (not
    /// `:memory:`), synchronous not OFF.
    #[cfg(feature = "attach")]
    pub fn super_candidate(&self) -> bool {
        #[cfg(feature = "wal")]
        if self.wal.is_some() || self.wal_cfg.sync == 0 {
            return false;
        }
        // A MEMORY journal takes no part (v0.17,
        // `journal_modes`; the pin's `aMJNeeded`).
        #[cfg(feature = "journal_modes")]
        if self.jmode == JournalMode::Memory {
            return false;
        }
        self.stage == CommitStage::Writing
            && !self.storage.is_memory()
            && !self.storage.file_name().is_empty()
    }

    /// The journal's file name, as a super-journal lists it (v0.16,
    /// `attach`): the database's, plus `-journal`.
    #[cfg(feature = "attach")]
    pub fn journal_name(&self) -> AVec<u8> {
        let mut v = AVec::new();
        v.extend_from_slice(self.storage.file_name());
        v.extend_from_slice(b"-journal");
        v
    }

    /// The storage, mutably (v0.16, `attach`: the super-journal is
    /// opened through main's).
    #[cfg(feature = "attach")]
    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Random bits for a super-journal's name (v0.16, `attach`).
    #[cfg(feature = "attach")]
    pub fn rand_u32(&mut self) -> u32 {
        (self.rand64() >> 16) as u32
    }

    /// Phase one of a multi-database commit (v0.16, `attach`): the
    /// journal gets its pointer to super-journal `name`, is synced,
    /// and the database written and synced; the journal is kept until
    /// `drive_commit` runs again (phase two).
    #[cfg(feature = "attach")]
    pub async fn commit_phase_one(&mut self, name: &[u8]) -> Result<(), S::Error> {
        let mut v = AVec::new();
        v.extend_from_slice(name);
        self.super_name = Some(v);
        self.hold = true;
        let r = self.drive_commit().await;
        self.hold = false;
        self.super_name = None;
        r
    }

    /// The pin's super-journal pointer (`writeSuperJournal`): at the
    /// next sector boundary (synchronous FULL) or the journal's end,
    /// the lock-byte page number, the name, its length, its checksum
    /// and the journal magic; the journal ends there (a savepoint area
    /// past it is cut, as the pin truncates a longer file).
    #[cfg(feature = "attach")]
    async fn write_super(&mut self, name: &[u8]) -> Result<(), S::Error> {
        #[cfg(feature = "wal")]
        let full = self.wal_cfg.sync >= 2;
        #[cfg(not(feature = "wal"))]
        let full = true;
        let sector = u64::from(SECTOR_SIZE);
        let off = if full && self.journal_len > 0 {
            self.journal_len.div_ceil(sector) * sector
        } else {
            self.journal_len
        };
        let len = u32::try_from(name.len()).map_err(|_| Error::Unsupported)?;
        let sj_pgno = PENDING_BYTE / self.header.page_size.max(1) + 1;
        let mut head = [0u8; 4];
        put_be_u32(&mut head, 0, sj_pgno);
        let mut tail = [0u8; 16];
        put_be_u32(&mut tail, 0, len);
        put_be_u32(&mut tail, 4, super_cksum(name));
        tail[8..16].copy_from_slice(&JOURNAL_MAGIC);
        let mut jf = jfile!(self);
        jf.write_at(off, &head).await?;
        jf.write_at(off + 4, name).await?;
        let end = off + 4 + u64::from(len);
        jf.write_at(end, &tail).await?;
        let total = end + 16;
        if jf.len().await? > total {
            jf.set_len(total).await?;
        }
        self.journal_len = total;
        Ok(())
    }

    /// Roll back the open transaction (SPEC §5.3.3). If no data page
    /// has been written yet this is pure bookkeeping; if commit had
    /// begun, the journal is replayed from the sidecar — the same
    /// code path open-recovery uses.
    pub async fn rollback(&mut self) -> Result<(), S::Error> {
        #[cfg(feature = "fts5")]
        {
            self.txn_gen = self.txn_gen.wrapping_add(1);
        }
        #[cfg(feature = "sql")]
        self.sp_clear();
        #[cfg(feature = "sql")]
        {
            self.unborn = false;
        }
        match self.stage {
            CommitStage::Idle => return Ok(()),
            // WAL mode (v0.16, `wal`): nothing reached the database
            // file; the transaction's frames are forgotten (a commit
            // frame already written, when the commit failed at its
            // sync, is voided first).
            #[cfg(feature = "wal")]
            stage if self.wal.is_some() => {
                if let Some(w) = self.wal.as_mut() {
                    w.rollback(stage == CommitStage::WalSync).await;
                }
                if let Some(h) = self.txn_header.take() {
                    self.header = h;
                }
                self.drop_sp_file().await;
            }
            CommitStage::Writing if !self.spilled => {
                end_journal!(self)?;
                // No data page has moved: restore the in-memory
                // header (schema cookie / freelist / page count may
                // have been mutated by the aborted txn).
                if let Some(h) = self.txn_header.take() {
                    self.header = h;
                }
            }
            _ => {
                // Commit had begun: replay the journal over whatever
                // data pages landed, truncate, sync, delete.
                // Borrowed in place (v0.16 fix, ungated: the sidecar
                // was taken out and lost when the replay failed, so
                // the next transaction panicked).
                #[cfg(feature = "journal_modes")]
                if let Some(m) = self.mem_j.as_mut() {
                    let jlen = m.len().await.map_err(Error::Storage)?;
                    replay_journal(&mut self.storage, m, jlen).await?;
                }
                #[cfg(feature = "journal_modes")]
                let file = self.mem_j.is_none();
                #[cfg(not(feature = "journal_modes"))]
                let file = true;
                if file {
                    let sc = self.sidecar.as_mut().expect("sidecar from open");
                    let jlen = sc.len().await.map_err(Error::Storage)?;
                    if jlen > 0 {
                        replay_journal(&mut self.storage, sc, jlen).await?;
                    } else {
                        sc.delete().await.map_err(Error::Storage)?;
                    }
                }
                // Restore header counters from the rolled-back page 1.
                // (With `locking` the file may be empty again.)
                #[cfg(feature = "locking")]
                let virgin = self.share.virgin;
                #[cfg(not(feature = "locking"))]
                let virgin = false;
                if virgin {
                    if let Some(h) = self.txn_header {
                        self.header = h;
                    }
                } else {
                    let mut probe = [0u8; 100];
                    let fl = self.storage.len().await.map_err(Error::Storage)?;
                    self.storage
                        .read_at(0, &mut probe)
                        .await
                        .map_err(Error::Storage)?;
                    self.header = parse_db_header::<S::Error>(&probe, fl)?;
                }
                self.txn_header = None;
            }
        }
        for f in self.frames.iter_mut() {
            f.page = 0;
            f.dirty = false;
        }
        self.dirty.clear();
        self.journaled.clear();
        self.journal_len = 0;
        self.spilled = false;
        self.stage = CommitStage::Idle;
        self.txn_arena.reset();
        #[cfg(feature = "locking")]
        self.write_over(false);
        Ok(())
    }

    /// Record `page`'s current image in the sub-journal before it
    /// changes, when a savepoint is open and the page has not been
    /// recorded since the newest one opened (v0.16, `sql`; called
    /// with the page loaded at frame `idx`, inside the write
    /// transaction). A page the transaction has not touched is
    /// about to get its rollback-journal record, which already
    /// holds that image; any other is copied to the savepoint area
    /// of the journal file, so no page image is held in RAM. Pages
    /// past the newest savepoint's size need nothing: rolling back
    /// to it truncates them away.
    #[cfg(feature = "sql")]
    async fn sp_note(&mut self, page: u32, idx: usize) -> Result<(), S::Error> {
        let Some(top) = self.sp.as_slice().last() else {
            return Ok(());
        };
        // The file only grows within a transaction, so the newest
        // savepoint's size is the largest — except in an auto-vacuum
        // file, where `PRAGMA incremental_vacuum` shrinks it (v0.16,
        // `autovacuum`): a page past the newest savepoint's size but
        // within an older one's is still recorded (the pin's
        // `subjRequiresPage` asks every savepoint).
        #[cfg(feature = "autovacuum")]
        if self
            .sp
            .as_slice()
            .iter()
            .all(|m| page > m.header.page_count)
        {
            return Ok(());
        }
        #[cfg(not(feature = "autovacuum"))]
        if page > top.header.page_count {
            return Ok(());
        }
        let since = self.sub.as_slice().get(top.sub_len..).unwrap_or(&[]);
        if since.iter().any(|r| r.page == page) {
            return Ok(());
        }
        // WAL mode (v0.16, `wal`) keeps no rollback journal: every
        // image is copied to the savepoint area, which starts past a
        // zero first sector (a hot-journal check never takes it for
        // a journal).
        #[cfg(feature = "wal")]
        let copy = self.wal.is_some();
        #[cfg(not(feature = "wal"))]
        let copy = false;
        // A page journaled but no longer in the write set (a cut-off
        // page `sp_rollback` let go, v0.16 `autovacuum`) gets no new
        // journal record, so its image is copied too.
        #[cfg(feature = "autovacuum")]
        let own = copy
            || self.journaled.contains(&page)
            || self.dirty.contains(&page)
            || page > self.orig_page_count;
        #[cfg(not(feature = "autovacuum"))]
        let own = copy || self.dirty.contains(&page) || page > self.orig_page_count;
        let off = if own {
            let ps = u64::from(self.header.page_size);
            #[cfg(feature = "wal")]
            if copy && self.sub_off == 0 {
                self.sub_off = u64::from(SECTOR_SIZE);
                self.sp_file = true;
            }
            // A MEMORY-mode journal's area is a buffer of its own
            // (v0.17, `journal_modes`).
            #[cfg(feature = "journal_modes")]
            if self.sub_off == 0 && self.mem_j.is_some() {
                self.sub_off = MEM_SP_BASE;
            }
            if self.sub_off == 0 {
                // Past the largest rollback journal this transaction
                // can write (every original page once), plus one
                // zero record where recovery stops.
                self.sub_off = u64::from(SECTOR_SIZE)
                    + (u64::from(self.orig_page_count) + 1).saturating_mul(ps + 8);
            }
            let off = self.sub_off;
            let mut jf = jfile!(self);
            jf.write_at(off, &self.frames[idx].data).await?;
            // Four zero bytes after each image: the journal file
            // never ends in the journal magic, which the pin would
            // read as a super-journal name.
            jf.write_at(off + ps, &[0u8; 4]).await?;
            self.sub_off = off + ps + 4;
            off
        } else {
            // `journal_original` appends this page's record next:
            // the 4-byte page number, then the image.
            self.journal_len + 4
        };
        self.sub.push(SubRec { page, off });
        Ok(())
    }

    /// Open a savepoint (v0.16, `sql`): `name` for `SAVEPOINT name`
    /// (`starts_txn` when it opened the transaction), `None` for a
    /// statement savepoint. No I/O: the state to return to is the
    /// current header plus the sub-journal from here on.
    #[cfg(feature = "sql")]
    pub fn sp_open(&mut self, name: Option<&[u8]>, starts_txn: bool) {
        let name = name.map(|n| {
            let mut v = AVec::with_capacity(n.len());
            v.extend_from_slice(n);
            v
        });
        self.sp.push(SpMark {
            name,
            starts_txn,
            sub_len: self.sub.len(),
            header: self.header,
        });
    }

    /// Open savepoints, statement savepoints included (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn sp_depth(&self) -> usize {
        self.sp.len()
    }

    /// The level of the newest savepoint named `name` (the pin
    /// compares names ignoring ASCII case), if any (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn sp_find(&self, name: &[u8]) -> Option<usize> {
        self.sp.as_slice().iter().rposition(|m| {
            m.name
                .as_ref()
                .is_some_and(|n| n.as_slice().eq_ignore_ascii_case(name))
        })
    }

    /// The open savepoints, oldest first (v0.16, `sql`): each one's
    /// name (`None` for a statement savepoint) and whether it
    /// opened the transaction. The TEMP database replays them.
    #[cfg(feature = "sql")]
    pub fn sp_marks(&self) -> AVec<(Option<AVec<u8>>, bool)> {
        let mut out = AVec::new();
        for m in self.sp.iter() {
            out.push((m.name.clone(), m.starts_txn));
        }
        out
    }

    /// Whether the savepoint at `level` opened the transaction
    /// (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn sp_starts_txn(&self, level: usize) -> bool {
        self.sp.as_slice().get(level).is_some_and(|m| m.starts_txn)
    }

    /// Close the savepoint at `level` and every newer one, keeping
    /// their changes (v0.16, `sql`; `RELEASE`). The sub-journal is
    /// kept while an older savepoint may still need it.
    #[cfg(feature = "sql")]
    pub fn sp_release(&mut self, level: usize) {
        self.sp.truncate(level);
        if self.sp.is_empty() {
            self.sub.clear();
            self.sub_off = 0;
        }
    }

    /// Forget every savepoint (v0.16, `sql`): the transaction ended.
    #[cfg(feature = "sql")]
    pub fn sp_clear(&mut self) {
        self.sp.clear();
        self.sub.clear();
        self.sub_off = 0;
    }

    /// Undo everything since the savepoint at `level` opened, which
    /// stays open; newer ones close (v0.16, `sql`; `ROLLBACK TO`).
    /// Each page recorded since then takes its earliest recorded
    /// image (its image when the savepoint opened), pages the
    /// file grew by are dropped, and the header is restored. The
    /// transaction stays open; nothing is written to the file, and
    /// the rollback journal is untouched, so a crash still restores
    /// the transaction's start.
    #[cfg(feature = "sql")]
    pub async fn sp_rollback(&mut self, level: usize) -> Result<(), S::Error> {
        for f in &mut self.frames {
            f.skip = false;
        }
        let Some(m) = self.sp.as_slice().get(level) else {
            return Ok(());
        };
        let (start, hdr) = (m.sub_len, m.header);
        // The last page kept: this savepoint's size, or (v0.16,
        // `autovacuum`) an older savepoint's when larger — `PRAGMA
        // incremental_vacuum` shrinks the file, and a page past this
        // savepoint's end but within an older one's keeps its image
        // (restored here, left in the cache) for a later `ROLLBACK
        // TO` that older savepoint; the commit drops it with the rest
        // of the cut-off tail.
        #[cfg(feature = "autovacuum")]
        let keep = self
            .sp
            .as_slice()
            .get(..=level)
            .unwrap_or(&[])
            .iter()
            .fold(hdr.page_count, |a, m| a.max(m.header.page_count));
        #[cfg(feature = "autovacuum")]
        macro_rules! keep {
            () => {
                keep
            };
        }
        #[cfg(not(feature = "autovacuum"))]
        macro_rules! keep {
            () => {
                hdr.page_count
            };
        }
        let ps = self.header.page_size as usize;
        let mut done: AVec<u32> = AVec::new();
        let mut buf: AVec<u8> = AVec::with_capacity(ps);
        buf.extend_from_slice(&alloc::vec![0u8; ps]);
        let mut i = start;
        while let Some(rec) = self.sub.as_slice().get(i) {
            i += 1;
            let page = rec.page;
            if page > keep!() || done.as_slice().contains(&page) {
                continue;
            }
            done.push(page);
            jfile!(self).read_at(rec.off, buf.as_mut_slice()).await?;
            let idx = self.frame_slot(page).await?;
            let f = &mut self.frames[idx];
            f.data.copy_from_slice(buf.as_slice());
            f.page = page;
            f.dirty = true;
            f.skip = false;
            f.clock_ref = true;
            if !self.dirty.contains(&page) {
                self.dirty.push(page);
            }
        }
        for f in self.frames.iter_mut() {
            if f.page > keep!() {
                f.page = 0;
                f.dirty = false;
            }
        }
        self.dirty.retain(|p| *p <= keep!());
        self.header = hdr;
        self.sub.truncate(start);
        self.sp.truncate(level + 1);
        Ok(())
    }

    /// Replace the whole database with `img`, a complete database
    /// image of `page_size`-byte pages (v0.16, `sql`: VACUUM), as
    /// one crash-safe transaction: every original page is
    /// journaled and the journal synced before the file changes,
    /// so a crash at any point recovers the old file, and deleting
    /// the journal is the commit point, as in `drive_commit`.
    /// Page 1 is written last. The page size may change (`PRAGMA
    /// page_size` before VACUUM); the cache is rebuilt for it. No
    /// transaction may be open.
    ///
    /// The image is a plain (non-auto-vacuum) database, so it may
    /// replace an auto-vacuum file (`PRAGMA auto_vacuum = NONE;
    /// VACUUM`): the write refusal is lifted for it, and kept when
    /// the replacement fails.
    #[cfg(feature = "sql")]
    pub async fn replace_image(&mut self, img: &[u8], page_size: u32) -> Result<(), S::Error> {
        let pm = core::mem::replace(&mut self.ptrmaps, false);
        let r = self.replace_image_inner(img, page_size).await;
        if r.is_err() {
            self.ptrmaps = pm;
        }
        // An auto-vacuum image (v0.16, `autovacuum`) keeps its maps.
        #[cfg(feature = "autovacuum")]
        if r.is_ok() {
            self.ptrmaps = img.get(52..56).is_some_and(|b| b != [0; 4]);
            self.av_mode = if self.ptrmaps {
                self.header.auto_vacuum
            } else {
                0
            };
        }
        r
    }

    #[cfg(feature = "sql")]
    async fn replace_image_inner(&mut self, img: &[u8], page_size: u32) -> Result<(), S::Error> {
        if self.stage != CommitStage::Idle {
            return Err(Error::OperationInFlight);
        }
        let ps = page_size as usize;
        if ps == 0 || img.len() < ps || !img.len().is_multiple_of(ps) {
            return Err(Error::CorruptPage { page: 1.into() });
        }
        let new_header = parse_db_header::<S::Error>(img, img.len() as u64)?;
        #[cfg(feature = "wal")]
        if self.wal.is_some() {
            return self.replace_image_wal(img, new_header).await;
        }
        self.begin_write().await?;
        #[cfg(feature = "locking")]
        if let Err(e) = share::boxed(self.lock_commit()).await {
            let _ = self.rollback().await;
            return Err(e);
        }
        for page in 1..=self.orig_page_count {
            let idx = self.load(page).await?;
            self.journal_original(page, idx).await?;
        }
        jfile!(self).sync().await?;
        // From here the main file changes: a rollback must replay
        // the journal.
        self.spilled = true;
        if let Err(e) = self.write_image(img, ps).await {
            let _ = self.rollback().await;
            return Err(e);
        }
        if let Err(e) = end_journal!(self) {
            let _ = self.rollback().await;
            return Err(e);
        }
        // Commit point passed: the cache is rebuilt for the image.
        self.header = new_header;
        self.orig_page_count = new_header.page_count;
        for f in self.frames.iter_mut() {
            f.page = 0;
            f.dirty = false;
            if f.data.len() != ps {
                f.data = alloc::vec![0u8; ps];
            }
        }
        self.dirty.clear();
        self.journaled.clear();
        self.journal_len = 0;
        self.spilled = false;
        self.txn_header = None;
        self.stage = CommitStage::Idle;
        self.txn_arena.reset();
        self.sp_clear();
        #[cfg(feature = "locking")]
        self.write_over(true);
        Ok(())
    }

    /// The main-file half of `replace_image`: pages 2.. then page
    /// 1, the length, and a sync.
    #[cfg(feature = "sql")]
    async fn write_image(&mut self, img: &[u8], ps: usize) -> Result<(), S::Error> {
        let mut off = ps;
        while let Some(chunk) = img.get(off..off + ps) {
            self.storage
                .write_at(off as u64, chunk)
                .await
                .map_err(Error::Storage)?;
            off += ps;
        }
        let first = img.get(..ps).ok_or(Error::CorruptPage { page: 1.into() })?;
        self.storage
            .write_at(0, first)
            .await
            .map_err(Error::Storage)?;
        self.storage
            .set_len(img.len() as u64)
            .await
            .map_err(Error::Storage)?;
        self.storage.sync().await.map_err(Error::Storage)
    }

    /// The file is an auto-vacuum database whose pointer maps this
    /// pager keeps (v0.16, `autovacuum`).
    #[cfg(feature = "autovacuum")]
    pub fn autovac(&self) -> bool {
        self.ptrmaps
    }

    /// The connection's auto-vacuum mode (v0.16, `autovacuum`): 0
    /// none, 1 full, 2 incremental (`PRAGMA auto_vacuum`).
    #[cfg(feature = "autovacuum")]
    pub fn av_mode(&self) -> u8 {
        self.av_mode
    }

    /// Set the connection's auto-vacuum mode (v0.16, `autovacuum`):
    /// a non-zero mode means the file carries pointer maps.
    #[cfg(feature = "autovacuum")]
    pub(crate) fn set_av_mode(&mut self, mode: u8) {
        self.av_mode = mode;
        self.ptrmaps = mode != 0;
    }

    /// The parsed header, for the page moves of `crate::autovac`
    /// (v0.16, `autovacuum`): freelist head and count, page count.
    #[cfg(feature = "autovacuum")]
    pub(crate) fn header_mut(&mut self) -> &mut DbHeader {
        &mut self.header
    }

    /// One more page at the end of an auto-vacuum file (v0.16,
    /// `autovacuum`; the pin's `allocateBtreePage` growing the
    /// file): the lock-byte page is skipped, and a pointer-map
    /// position becomes a zeroed pointer-map page with the page
    /// after it allocated. A page an earlier truncation of this
    /// transaction cut off (`PRAGMA incremental_vacuum`) still holds
    /// what a rollback or `ROLLBACK TO` restores, so it is journaled
    /// and recorded for the savepoints before it is reused
    /// (`Pager::grow_frame`).
    #[cfg(feature = "autovacuum")]
    pub async fn grow_page(&mut self) -> Result<(u32, usize), S::Error> {
        self.begin_write().await?;
        let (usable, ps) = (self.usable(), self.header.page_size);
        let pend = crate::autovac::pending_page(ps);
        let mut page = self
            .header
            .page_count
            .checked_add(1)
            .ok_or(Error::Unsupported)?;
        if page == pend {
            page += 1;
        }
        #[cfg(feature = "sql")]
        self.check_max_page(page)?;
        if crate::autovac::is_ptrmap(usable, ps, page) {
            self.header.page_count = page;
            self.grow_frame(page).await?;
            page += 1;
            if page == pend {
                page += 1;
            }
        }
        self.header.page_count = page;
        self.grow_frame(page).await
    }

    /// A zeroed, dirty frame for `page`, which `grow_page` just
    /// counted back into the file (v0.16, `autovacuum`). A page past
    /// the transaction's original size that it never wrote is new
    /// (`fresh_frame`: nothing to keep). Any other was cut off the
    /// end earlier in this transaction, and the file still holds its
    /// image — truncation waits for the commit (`DeleteJournal`) —
    /// so it goes through `dirty_page` (journal record, savepoint
    /// record) first. This is the only place a cut-off page is
    /// written again; a page cut off and never reused needs no
    /// journal record at all (the pin's rule: its free leaves are
    /// fetched without content, its truncation follows the
    /// journal's deletion).
    #[cfg(feature = "autovacuum")]
    async fn grow_frame(&mut self, page: u32) -> Result<(u32, usize), S::Error> {
        if page <= self.orig_page_count || self.dirty.contains(&page) {
            let idx = self.dirty_page(page).await?;
            for b in self.frames[idx].data.iter_mut() {
                *b = 0;
            }
            return Ok((page, idx));
        }
        self.fresh_frame(page).await
    }

    /// The next salt bits for the log (v0.16, `wal`): the nonce
    /// stream (the Config-supplied seed mixed with a counter).
    #[cfg(any(feature = "wal", feature = "attach"))]
    fn rand64(&mut self) -> u64 {
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        let mut x = self.nonce_seed ^ self.nonce_counter.wrapping_mul(0x9e37_79b1_85eb_ca87);
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^ (x >> 33)
    }

    /// The database is in WAL mode (v0.16, `wal`).
    #[cfg(feature = "wal")]
    pub fn wal_mode(&self) -> bool {
        self.wal.is_some()
    }

    /// The log's last committed frame and the frames checkpointed so
    /// far, in WAL mode (v0.16, `wal`).
    #[cfg(feature = "wal")]
    pub fn wal_frames(&self) -> Option<(u32, u32)> {
        self.wal.as_ref().map(|w| (w.mx_frame, w.backfill))
    }

    /// Whether a page was read since `clear_touched` (v0.16, `wal`).
    #[cfg(feature = "wal")]
    pub fn touched(&self) -> bool {
        self.touched
    }

    /// Start watching for page reads (v0.16, `wal`: at `BEGIN`).
    #[cfg(feature = "wal")]
    pub fn clear_touched(&mut self) {
        self.touched = false;
    }

    /// Count a read of the database as the pin's first checkpoint
    /// after entering WAL mode makes one (it opens its log with a
    /// `PRAGMA table_list`; v0.16, `wal`). Returns whether it did.
    #[cfg(feature = "wal")]
    pub fn open_fresh_wal(&mut self) -> bool {
        let fresh = self.wal_fresh && self.wal.is_some();
        if fresh {
            self.touched = true;
            self.wal_fresh = false;
        }
        fresh
    }

    /// Delete the journal file a WAL-mode transaction used for its
    /// savepoint area (v0.16, `wal`; best effort: what is left has a
    /// zero first sector, which no recovery takes for a journal).
    #[cfg(feature = "wal")]
    async fn drop_sp_file(&mut self) {
        if self.sp_file {
            if let Some(sc) = self.sidecar.as_mut() {
                let _ = sc.delete().await;
            }
            self.sp_file = false;
        }
    }

    /// A WAL-mode transaction is over, its frames published or
    /// forgotten (v0.16, `wal`): the cache keeps its (now clean)
    /// pages.
    #[cfg(feature = "wal")]
    async fn end_txn(&mut self) {
        for f in self.frames.iter_mut() {
            f.dirty = false;
        }
        self.dirty.clear();
        self.journaled.clear();
        self.journal_len = 0;
        self.spilled = false;
        self.txn_header = None;
        self.stage = CommitStage::Idle;
        self.txn_arena.reset();
        self.sp_clear();
        self.drop_sp_file().await;
        #[cfg(feature = "locking")]
        self.write_over(true);
    }

    /// The automatic checkpoint after a commit (v0.16, `wal`): a
    /// PASSIVE one once the log holds `wal_autocheckpoint` frames or
    /// more, as the pin's default WAL hook runs. Its failure does not
    /// undo the commit (the pin ignores it too); the frames stay in
    /// the log for the next checkpoint.
    #[cfg(feature = "wal")]
    async fn auto_checkpoint(&mut self) {
        let n = self.wal_cfg.autocheckpoint;
        if n > 0 && self.wal.as_ref().is_some_and(|w| w.mx_frame >= n) {
            // A shared log's checkpoint waits until this connection
            // reads it no more (`share::settle`).
            #[cfg(feature = "locking")]
            if self.shared() && self.wal.as_ref().is_some_and(crate::wal::Wal::is_shared) {
                self.share.ckpt_due = true;
                return;
            }
            let _ = self.checkpoint(Checkpoint::Passive).await;
        }
    }

    /// Copy the log's committed frames into the database file
    /// (v0.16, `wal`; `PRAGMA wal_checkpoint`): the log is synced,
    /// each page's newest frame not yet copied is written, the file
    /// is cut to the committed size and synced (`synchronous = OFF`
    /// skips the syncs). The next write transaction then restarts
    /// the log; TRUNCATE also empties the `-wal` file now. Returns
    /// the pin's (log, checkpointed) frame counts, or `None` when
    /// the database is not in WAL mode. No transaction may be open.
    #[cfg(feature = "wal")]
    pub async fn checkpoint(&mut self, mode: Checkpoint) -> Result<Option<(u32, u32)>, S::Error> {
        if self.stage != CommitStage::Idle {
            return Err(Error::OperationInFlight);
        }
        let sync = self.wal_cfg.sync >= 2;
        let ps = self.header.page_size as usize;
        let Some(w) = self.wal.as_mut() else {
            return Ok(None);
        };
        if w.mx_frame > w.backfill {
            if sync {
                w.sync().await?;
            }
            let mut buf: AVec<u8> = AVec::with_capacity(ps);
            buf.extend_from_slice(&alloc::vec![0u8; ps]);
            let (from, n) = (w.backfill, w.n_page);
            for &(page, frame) in w.committed_frames() {
                if frame <= from || page > n || page == 0 {
                    continue;
                }
                w.read_page(frame, buf.as_mut_slice()).await?;
                self.storage
                    .write_at(u64::from(page - 1) * ps as u64, buf.as_slice())
                    .await
                    .map_err(Error::Storage)?;
            }
            let want = u64::from(n) * ps as u64;
            if self.storage.len().await.map_err(Error::Storage)? != want {
                self.storage.set_len(want).await.map_err(Error::Storage)?;
            }
            if sync {
                self.storage.sync().await.map_err(Error::Storage)?;
            }
            w.backfill = w.mx_frame;
        }
        if mode == Checkpoint::Truncate && w.backfill == w.mx_frame {
            w.file.set_len(0).await.map_err(Error::Storage)?;
            if sync {
                w.sync().await?;
            }
            w.truncated();
        }
        Ok(Some((w.mx_frame, w.backfill)))
    }

    /// VACUUM's image in WAL mode (v0.16, `wal`): every page appended
    /// to the log as one transaction, whose commit frame says the new
    /// size; the database file changes only at the next checkpoint.
    /// The page size cannot change in WAL mode (the caller keeps it).
    #[cfg(feature = "wal")]
    async fn replace_image_wal(
        &mut self,
        img: &[u8],
        new_header: DbHeader,
    ) -> Result<(), S::Error> {
        let ps = self.header.page_size as usize;
        if new_header.page_size as usize != ps {
            return Err(Error::Unsupported);
        }
        self.begin_write().await?;
        let n = new_header.page_count;
        let r = self.append_image(img, ps, n).await;
        if let Err(e) = r {
            let _ = self.rollback().await;
            return Err(e);
        }
        let limit = self.wal_cfg.size_limit;
        #[cfg(feature = "locking")]
        if let Some(w) = self.wal.as_mut().filter(|w| w.is_shared())
            && let Err(e) = share::boxed(w.publish(n)).await
        {
            let _ = self.rollback().await;
            return Err(e);
        }
        if let Some(w) = self.wal.as_mut() {
            w.committed(n, limit).await;
        }
        self.header = new_header;
        self.orig_page_count = n;
        for f in self.frames.iter_mut() {
            f.page = 0;
        }
        self.end_txn().await;
        self.auto_checkpoint().await;
        Ok(())
    }

    /// `replace_image_wal`'s frames, then the log's sync.
    #[cfg(feature = "wal")]
    async fn append_image(&mut self, img: &[u8], ps: usize, n: u32) -> Result<(), S::Error> {
        let sync = self.wal_cfg.sync >= 3;
        for page in 1..=n {
            let at = (page as usize - 1) * ps;
            let chunk = img
                .get(at..at + ps)
                .ok_or(Error::CorruptPage { page: page.into() })?;
            let rand = self.rand64();
            let commit = if page == n { n } else { 0 };
            let Some(w) = self.wal.as_mut() else {
                return Err(Error::OperationInFlight);
            };
            w.append(page, chunk, commit, rand, sync).await?;
        }
        self.stage = CommitStage::WalSync;
        if sync && let Some(w) = self.wal.as_mut() {
            w.sync().await?;
        }
        Ok(())
    }

    /// Write `vals` at page 1's offset `off` (bytes 18 / 19, v0.16
    /// `wal`) as one rollback-journal transaction of its own, unless
    /// they are already there.
    #[cfg(feature = "wal")]
    async fn set_file_version(&mut self, v: u8) -> Result<(), S::Error> {
        let i1 = self.load(1).await?;
        if self.frames[i1].data.get(18..20) == Some(&[v, v][..]) {
            return Ok(());
        }
        let idx = self.dirty_page(1).await?;
        if let Some(d) = self.frames[idx].data.get_mut(18..20) {
            d.copy_from_slice(&[v, v]);
        }
        if let Err(e) = self.drive_commit().await {
            let _ = self.rollback().await;
            return Err(e);
        }
        Ok(())
    }

    /// Enter WAL mode (v0.16, `wal`; `PRAGMA journal_mode = WAL`):
    /// page 1's file-format bytes (18, 19) become 2 in a
    /// rollback-journal transaction, as the pin writes them, then
    /// writes go to the `-wal` log. A log already beside the file
    /// held no frames hipp would read (else it opened in WAL mode):
    /// it is reused from a new generation. No transaction may be
    /// open; a database another process holds is `DatabaseBusy`.
    #[cfg(feature = "wal")]
    pub async fn enter_wal(&mut self) -> Result<(), S::Error> {
        if self.wal.is_some() {
            return Ok(());
        }
        if self.stage != CommitStage::Idle {
            return Err(Error::OperationInFlight);
        }
        #[cfg(feature = "locking")]
        if self.shared() {
            return share::boxed(self.enter_wal_shared()).await;
        }
        if !self.storage.claim_wal() {
            return Err(Error::DatabaseBusy);
        }
        let w = match self.open_new_wal().await {
            Ok(w) => w,
            Err(e) => {
                self.storage.release_wal();
                return Err(e);
            }
        };
        self.wal = Some(w);
        self.wal_fresh = true;
        // The pin resets its cache to open the log (v0.17, `sql`).
        #[cfg(feature = "sql")]
        {
            self.data_version = self.data_version.wrapping_add(1);
        }
        Ok(())
    }

    /// `enter_wal`'s switch once the database is claimed: bytes 18 /
    /// 19 written, the log opened from a new generation.
    #[cfg(feature = "wal")]
    async fn open_new_wal(&mut self) -> Result<crate::wal::Wal<S::Sidecar>, S::Error> {
        self.set_file_version(2).await?;
        let sc = self
            .storage
            .sidecar(Sidecar::Wal)
            .await
            .map_err(Error::Storage)?;
        let mut w = crate::wal::Wal::recover(sc, self.header.page_size).await?;
        w.truncated();
        w.set_page_size(self.header.page_size);
        Ok(w)
    }

    /// Checkpoint everything, then delete the log and a stale `-shm`
    /// (v0.16, `wal`), as the pin's last connection does at close
    /// and on leaving WAL mode. Returns whether the database was in
    /// WAL mode. On a failure the log stays (and the database stays
    /// in WAL mode), so nothing committed is lost.
    #[cfg(feature = "wal")]
    async fn retire_wal(&mut self) -> Result<bool, S::Error> {
        if self.checkpoint(Checkpoint::Passive).await?.is_none() {
            return Ok(false);
        }
        let Some(mut w) = self.wal.take() else {
            return Ok(false);
        };
        if let Err(e) = w.file.delete().await {
            self.wal = Some(w);
            return Err(Error::Storage(e));
        }
        let mut shm = self
            .storage
            .sidecar(Sidecar::Shm)
            .await
            .map_err(Error::Storage)?;
        if shm.existed() {
            shm.delete().await.map_err(Error::Storage)?;
        }
        self.storage.release_wal();
        Ok(true)
    }

    /// Leave WAL mode (v0.16, `wal`; `PRAGMA journal_mode = DELETE`):
    /// checkpoint, delete the log, then write file-format bytes 1 in
    /// a rollback-journal transaction, the pin's order — a crash in
    /// between leaves a complete database still marked WAL, with no
    /// log. No transaction may be open.
    #[cfg(feature = "wal")]
    pub async fn leave_wal(&mut self) -> Result<(), S::Error> {
        if self.stage != CommitStage::Idle {
            return Err(Error::OperationInFlight);
        }
        #[cfg(feature = "locking")]
        if self.shared() {
            return share::boxed(self.leave_wal_shared()).await;
        }
        if self.retire_wal().await? {
            self.set_file_version(1).await?;
        }
        Ok(())
    }

    /// Close the database (v0.16, `wal`; `Connection::close`): in WAL
    /// mode, checkpoint and delete the log as the pin does. Any open
    /// transaction is rolled back first.
    #[cfg(feature = "wal")]
    pub async fn close_wal(&mut self) -> Result<(), S::Error> {
        if self.stage != CommitStage::Idle {
            self.rollback().await?;
        }
        #[cfg(feature = "locking")]
        if self.shared() {
            #[cfg(feature = "journal_modes")]
            self.drop_kept_journal().await;
            return share::boxed(self.close_shared()).await;
        }
        self.retire_wal().await.map(|_| ())
    }

    /// Page pool bytes (for §4.1 accounting by the session layer).
    pub fn pool_bytes(&self) -> usize {
        self.cache_cap * self.header.page_size as usize
    }
}

/// The I/O a sync page access waits for (ADR 0005 Stage 2, `vm`):
/// the page to read, or a dirty frame to spill to make room for it.
#[cfg(feature = "vm")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Io {
    Read(u32),
    Spill,
}

/// The pages a VM opcode has read so far (ADR 0005 Stage 2, `vm`;
/// `PagerCore::get`), so that it reads the same bytes when it runs
/// again after a miss. While the opcode only hits, they are the
/// frames' page numbers; the miss that ends the run copies those
/// frames here, so the driver may then evict any frame and the next
/// run still finds every page it read before the miss. The opcode
/// therefore needs one free frame, not one per page of its descent,
/// and a cache of a single frame completes it. Cleared when the
/// opcode completes (or the program resets), so a copy never
/// outlives the opcode that took it.
#[cfg(feature = "vm")]
#[derive(Default)]
pub(crate) struct Held {
    pages: AVec<u32>,
    imgs: AVec<(u32, AVec<u8>)>,
}

#[cfg(feature = "vm")]
impl Held {
    /// Forget every page (the opcode completed).
    pub(crate) fn clear(&mut self) {
        self.pages.clear();
        self.imgs.clear();
    }
}

/// The pager as the VM sees it (ADR 0005 Stage 2, `vm`): the page
/// cache and the header fields reads need, with no storage type, so
/// everything above it is monomorphic. A hit returns the page's
/// bytes; a miss names the I/O the driver must do
/// (`Pager::vm_service`) and changes no VM state, so the opcode that
/// asked simply runs again.
#[cfg(feature = "vm")]
pub(crate) struct PagerCore<'a> {
    frames: &'a mut [Frame],
    page_count: u32,
    usable: u32,
    enc: crate::record::TextEnc,
    #[cfg(feature = "wal")]
    touched: &'a mut bool,
    #[cfg(feature = "wal")]
    wal_fresh: &'a mut bool,
}

#[cfg(feature = "vm")]
impl PagerCore<'_> {
    /// Usable bytes per page.
    pub(crate) fn usable(&self) -> u32 {
        self.usable
    }
    /// Pages in the database.
    pub(crate) fn page_count(&self) -> u32 {
        self.page_count
    }
    /// The database's text encoding.
    pub(crate) fn text_enc(&self) -> crate::record::TextEnc {
        self.enc
    }

    /// The bytes of `page`: from the opcode's copies in `held` when
    /// it read the page before a miss, else from its cache frame,
    /// which `keep` records in `held` (a page the opcode reads again
    /// when it runs again; a payload's overflow pages are copied by
    /// the cursor instead). A miss copies the frames `held` records,
    /// then returns the I/O to do: `Read` when an empty or clean
    /// frame can take the page, `Spill` when only dirty ones can;
    /// with no frame at all the cache is `CacheExhausted`, as `load`
    /// reports it.
    pub(crate) fn get<'s>(
        &'s mut self,
        page: u32,
        held: &'s mut Held,
        keep: bool,
    ) -> Result<core::result::Result<&'s [u8], Io>, ()> {
        if page == 0 || page > self.page_count {
            return Err(Error::PageOutOfRange { page: page.into() });
        }
        if let Some(i) = held.imgs.iter().position(|(p, _)| *p == page) {
            return Ok(Ok(held
                .imgs
                .as_slice()
                .get(i)
                .map_or(&[], |(_, b)| b.as_slice())));
        }
        if let Some(i) = self.frames.iter().position(|f| f.page == page) {
            #[cfg(feature = "wal")]
            {
                *self.touched = true;
                *self.wal_fresh = false;
            }
            if keep && !held.pages.as_slice().contains(&page) {
                held.pages.push(page);
            }
            return Ok(Ok(match self.frames.get_mut(i) {
                Some(f) => {
                    f.clock_ref = true;
                    f.data.as_slice()
                }
                None => &[],
            }));
        }
        for &p in held.pages.as_slice() {
            if let Some(f) = self.frames.iter().find(|f| f.page == p) {
                let mut img = AVec::with_capacity(f.data.len());
                img.extend_from_slice(f.data.as_slice());
                held.imgs.push((p, img));
            }
        }
        held.pages.clear();
        if self.frames.iter().any(|f| f.page == 0 || !f.dirty) {
            return Ok(Err(Io::Read(page)));
        }
        if self.frames.iter().any(|f| f.dirty) {
            return Ok(Err(Io::Spill));
        }
        Err(Error::CacheExhausted)
    }
}

/// Open the database's write-ahead log when it is in WAL mode
/// (v0.16, `wal`): page 1 says so (bytes 18 / 19 = 2), or a non-empty
/// `-wal` file sits beside it (the pin then reads it whatever page 1
/// says). The committed frames' page 1 replaces `probe` and `header`,
/// whose page count becomes the last commit's size. A database
/// another process holds is `DatabaseBusy`.
#[cfg(feature = "wal")]
async fn open_wal<S: Storage>(
    storage: &mut S,
    probe: &mut [u8; 100],
    header: &mut DbHeader,
) -> Result<Option<crate::wal::Wal<S::Sidecar>>, S::Error> {
    let sc = storage
        .sidecar(Sidecar::Wal)
        .await
        .map_err(Error::Storage)?;
    if probe[18] != 2 && probe[19] != 2 {
        let len = if sc.existed() {
            sc.len().await.map_err(Error::Storage)?
        } else {
            0
        };
        if len == 0 {
            return Ok(None);
        }
    }
    if !storage.claim_wal() {
        return Err(Error::DatabaseBusy);
    }
    let mut w = crate::wal::Wal::recover(sc, header.page_size).await?;
    if w.mx_frame == 0 {
        w.set_page_size(header.page_size);
        return Ok(Some(w));
    }
    let ps = w.page_size();
    if let Some(f) = w.lookup(1) {
        let mut img: AVec<u8> = AVec::with_capacity(ps as usize);
        img.extend_from_slice(&alloc::vec![0u8; ps as usize]);
        w.read_page(f, img.as_mut_slice()).await?;
        probe.copy_from_slice(img.as_slice().get(..100).ok_or(Error::TruncatedHeader)?);
    }
    *header = parse_db_header::<S::Error>(&probe[..], u64::from(w.n_page) * u64::from(ps))?;
    if header.page_size != ps {
        return Err(Error::CorruptPage { page: 1.into() });
    }
    header.page_count = w.n_page;
    Ok(Some(w))
}

/// Replay a hot rollback journal over the main file (SPEC §5.3.4),
/// then truncate to the journal's recorded original size, sync, and
/// delete the journal. Returns whether a valid journal was found.
/// Segmented journals (page-count > 0 with repeated headers) are
/// handled; hipp's own journals are single-segment (count = -1).
/// The super-journal name at a journal's end, if its pointer record
/// is there and checks out (v0.16, `sql`: below it every hot journal
/// is rolled back, as before) (the pin's `readSuperJournal`: length,
/// checksum and magic in the last 16 bytes, the name before them).
#[cfg(feature = "sql")]
async fn read_super<F: crate::storage::SidecarFile>(
    j: &mut F,
    jlen: u64,
) -> Result<Option<AVec<u8>>, F::Error> {
    if jlen < 16 {
        return Ok(None);
    }
    let mut tail = [0u8; 16];
    j.read_at(jlen - 16, &mut tail)
        .await
        .map_err(Error::Storage)?;
    let len = u64::from(be_u32(&tail, 0));
    if tail[8..16] != JOURNAL_MAGIC || len == 0 || len > jlen - 16 || len > 4096 {
        return Ok(None);
    }
    let mut name = AVec::new();
    for _ in 0..len {
        name.push(0u8);
    }
    j.read_at(jlen - 16 - len, name.as_mut_slice())
        .await
        .map_err(Error::Storage)?;
    if super_cksum(name.as_slice()) != be_u32(&tail, 4) {
        return Ok(None);
    }
    // A NUL ends the name, as in the pin's C string.
    if let Some(z) = name.iter().position(|&b| b == 0) {
        name.truncate(z);
    }
    Ok(if name.is_empty() { None } else { Some(name) })
}

/// [`roll_back_hot!`] for `share`.
#[cfg(feature = "locking")]
async fn roll_back_hot<S: Storage>(
    storage: &mut S,
    sidecar: &mut S::Sidecar,
    jlen: u64,
) -> Result<bool, S::Error> {
    Ok(roll_back_hot!(storage, sidecar, jlen))
}

/// Delete super-journal `name` unless a journal it lists still points
/// at it (the pin's `pager_delsuper`, after a rollback).
#[cfg(feature = "sql")]
async fn del_super<S: Storage>(storage: &mut S, name: &[u8]) -> Result<(), S::Error> {
    let Some(mut sup) = storage.open_named(name).await.map_err(Error::Storage)? else {
        return Ok(());
    };
    if !sup.existed() {
        return Ok(());
    }
    let n = sup.len().await.map_err(Error::Storage)?;
    let mut body = AVec::new();
    for _ in 0..n.min(1 << 20) {
        body.push(0u8);
    }
    sup.read_at(0, body.as_mut_slice())
        .await
        .map_err(Error::Storage)?;
    for child in body.as_slice().split(|&b| b == 0) {
        if child.is_empty() {
            continue;
        }
        let Some(mut j) = storage.open_named(child).await.map_err(Error::Storage)? else {
            continue;
        };
        if !j.existed() {
            continue;
        }
        let jl = j.len().await.map_err(Error::Storage)?;
        if read_super(&mut j, jl)
            .await?
            .is_some_and(|s| s.as_slice() == name)
        {
            return Ok(());
        }
    }
    sup.delete().await.map_err(Error::Storage)
}

async fn replay_journal<S: Storage, J: SidecarFile<Error = S::Error>>(
    storage: &mut S,
    sidecar: &mut J,
    jlen: u64,
) -> Result<bool, S::Error> {
    let mut hdr = [0u8; 28];
    if jlen < u64::from(SECTOR_SIZE) {
        // Too short to hold a header sector: not a hot journal.
        sidecar.delete().await.map_err(Error::Storage)?;
        return Ok(false);
    }
    sidecar.read_at(0, &mut hdr).await.map_err(Error::Storage)?;
    if hdr[0..8] != JOURNAL_MAGIC {
        // Not hot (SQLite commits can also be header-zeroing).
        sidecar.delete().await.map_err(Error::Storage)?;
        return Ok(false);
    }
    let mut seg_count = be_u32(&hdr, 8) as i64;
    let mut nonce = be_u32(&hdr, 12);
    let orig_pages = be_u32(&hdr, 16);
    let sector = u64::from(be_u32(&hdr, 20)).max(1);
    let page_size = be_u32(&hdr, 24) as usize;
    if page_size == 0 {
        return Err(Error::CorruptJournal);
    }
    let mut off = sector;
    let rec_len = 8 + page_size as u64;
    loop {
        if seg_count == 0 {
            // Segment exhausted: align to the next sector and read a
            // fresh header (same page/sector sizes, new nonce/count).
            off = off.div_ceil(sector) * sector;
            if off + 28 > jlen {
                break;
            }
            sidecar
                .read_at(off, &mut hdr)
                .await
                .map_err(Error::Storage)?;
            if hdr[0..8] != JOURNAL_MAGIC {
                break;
            }
            seg_count = be_u32(&hdr, 8) as i64;
            nonce = be_u32(&hdr, 12);
            off += sector;
            continue;
        }
        if off + rec_len > jlen {
            break; // incomplete tail record — the rest is stale
        }
        let mut tag = [0u8; 4];
        sidecar
            .read_at(off, &mut tag)
            .await
            .map_err(Error::Storage)?;
        let page = be_u32(&tag, 0);
        let mut img = alloc::vec![0u8; page_size];
        sidecar
            .read_at(off + 4, &mut img)
            .await
            .map_err(Error::Storage)?;
        let mut ck = [0u8; 4];
        sidecar
            .read_at(off + 4 + page_size as u64, &mut ck)
            .await
            .map_err(Error::Storage)?;
        let stored = be_u32(&ck, 0);
        if stored != journal_checksum(nonce, &img) {
            break; // stale/torn record — stop, as SQLite does
        }
        if page == 0 || page > orig_pages {
            break;
        }
        storage
            .write_at(u64::from(page - 1) * page_size as u64, &img)
            .await
            .map_err(Error::Storage)?;
        off += rec_len;
        if seg_count > 0 {
            seg_count -= 1;
        }
    }
    storage
        .set_len(u64::from(orig_pages) * page_size as u64)
        .await
        .map_err(Error::Storage)?;
    storage.sync().await.map_err(Error::Storage)?;
    sidecar.delete().await.map_err(Error::Storage)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the `autovacuum` leaf an auto-vacuum file (offset 52
    /// non-zero) opens for reading but no write transaction begins
    /// on it (v0.16): its pointer maps would go stale.
    #[cfg(all(feature = "sql", not(feature = "autovacuum")))]
    #[test]
    fn auto_vacuum_file_refused_without_leaf() {
        use crate::storage::{MemStorage, block_on};
        for incr in [0u32, 1] {
            let mut img = initial_page1(4096);
            put_be_u32(&mut img, 44, 4);
            put_be_u32(&mut img, 56, 1);
            put_be_u32(&mut img, 52, 1);
            put_be_u32(&mut img, 64, incr);
            let mem = MemStorage::new();
            mem.set_snapshot(img.clone());
            block_on(async {
                let arena = Arena::new(crate::error::Scope::Transaction, 1024, 1 << 20);
                let (mut p, created) = Pager::open(mem.clone(), 4, 4096, 7, arena)
                    .await
                    .expect("open");
                assert!(!created);
                assert_eq!(p.header().auto_vacuum, 1 + incr as u8);
                assert!(p.load(1).await.is_ok(), "reads work");
                assert!(matches!(
                    p.begin_write().await,
                    Err(Error::AutoVacuumUnsupported)
                ));
                assert!(matches!(
                    p.alloc_page(0).await,
                    Err(Error::AutoVacuumUnsupported)
                ));
            });
            assert_eq!(mem.snapshot(), img, "the file is untouched");
        }
    }

    /// A WAL header (file-format bytes 18 / 19 = 2) is refused cleanly
    /// without the `wal` leaf — never read from the possibly stale
    /// database file — and parsed with it (v0.16).
    #[test]
    fn wal_header() {
        for (w, r) in [(2u8, 2u8), (1, 2), (2, 1)] {
            let mut p = initial_page1(4096);
            p[18] = w;
            p[19] = r;
            let h = parse_db_header::<()>(&p, 4096);
            #[cfg(not(feature = "wal"))]
            assert!(matches!(h, Err(Error::WalUnsupported)), "{w}/{r}");
            #[cfg(feature = "wal")]
            assert!(h.is_ok(), "{w}/{r}");
        }
    }

    /// Without the `wal` leaf a WAL-mode database is refused at open,
    /// whatever its `-wal` holds (v0.16).
    #[cfg(not(feature = "wal"))]
    #[test]
    fn wal_database_refused_at_open() {
        let mut p = initial_page1(4096);
        p[18] = 2;
        p[19] = 2;
        let mem = crate::storage::MemStorage::from_bytes(p);
        let r = crate::storage::block_on(Pager::open(
            mem,
            4,
            4096,
            1,
            Arena::new(crate::error::Scope::Transaction, 1024, 4096),
        ));
        assert!(matches!(r, Err(Error::WalUnsupported)));
    }

    /// A non-empty `-wal` beside a rollback-mode header (v0.16 review
    /// fix): the pin opens such a database in WAL mode and commits
    /// into the log, so without the `wal` leaf it is refused
    /// (`Storage::log_beside`) — it was read stale, and written under
    /// the log. With the leaf a log of no valid frames leaves the
    /// main file as it is, and one beside an empty file is deleted,
    /// as on the pin.
    #[test]
    fn log_beside_rollback_header() {
        use crate::storage::MemStorage;
        fn open<S: Storage>(s: S) -> Result<(), S::Error> {
            crate::storage::block_on(Pager::open(
                s,
                4,
                4096,
                1,
                Arena::new(crate::error::Scope::Transaction, 1024, 4096),
            ))
            .map(|_| ())
        }
        /// MemStorage with a log beside it, as `log_beside` sees one.
        struct Logged(MemStorage);
        impl Storage for Logged {
            type Error = crate::storage::MemError;
            type Sidecar = crate::storage::MemSidecar;
            async fn len(&self) -> core::result::Result<u64, Self::Error> {
                self.0.len().await
            }
            async fn read_at(&self, o: u64, b: &mut [u8]) -> core::result::Result<(), Self::Error> {
                self.0.read_at(o, b).await
            }
            async fn write_at(
                &mut self,
                o: u64,
                b: &[u8],
            ) -> core::result::Result<(), Self::Error> {
                self.0.write_at(o, b).await
            }
            async fn set_len(&mut self, l: u64) -> core::result::Result<(), Self::Error> {
                self.0.set_len(l).await
            }
            async fn sync(&mut self) -> core::result::Result<(), Self::Error> {
                self.0.sync().await
            }
            async fn sidecar(
                &mut self,
                k: Sidecar,
            ) -> core::result::Result<Self::Sidecar, Self::Error> {
                self.0.sidecar(k).await
            }
            fn log_beside(&self) -> bool {
                true
            }
        }
        let r = open(Logged(MemStorage::from_bytes(initial_page1(4096))));
        #[cfg(not(feature = "wal"))]
        assert!(matches!(r, Err(Error::WalUnsupported)));
        #[cfg(feature = "wal")]
        assert!(r.is_ok());
        assert!(open(MemStorage::from_bytes(initial_page1(4096))).is_ok());
        #[cfg(feature = "wal")]
        {
            let mem = MemStorage::from_bytes(initial_page1(4096));
            mem.set_wal(Some(alloc::vec![7u8; 100]));
            assert!(open(mem.clone()).is_ok());
            assert!(mem.wal_snapshot().is_some());
            let mem = MemStorage::new();
            mem.set_wal(Some(alloc::vec![7u8; 100]));
            assert!(open(mem.clone()).is_ok());
            assert!(mem.wal_snapshot().is_none());
        }
    }

    /// A UTF-16 header (offset 56 = 2 / 3) is refused cleanly
    /// without the `utf16` leaf — never read as UTF-8 — and opens
    /// with it (v0.16).
    #[test]
    fn utf16_header() {
        for code in [2u32, 3] {
            let mut p = initial_page1(4096);
            put_be_u32(&mut p, 56, code);
            let r = parse_db_header::<()>(&p, 4096);
            #[cfg(not(feature = "utf16"))]
            assert!(matches!(r, Err(Error::UnsupportedEncoding)));
            #[cfg(feature = "utf16")]
            assert_eq!(
                r.ok().map(|h| enc_code(h.text_enc)),
                Some(code),
                "encoding {code}"
            );
        }
    }
}
