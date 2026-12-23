//! The settings pragmas (leaf `pragma_settings`, v0.17, #55): the
//! pin's flag pragmas (`PragTyp_FLAG`) and its other stored values.
//!
//! What has an effect here, as on the pin:
//! - `full_column_names` / `short_column_names` name result columns
//!   (`session::colnames`);
//! - `count_changes` makes a top-level INSERT / UPDATE / DELETE return
//!   its row count (`Statement::count_label`);
//! - `reverse_unordered_selects` reads every loop with no order to
//!   deliver backwards (`session::xindex`, `session::join`);
//! - `automatic_index` off plans no automatic index (`session::join`);
//! - `legacy_alter_table` leaves the other objects' text alone when a
//!   table is renamed (`session::alter`);
//! - `trusted_schema` off refuses a schema object that uses a virtual
//!   table or function not known to be innocuous (`session::trust`);
//! - `default_cache_size` is stored in the file (header offset 48).
//!
//! The rest are stored and reported only, since hipp has nothing for
//! them to change: `fullfsync`, `checkpoint_fullfsync` (its storage
//! has one sync), `empty_result_callbacks` (an API hipp has not),
//! `read_uncommitted` (no shared cache), `cache_spill` (the page pool
//! is `Config::cache_pages`), the heap limits (allocation is the
//! caller's allocator's), `threads` (0, as on the single-threaded
//! pin), `temp_store_directory` (the TEMP database is in memory).

use super::pragma::{Prag, PragmaPlan, Rows, atoi, dec_or_hex, get_int32, int, row1, text};
use super::*;
use crate::pager::be_u32;

/// A boolean setting, one bit of `Env::flags` each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Flag {
    AutomaticIndex = 1,
    CheckpointFullfsync = 1 << 1,
    CountChanges = 1 << 2,
    EmptyResultCallbacks = 1 << 3,
    FullColumnNames = 1 << 4,
    Fullfsync = 1 << 5,
    LegacyAlterTable = 1 << 6,
    ReadUncommitted = 1 << 7,
    ReverseUnordered = 1 << 8,
    ShortColumnNames = 1 << 9,
    TrustedSchema = 1 << 10,
    /// `cache_spill`'s on / off half (its size is per database).
    CacheSpill = 1 << 11,
}

/// A new connection's flags, the pin's library defaults.
pub(crate) const DEFAULT_FLAGS: u32 = Flag::AutomaticIndex as u32
    | Flag::ShortColumnNames as u32
    | Flag::TrustedSchema as u32
    | Flag::CacheSpill as u32;

/// A pragma of this leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    Flag(Flag),
    CacheSpill,
    DefaultCacheSize,
    HardHeapLimit,
    ShrinkMemory,
    SoftHeapLimit,
    TempStoreDirectory,
    Threads,
}

pub(super) const SETTINGS: &[(&str, Prag)] = &[
    ("automatic_index", flag(Flag::AutomaticIndex)),
    ("cache_spill", Prag::Set(Setting::CacheSpill)),
    ("checkpoint_fullfsync", flag(Flag::CheckpointFullfsync)),
    ("count_changes", flag(Flag::CountChanges)),
    ("default_cache_size", Prag::Set(Setting::DefaultCacheSize)),
    ("empty_result_callbacks", flag(Flag::EmptyResultCallbacks)),
    ("full_column_names", flag(Flag::FullColumnNames)),
    ("fullfsync", flag(Flag::Fullfsync)),
    ("hard_heap_limit", Prag::Set(Setting::HardHeapLimit)),
    ("legacy_alter_table", flag(Flag::LegacyAlterTable)),
    ("read_uncommitted", flag(Flag::ReadUncommitted)),
    ("reverse_unordered_selects", flag(Flag::ReverseUnordered)),
    ("short_column_names", flag(Flag::ShortColumnNames)),
    ("shrink_memory", Prag::Set(Setting::ShrinkMemory)),
    ("soft_heap_limit", Prag::Set(Setting::SoftHeapLimit)),
    (
        "temp_store_directory",
        Prag::Set(Setting::TempStoreDirectory),
    ),
    ("threads", Prag::Set(Setting::Threads)),
    ("trusted_schema", flag(Flag::TrustedSchema)),
];

const fn flag(f: Flag) -> Prag {
    Prag::Set(Setting::Flag(f))
}

/// Per-connection values that are no flag.
#[derive(Debug, Default)]
pub(super) struct Stored {
    /// `cache_spill = N` (pages, or negative for KiB); 0 when unset.
    spill: i32,
    /// `cache_size` was set, or read from the file's header.
    pub(super) cache_known: bool,
    soft_heap: i64,
    hard_heap: i64,
    temp_dir: AVec<u8>,
}

impl Setting {
    /// Of the connection, not of one database.
    pub(super) fn connection_wide(self) -> bool {
        !matches!(self, Setting::CacheSpill | Setting::DefaultCacheSize)
    }

    /// Whether the statement returns no row, and has no column: the
    /// pin's `PragFlg_NoColumns` / `PragFlg_NoColumns1`.
    pub(super) fn silent(self, set: bool) -> bool {
        match self {
            Setting::ShrinkMemory => true,
            Setting::HardHeapLimit | Setting::SoftHeapLimit | Setting::Threads => false,
            _ => set,
        }
    }

    /// No table-valued form on the pin (no `PragFlg_Result0`).
    pub(super) fn no_table(self) -> bool {
        matches!(self, Setting::ShrinkMemory | Setting::TempStoreDirectory)
    }
}

/// The pages a cache size stands for: itself, or the pages that fit
/// in `-size` KiB with the pin's 136 bytes of overhead each.
fn cache_pages(size: i32, page_size: u32) -> i64 {
    if size >= 0 {
        return i64::from(size);
    }
    let n = -1024 * i64::from(size) / (i64::from(page_size) + 136);
    n.min(1_000_000_000)
}

/// The pin's `sqlite3OsAccess(SQLITE_ACCESS_READWRITE)`, as near as
/// the standard library tells: the path exists and is not read-only.
/// Without `std` there is no file system, so no path passes.
fn writable(path: &[u8]) -> bool {
    #[cfg(feature = "std")]
    return core::str::from_utf8(path)
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .is_some_and(|m| !m.permissions().readonly());
    #[cfg(not(feature = "std"))]
    {
        let _ = path;
        false
    }
}

impl<S: Storage> Connection<S> {
    /// Whether flag `f` is on.
    pub(crate) fn setting(&self, f: Flag) -> bool {
        self.env.flags.get() & f as u32 != 0
    }

    pub(super) fn set_flag(&self, f: Flag, on: bool) {
        let v = self.env.flags.get();
        self.env
            .flags
            .set(if on { v | f as u32 } else { v & !(f as u32) });
        #[cfg(feature = "functions")]
        if f == Flag::TrustedSchema {
            self.env.notes.untrusted.set(!on);
        }
    }

    /// `PRAGMA cache_spill`'s answer: 0 when off, else the larger of
    /// the cache's pages and the spill size.
    fn spill_pages(&self) -> i64 {
        if !self.setting(Flag::CacheSpill) {
            return 0;
        }
        let ps = self.pager.page_size();
        let spill = match self.prag.stored.spill {
            0 => 1,
            n => cache_pages(n, ps),
        };
        cache_pages(self.prag.cache_size, ps).max(spill)
    }

    /// The rows of a setting that is asked for (its table-valued form
    /// included), once `load_cache_size` has run.
    pub(super) fn setting_rows(&self, s: Setting) -> Rows {
        let st = &self.prag.stored;
        row1(int(match s {
            Setting::Flag(f) => i64::from(self.setting(f)),
            Setting::CacheSpill => self.spill_pages(),
            Setting::HardHeapLimit => st.hard_heap,
            Setting::SoftHeapLimit => st.soft_heap,
            Setting::Threads => 0,
            Setting::ShrinkMemory => return AVec::new(),
            // (Read from the file by `run_setting`.)
            Setting::DefaultCacheSize => i64::from(self.prag.cache_size),
            Setting::TempStoreDirectory if st.temp_dir.is_empty() => return AVec::new(),
            Setting::TempStoreDirectory => return row1(text(st.temp_dir.as_slice())),
        }))
    }
}

impl<S: Storage> Statement<'_, S> {
    /// The file's default cache size (header offset 48, its absolute
    /// value); 0 for none.
    async fn header_cache_size(&mut self) -> Result<i32, S::Error> {
        let pager = &mut self.conn.pager;
        if pager.pristine() {
            return Ok(0);
        }
        let i = pager.load(1).await?;
        let raw = be_u32(pager.frame_data(i), 48) as i32;
        Ok(raw.checked_abs().unwrap_or(0))
    }

    /// The first use of the cache size takes the file's default, as
    /// the pin does when it reads the schema.
    pub(super) async fn load_cache_size(&mut self) -> Result<(), S::Error> {
        if !self.conn.prag.stored.cache_known {
            let n = self.header_cache_size().await?;
            if n != 0 {
                self.conn.prag.cache_size = n;
            }
            self.conn.prag.stored.cache_known = true;
        }
        Ok(())
    }

    /// Run a pragma of this leaf.
    pub(super) async fn run_setting(
        &mut self,
        s: Setting,
        p: &PragmaPlan,
    ) -> Result<Rows, S::Error> {
        if matches!(s, Setting::CacheSpill | Setting::DefaultCacheSize) {
            self.load_cache_size().await?;
        }
        let Some(arg) = p.arg.as_ref().map(|a| a.as_slice()) else {
            if s == Setting::DefaultCacheSize {
                let n = self.header_cache_size().await?;
                return Ok(row1(int(i64::from(if n == 0 { -2000 } else { n }))));
            }
            return Ok(self.conn.setting_rows(s));
        };
        match s {
            Setting::Flag(f) => self.conn.set_flag(f, super::pragma::boolean(arg)),
            Setting::CacheSpill => {
                let size = get_int32(arg);
                if let Some(n) = size.filter(|n| *n != 0) {
                    self.conn.prag.stored.spill = n;
                }
                // (A value that is no word of the pin's is the size's
                // truth: `cache_spill = -5` is on.)
                let on = super::pragma::boolean_or(arg, size != Some(0));
                self.conn.set_flag(Flag::CacheSpill, on);
            }
            Setting::DefaultCacheSize => {
                let n = atoi(arg).checked_abs().unwrap_or(0);
                self.conn.pager.set_header_u32(48, n as u32).await?;
                if !self.conn.explicit_txn {
                    auto_commit!(self.conn)?;
                }
                self.conn.prag.cache_size = n;
            }
            // The pin's `sqlite3_hard_heap_limit64`, which the pragma
            // calls only to set a limit or lower it.
            Setting::HardHeapLimit => {
                let st = &mut self.conn.prag.stored;
                if let Some(n) = dec_or_hex(arg)
                    && n > 0
                    && (st.hard_heap == 0 || st.hard_heap > n)
                {
                    st.hard_heap = n;
                    if n < st.soft_heap || st.soft_heap == 0 {
                        st.soft_heap = n;
                    }
                }
                return Ok(self.conn.setting_rows(s));
            }
            // The pin's `sqlite3_soft_heap_limit64`.
            Setting::SoftHeapLimit => {
                let st = &mut self.conn.prag.stored;
                if let Some(n) = dec_or_hex(arg).filter(|n| *n >= 0) {
                    st.soft_heap = if st.hard_heap > 0 && (n > st.hard_heap || n == 0) {
                        st.hard_heap
                    } else {
                        n
                    };
                }
                return Ok(self.conn.setting_rows(s));
            }
            Setting::Threads => return Ok(self.conn.setting_rows(s)),
            Setting::ShrinkMemory => {}
            Setting::TempStoreDirectory => {
                if !arg.is_empty() && !writable(arg) {
                    return Err(Error::Schema {
                        kind: SchemaKind::NotWritableDirectory,
                    });
                }
                if self.conn.prag.temp_store <= 1 {
                    self.conn.discard_temp()?;
                }
                self.conn.prag.stored.temp_dir = copy_vec(arg);
            }
        }
        Ok(AVec::new())
    }

    /// `PRAGMA count_changes`: the name of the one column a top-level
    /// INSERT / UPDATE / DELETE without RETURNING then has.
    pub(super) fn count_label(&self) -> Option<&'static str> {
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        if self.conn.in_program() {
            return None;
        }
        if !self.conn.setting(Flag::CountChanges) || self.has_returning() {
            return None;
        }
        match &self.plan {
            Plan::Insert { .. } => Some("rows inserted"),
            Plan::Update { .. } => Some("rows updated"),
            Plan::Delete { .. } => Some("rows deleted"),
            #[cfg(feature = "triggers")]
            Plan::Instead(ip) => Some(match ip.event {
                crate::sql::ast::TrigEvent::Insert => "rows inserted",
                crate::sql::ast::TrigEvent::Update => "rows updated",
                crate::sql::ast::TrigEvent::Delete => "rows deleted",
            }),
            #[cfg(any(feature = "rtree", feature = "fts5"))]
            Plan::Vtab(v) => v.count_label(),
            _ => None,
        }
    }
}
