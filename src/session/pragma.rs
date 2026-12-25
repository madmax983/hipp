//! PRAGMA statements and the pragma table-valued functions
//! (v0.16, `sql`).
//!
//! Grammar: `PRAGMA [main .] name [= value | (value)]`. The pin
//! ignores a name it does not know; hipp does too. A name the pin
//! knows but hipp does not implement is refused
//! (`Error::Unsupported`), as is any write hipp cannot honour —
//! never a silent no-op where the pin would act.
//!
//! Every answer is computed from hipp's own state: the database
//! header, the catalog (re-parsing stored CREATE texts for the
//! column details the catalog does not keep), and the
//! connection's pragma flags. `integrity_check` / `quick_check`
//! walk every B-tree page with the pin's checks and message
//! shapes, then check rows against NOT NULL, STRICT, CHECK and
//! the indexes.

use super::*;
use crate::arena::ABytes;
use crate::pager::{be_u16, be_u32};
use crate::record::{Affinity, decode_varint};

#[cfg(feature = "pragma_lists")]
#[path = "pragma_lists.rs"]
mod lists;

/// One implemented pragma.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Prag {
    /// `analysis_limit` (v0.17).
    AnalysisLimit,
    ApplicationId,
    AutoVacuum,
    BusyTimeout,
    CacheSize,
    CaseSensitiveLike,
    /// `cell_size_check` (v0.17).
    CellSizeCheck,
    CollationList,
    /// `compile_options` (v0.17, `pragma_lists`).
    #[cfg(feature = "pragma_lists")]
    CompileOptions,
    /// `data_version` (v0.17).
    DataVersion,
    DatabaseList,
    Encoding,
    /// `defer_foreign_keys` (v0.16, `foreign_keys`).
    #[cfg(feature = "foreign_keys")]
    DeferForeignKeys,
    /// `foreign_key_check [table]` (v0.16, `foreign_keys`).
    #[cfg(feature = "foreign_keys")]
    ForeignKeyCheck,
    ForeignKeyList,
    ForeignKeys,
    FreelistCount,
    /// `function_list` (v0.17, `pragma_lists`).
    #[cfg(feature = "pragma_lists")]
    FunctionList,
    IgnoreCheckConstraints,
    /// `incremental_vacuum [(N)]` (v0.16, `autovacuum`).
    #[cfg(feature = "autovacuum")]
    IncrementalVacuum,
    IndexInfo,
    IndexList,
    IndexXinfo,
    IntegrityCheck,
    JournalMode,
    /// `journal_size_limit` (v0.16, `wal`).
    #[cfg(feature = "wal")]
    JournalSizeLimit,
    /// `locking_mode` (v0.17, `journal_modes`).
    #[cfg(feature = "journal_modes")]
    LockingMode,
    /// `max_page_count` (v0.17).
    MaxPageCount,
    /// `mmap_size` (v0.17).
    MmapSize,
    /// `module_list` (v0.17, `pragma_lists`).
    #[cfg(feature = "pragma_lists")]
    ModuleList,
    /// `optimize [(mask)]` (v0.17).
    Optimize,
    PageCount,
    PageSize,
    /// `pragma_list` (v0.17, `pragma_lists`).
    #[cfg(feature = "pragma_lists")]
    PragmaList,
    QueryOnly,
    QuickCheck,
    RecursiveTriggers,
    /// `secure_delete` (v0.17).
    SecureDelete,
    /// `writable_schema` (v0.16 review fix, `vtab`): while on, a
    /// `.dump`'s virtual-table schema rows and shadow-table rows
    /// replay (see `Connection::plan_schema_insert`).
    #[cfg(feature = "vtab")]
    WritableSchema,
    SchemaVersion,
    /// A pragma of leaf `pragma_settings` (v0.17).
    #[cfg(feature = "pragma_settings")]
    Set(super::settings::Setting),
    Synchronous,
    TableInfo,
    TableList,
    TableXinfo,
    /// `temp_store` (v0.17).
    TempStore,
    UserVersion,
    /// `wal_autocheckpoint` (v0.16, `wal`).
    #[cfg(feature = "wal")]
    WalAutocheckpoint,
    /// `wal_checkpoint [(mode)]` (v0.16, `wal`).
    #[cfg(feature = "wal")]
    WalCheckpoint,
}

const PRAGMAS: &[(&str, Prag)] = &[
    ("analysis_limit", Prag::AnalysisLimit),
    ("application_id", Prag::ApplicationId),
    ("auto_vacuum", Prag::AutoVacuum),
    ("busy_timeout", Prag::BusyTimeout),
    ("cache_size", Prag::CacheSize),
    ("case_sensitive_like", Prag::CaseSensitiveLike),
    ("cell_size_check", Prag::CellSizeCheck),
    ("collation_list", Prag::CollationList),
    #[cfg(feature = "pragma_lists")]
    ("compile_options", Prag::CompileOptions),
    ("data_version", Prag::DataVersion),
    ("database_list", Prag::DatabaseList),
    ("encoding", Prag::Encoding),
    ("foreign_key_list", Prag::ForeignKeyList),
    ("foreign_keys", Prag::ForeignKeys),
    ("freelist_count", Prag::FreelistCount),
    #[cfg(feature = "pragma_lists")]
    ("function_list", Prag::FunctionList),
    ("ignore_check_constraints", Prag::IgnoreCheckConstraints),
    #[cfg(feature = "autovacuum")]
    ("incremental_vacuum", Prag::IncrementalVacuum),
    ("index_info", Prag::IndexInfo),
    ("index_list", Prag::IndexList),
    ("index_xinfo", Prag::IndexXinfo),
    ("integrity_check", Prag::IntegrityCheck),
    ("journal_mode", Prag::JournalMode),
    #[cfg(feature = "wal")]
    ("journal_size_limit", Prag::JournalSizeLimit),
    #[cfg(feature = "journal_modes")]
    ("locking_mode", Prag::LockingMode),
    ("max_page_count", Prag::MaxPageCount),
    ("mmap_size", Prag::MmapSize),
    #[cfg(feature = "pragma_lists")]
    ("module_list", Prag::ModuleList),
    ("optimize", Prag::Optimize),
    ("page_count", Prag::PageCount),
    ("page_size", Prag::PageSize),
    #[cfg(feature = "pragma_lists")]
    ("pragma_list", Prag::PragmaList),
    ("query_only", Prag::QueryOnly),
    ("quick_check", Prag::QuickCheck),
    ("recursive_triggers", Prag::RecursiveTriggers),
    ("schema_version", Prag::SchemaVersion),
    ("secure_delete", Prag::SecureDelete),
    ("synchronous", Prag::Synchronous),
    ("table_info", Prag::TableInfo),
    ("table_list", Prag::TableList),
    ("table_xinfo", Prag::TableXinfo),
    ("temp_store", Prag::TempStore),
    ("user_version", Prag::UserVersion),
    #[cfg(feature = "vtab")]
    ("writable_schema", Prag::WritableSchema),
    #[cfg(feature = "wal")]
    ("wal_autocheckpoint", Prag::WalAutocheckpoint),
    #[cfg(feature = "wal")]
    ("wal_checkpoint", Prag::WalCheckpoint),
];

/// The foreign-key pragmas (v0.16, `foreign_keys`; refused without
/// the leaf).
#[cfg(feature = "foreign_keys")]
const FK_PRAGMAS: &[(&str, Prag)] = &[
    ("defer_foreign_keys", Prag::DeferForeignKeys),
    ("foreign_key_check", Prag::ForeignKeyCheck),
];

/// The pin's other pragmas (its `PRAGMA pragma_list`): known
/// there, not implemented here, so refused rather than ignored.
/// (Names a leaf implements are found in `PRAGMAS` first.)
const REFUSED: &str = "automatic_index cache_spill \
checkpoint_fullfsync compile_options count_changes default_cache_size \
defer_foreign_keys empty_result_callbacks foreign_key_check full_column_names fullfsync \
function_list hard_heap_limit incremental_vacuum journal_size_limit legacy_alter_table locking_mode \
module_list pragma_list read_uncommitted \
reverse_unordered_selects short_column_names shrink_memory soft_heap_limit \
temp_store_directory threads trusted_schema wal_autocheckpoint wal_checkpoint \
writable_schema";

/// Look a pragma name up: `Ok(None)` for a name the pin ignores.
pub(super) fn lookup<E>(name: &[u8]) -> Result<Option<Prag>, E> {
    if let Some((_, p)) = PRAGMAS.iter().find(|(n, _)| eq_ci(n.as_bytes(), name)) {
        return Ok(Some(*p));
    }
    #[cfg(feature = "foreign_keys")]
    for (n, p) in FK_PRAGMAS.iter() {
        if eq_ci(n.as_bytes(), name) {
            return Ok(Some(*p));
        }
    }
    #[cfg(feature = "pragma_settings")]
    for (n, p) in super::settings::SETTINGS.iter() {
        if eq_ci(n.as_bytes(), name) {
            return Ok(Some(*p));
        }
    }
    if REFUSED.split(' ').any(|n| eq_ci(n.as_bytes(), name)) {
        return Err(Error::Unsupported);
    }
    Ok(None)
}

/// A pragma's result column names (v0.17, `Statement::column_name`):
/// its columns, else its own name for a value pragma; none for one
/// that returns no column or is not known.
pub(super) fn column_names(name: &[u8]) -> AVec<AVec<u8>> {
    let mut out = AVec::new();
    if let Ok(Some(p)) = lookup::<()>(name) {
        if p.width() == 0 {
            return out;
        }
        match p.columns() {
            [] => out.push(copy_vec(p.value_name().as_bytes())),
            cols => {
                for c in cols {
                    out.push(copy_vec(c.as_bytes()));
                }
            }
        }
    }
    out
}

impl Prag {
    /// Answered without reading a page of the database (v0.16,
    /// `attach`): `PRAGMA aux.x` of one inside a transaction leaves
    /// DETACH free, as on the pin.
    #[cfg(feature = "attach")]
    pub(super) fn no_lock(self) -> bool {
        #[cfg(feature = "wal")]
        if matches!(self, Prag::JournalSizeLimit | Prag::WalCheckpoint) {
            return true;
        }
        #[cfg(feature = "journal_modes")]
        if self == Prag::LockingMode {
            return true;
        }
        matches!(
            self,
            Prag::AutoVacuum
                | Prag::CacheSize
                | Prag::JournalMode
                | Prag::PageSize
                | Prag::Synchronous
                | Prag::MmapSize
                | Prag::SecureDelete
        )
    }

    /// The pin prepares it without reading the schema (v0.17,
    /// `locking`).
    #[cfg(feature = "locking")]
    pub(super) fn needs_no_schema(self) -> bool {
        (self.connection_wide() && self != Prag::Encoding)
            || matches!(
                self,
                Prag::DatabaseList
                    | Prag::JournalSizeLimit
                    | Prag::LockingMode
                    | Prag::MmapSize
                    | Prag::SecureDelete
            )
    }

    /// A setting of the connection, not of one database: a
    /// `temp.` (or `main.`) qualifier is ignored, as on the pin.
    pub(super) fn connection_wide(self) -> bool {
        #[cfg(feature = "pragma_settings")]
        if let Prag::Set(s) = self {
            return s.connection_wide();
        }
        #[cfg(feature = "foreign_keys")]
        if self == Prag::DeferForeignKeys {
            return true;
        }
        #[cfg(feature = "wal")]
        if self == Prag::WalAutocheckpoint {
            return true;
        }
        // The text encoding is the connection's (v0.16, `utf16`:
        // `PRAGMA temp.encoding = 'UTF-16be'` sets it).
        #[cfg(feature = "utf16")]
        if self == Prag::Encoding {
            return true;
        }
        #[cfg(feature = "vtab")]
        if self == Prag::WritableSchema {
            return true;
        }
        // The introspection lists name no database (v0.17,
        // `pragma_lists`).
        #[cfg(feature = "pragma_lists")]
        if matches!(
            self,
            Prag::CompileOptions | Prag::FunctionList | Prag::ModuleList | Prag::PragmaList
        ) {
            return true;
        }
        matches!(
            self,
            Prag::ForeignKeys
                | Prag::RecursiveTriggers
                | Prag::IgnoreCheckConstraints
                | Prag::BusyTimeout
                | Prag::CaseSensitiveLike
                | Prag::CollationList
                | Prag::TempStore
                | Prag::QueryOnly
                | Prag::CellSizeCheck
                | Prag::AnalysisLimit
        )
    }

    /// Result columns (the pin's column names, which the
    /// table-valued forms expose).
    fn columns(self) -> &'static [&'static str] {
        match self {
            Prag::TableInfo => &["cid", "name", "type", "notnull", "dflt_value", "pk"],
            Prag::TableXinfo => &[
                "cid",
                "name",
                "type",
                "notnull",
                "dflt_value",
                "pk",
                "hidden",
            ],
            Prag::IndexList => &["seq", "name", "unique", "origin", "partial"],
            Prag::IndexInfo => &["seqno", "cid", "name"],
            Prag::IndexXinfo => &["seqno", "cid", "name", "desc", "coll", "key"],
            Prag::ForeignKeyList => &[
                "id",
                "seq",
                "table",
                "from",
                "to",
                "on_update",
                "on_delete",
                "match",
            ],
            Prag::TableList => &["schema", "name", "type", "ncol", "wr", "strict"],
            #[cfg(feature = "foreign_keys")]
            Prag::ForeignKeyCheck => &["table", "rowid", "parent", "fkid"],
            Prag::DatabaseList => &["seq", "name", "file"],
            #[cfg(feature = "wal")]
            Prag::WalCheckpoint => &["busy", "log", "checkpointed"],
            Prag::CollationList => &["seq", "name"],
            #[cfg(feature = "pragma_lists")]
            Prag::FunctionList => &["name", "builtin", "type", "enc", "narg", "flags"],
            #[cfg(feature = "pragma_lists")]
            Prag::ModuleList | Prag::PragmaList => &["name"],
            _ => &[],
        }
    }

    /// The single result column's name of a value pragma.
    fn value_name(self) -> &'static str {
        // (Two whose column has a name of its own on the pin.)
        if self == Prag::BusyTimeout {
            return "timeout";
        }
        #[cfg(feature = "pragma_settings")]
        if let Prag::Set(s) = self {
            if s == super::settings::Setting::DefaultCacheSize {
                return "cache_size";
            }
            return super::settings::SETTINGS
                .iter()
                .find(|(_, p)| *p == self)
                .map_or("", |(n, _)| n);
        }
        #[cfg(feature = "foreign_keys")]
        if self == Prag::DeferForeignKeys {
            return "defer_foreign_keys";
        }
        PRAGMAS
            .iter()
            .find(|(_, p)| *p == self)
            .map_or("", |(n, _)| n)
    }

    fn width(self) -> usize {
        // The pin's `incremental_vacuum` rows have no column (v0.16,
        // `autovacuum`).
        #[cfg(feature = "autovacuum")]
        if self == Prag::IncrementalVacuum {
            return 0;
        }
        if self == Prag::CaseSensitiveLike {
            return 0;
        }
        #[cfg(feature = "pragma_settings")]
        if matches!(self, Prag::Set(s) if s.silent(false)) {
            return 0;
        }
        match self.columns().len() {
            0 => 1,
            n => n,
        }
    }

    /// A setting the pin answers with no row, and no column, when it
    /// is given a value (its `PragFlg_NoColumns1`).
    fn silent_set(self) -> bool {
        #[cfg(feature = "foreign_keys")]
        if self == Prag::DeferForeignKeys {
            return true;
        }
        #[cfg(feature = "vtab")]
        if self == Prag::WritableSchema {
            return true;
        }
        #[cfg(feature = "pragma_settings")]
        if let Prag::Set(s) = self {
            return s.silent(true);
        }
        matches!(
            self,
            Prag::ApplicationId
                | Prag::AutoVacuum
                | Prag::CacheSize
                | Prag::CellSizeCheck
                | Prag::Encoding
                | Prag::ForeignKeys
                | Prag::IgnoreCheckConstraints
                | Prag::PageSize
                | Prag::QueryOnly
                | Prag::RecursiveTriggers
                | Prag::SchemaVersion
                | Prag::Synchronous
                | Prag::TempStore
                | Prag::UserVersion
        )
    }

    /// No table-valued form on the pin (v0.16).
    fn no_table(self) -> bool {
        #[cfg(feature = "pragma_settings")]
        if matches!(self, Prag::Set(s) if s.no_table()) {
            return true;
        }
        // (The pin's flags give these no result, so no table.)
        if matches!(self, Prag::MmapSize | Prag::CaseSensitiveLike) {
            return true;
        }
        #[cfg(feature = "autovacuum")]
        if self == Prag::IncrementalVacuum {
            return true;
        }
        #[cfg(feature = "wal")]
        if matches!(self, Prag::WalCheckpoint | Prag::WalAutocheckpoint) {
            return true;
        }
        false
    }

    /// `journal_size_limit`, whose table-valued form takes a schema
    /// (v0.16, `wal`).
    fn sized_journal(self) -> bool {
        #[cfg(feature = "wal")]
        if self == Prag::JournalSizeLimit {
            return true;
        }
        false
    }

    /// `locking_mode` (v0.17, `journal_modes`), whose table-valued
    /// form takes a schema.
    fn locking(self) -> bool {
        #[cfg(feature = "journal_modes")]
        if self == Prag::LockingMode {
            return true;
        }
        false
    }

    /// The table-valued form's hidden columns: `arg`, for a pragma
    /// that takes a name, and `schema`, for one that reads a database
    /// (not `table_list`).
    fn hidden(self) -> (bool, bool) {
        let arg = self.takes_name();
        #[cfg(feature = "pragma_settings")]
        if let Prag::Set(s) = self {
            return (false, !s.connection_wide());
        }
        let schema = self != Prag::TableList
            && (arg
                || matches!(
                    self,
                    Prag::AutoVacuum
                        | Prag::CacheSize
                        | Prag::JournalMode
                        | Prag::PageCount
                        | Prag::PageSize
                        | Prag::Synchronous
                        | Prag::MaxPageCount
                )
                || self.sized_journal()
                || self.locking());
        (arg, schema)
    }

    /// Takes a table / index name argument.
    fn takes_name(self) -> bool {
        matches!(
            self,
            Prag::TableInfo
                | Prag::TableXinfo
                | Prag::IndexList
                | Prag::IndexInfo
                | Prag::IndexXinfo
                | Prag::ForeignKeyList
                | Prag::TableList
        )
    }
}

/// The connection's pragma flags (v0.16): stored and reported;
/// `ignore_check_constraints` skips CHECK on every write and in
/// `integrity_check`; `foreign_keys` makes writes to tables with
/// foreign keys refuse (hipp does not enforce them).
#[derive(Debug, Default)]
pub(super) struct PragState {
    pub foreign_keys: bool,
    pub recursive_triggers: bool,
    pub ignore_checks: bool,
    /// `PRAGMA writable_schema` (v0.16 review fix, `vtab`).
    #[cfg(feature = "vtab")]
    pub writable_schema: bool,
    pub busy_timeout: i32,
    /// `case_sensitive_like` has been set (to any value) on this
    /// connection: LIKE is then non-deterministic, as on the pin
    /// (`rules::gen_uses_like`).
    pub like_redefined: bool,
    /// A `PRAGMA page_size` that could not apply to the existing
    /// file: the pin keeps it for the next VACUUM (VACUUM INTO
    /// too), which builds the file with it.
    pub vacuum_page_size: Option<u32>,
    /// A `PRAGMA auto_vacuum` change waiting for the next VACUUM,
    /// as on the pin.
    pub vacuum_autovac: Option<u8>,
    /// `PRAGMA cache_size` (v0.17): stored and reported (the pin's
    /// default -2000); hipp's page pool is `Config::cache_pages`.
    pub cache_size: i32,
    /// `PRAGMA temp_store` (v0.17): 0 DEFAULT, 1 FILE, 2 MEMORY;
    /// stored and reported (hipp's TEMP database is always in memory),
    /// and a change discards the TEMP database, as on the pin.
    pub temp_store: u8,
    /// `PRAGMA cell_size_check` (v0.17): stored and reported; hipp
    /// checks every cell's bounds whatever it says.
    pub cell_size_check: bool,
    /// `PRAGMA query_only` (v0.17; also `Pager::query_only` on every
    /// database of the connection).
    pub query_only: bool,
    /// `PRAGMA analysis_limit` (v0.17): 0 (none) or the rows ANALYZE
    /// may read of an index; an ANALYZE that would read more is
    /// refused (`Error::Unsupported`): hipp does not sample.
    pub analysis_limit: i32,
    /// `PRAGMA mmap_size` (v0.17): stored and reported; hipp maps
    /// nothing.
    pub mmap_size: i64,
    /// The default locking mode (v0.17, `journal_modes`): the
    /// unqualified `PRAGMA locking_mode` answer, and the mode a
    /// database attached later takes.
    #[cfg(feature = "journal_modes")]
    pub lock_exclusive: bool,
    /// The settings of leaf `pragma_settings` that are no flag.
    #[cfg(feature = "pragma_settings")]
    pub stored: super::settings::Stored,
}

impl PragState {
    /// A new connection's flags.
    pub(super) fn new() -> PragState {
        PragState {
            cache_size: -2000,
            ..PragState::default()
        }
    }
}

/// A planned PRAGMA: `prag: None` is an ignored name.
#[derive(Debug, Clone)]
pub(super) struct PragmaPlan {
    pub prag: Option<Prag>,
    pub arg: Option<AVec<u8>>,
    pub numeric: bool,
    /// A `main.` qualifier was written (table_list then omits
    /// the temp schema's row).
    pub main_only: bool,
}

impl PragmaPlan {
    /// The result columns: none for a setting given a value (the pin's
    /// `PragFlg_NoColumns1`; v0.17, #67).
    pub(super) fn width(&self) -> usize {
        match self.prag {
            Some(p) if self.arg.is_none() || !p.silent_set() => p.width(),
            _ => 0,
        }
    }
}

pub(super) type Rows = AVec<AVec<OwnedValue>>;

/// A table the integrity check visits: name, root, and its
/// indexes' (name, root) in the pin's order.
/// A table under `integrity_check`: name, root page, and its
/// indexes (name, root page, whether partial).
type CheckedTable = (AVec<u8>, u32, AVec<(AVec<u8>, u32, bool)>);

pub(super) fn text(b: &[u8]) -> OwnedValue {
    OwnedValue::Text(copy_vec(b))
}

pub(super) fn int(i: i64) -> OwnedValue {
    OwnedValue::Integer(i)
}

pub(super) fn row1(v: OwnedValue) -> Rows {
    let mut r = AVec::new();
    r.push(v);
    let mut rows = AVec::new();
    rows.push(r);
    rows
}

fn push_row(rows: &mut Rows, vals: &[OwnedValue]) {
    let mut r = AVec::new();
    for v in vals {
        r.push(v.clone());
    }
    rows.push(r);
}

/// Decimal text of an integer.
pub(super) fn dec(mut v: i64, out: &mut AVec<u8>) {
    if v < 0 {
        out.push(b'-');
    }
    let mut digits = [0u8; 20];
    let mut n = 0;
    loop {
        let d = (v % 10).unsigned_abs() as u8;
        if let Some(slot) = digits.get_mut(n) {
            *slot = b'0' + d;
        }
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in (0..n).rev() {
        if let Some(d) = digits.get(i) {
            out.push(*d);
        }
    }
}

/// The pin's `sqlite3GetInt32`: an optional sign, a hex
/// (`0x...`, at most 8 digits, no sign bit) or decimal number
/// read to its first non-digit; `None` without a digit or on
/// overflow.
pub(super) fn get_int32(z: &[u8]) -> Option<i32> {
    let mut i = 0usize;
    let mut neg = false;
    match z.first() {
        Some(b'-') => {
            neg = true;
            i = 1;
        }
        Some(b'+') => i = 1,
        Some(b'0')
            if matches!(z.get(1), Some(b'x' | b'X'))
                && z.get(2).is_some_and(|c| c.is_ascii_hexdigit()) =>
        {
            let mut j = 2;
            while z.get(j) == Some(&b'0') {
                j += 1;
            }
            let mut u: u32 = 0;
            let mut k = 0;
            while k < 8 {
                let Some(c) = z.get(j + k).filter(|c| c.is_ascii_hexdigit()) else {
                    break;
                };
                let d = (*c as char).to_digit(16).unwrap_or(0);
                u = (u << 4) | d;
                k += 1;
            }
            if u & 0x8000_0000 == 0 && !z.get(j + k).is_some_and(|c| c.is_ascii_hexdigit()) {
                return Some(u as i32);
            }
            return None;
        }
        _ => {}
    }
    if !z.get(i).is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    while z.get(i) == Some(&b'0') {
        i += 1;
    }
    let mut v: i64 = 0;
    let mut n = 0;
    while n < 11 {
        let Some(c) = z.get(i + n).filter(|c| c.is_ascii_digit()) else {
            break;
        };
        v = v * 10 + i64::from(*c - b'0');
        n += 1;
    }
    if n > 10 || v - i64::from(neg) > 2_147_483_647 {
        return None;
    }
    Some(if neg { -v } else { v } as i32)
}

/// Whether pragma `name` lists a table's columns: `table_info` or
/// `table_xinfo`.
#[cfg(feature = "pragma_tables")]
pub(super) fn names_columns(name: &[u8]) -> bool {
    eq_ci(name, b"table_info") || eq_ci(name, b"table_xinfo")
}

/// The pin's `sqlite3Atoi`: `get_int32` or 0.
pub(super) fn atoi(z: &[u8]) -> i32 {
    get_int32(z).unwrap_or(0)
}

/// The pin's `getSafetyLevel`: a number, or one of on / no / off
/// / false / yes / true / extra / full (the last two only when
/// `omit_full` is false), else `dflt`.
fn safety_level(z: &[u8], omit_full: bool, dflt: u8) -> u8 {
    if z.first().is_some_and(|c| c.is_ascii_digit()) {
        return atoi(z) as u8;
    }
    const WORDS: [(&str, u8); 8] = [
        ("on", 1),
        ("no", 0),
        ("off", 0),
        ("false", 0),
        ("yes", 1),
        ("true", 1),
        ("extra", 3),
        ("full", 2),
    ];
    for (w, v) in WORDS {
        if eq_ci(w.as_bytes(), z) && (!omit_full || v <= 1) {
            return v;
        }
    }
    dflt
}

/// The pin's `sqlite3GetBoolean`: a number is true unless 0
/// (`256` is true), else `safety_level`'s words.
pub(super) fn boolean(z: &[u8]) -> bool {
    if z.first().is_some_and(|c| c.is_ascii_digit()) {
        return atoi(z) != 0;
    }
    safety_level(z, true, 0) != 0
}

/// `boolean`, a word the pin does not know reading as `dflt`.
#[cfg(feature = "pragma_settings")]
pub(super) fn boolean_or(z: &[u8], dflt: bool) -> bool {
    boolean(z) || dflt && safety_level(z, true, 9) == 9
}

/// `p` without its value: the query form.
fn p_query(p: &PragmaPlan) -> PragmaPlan {
    PragmaPlan {
        prag: p.prag,
        arg: None,
        numeric: p.numeric,
        main_only: p.main_only,
    }
}

/// The pin's `sqlite3DecOrHexToI64` as `journal_size_limit` reads
/// it (v0.16, `wal`): `0x` and hex digits (wrapping into 64 bits),
/// else an optionally signed decimal prefix after leading spaces,
/// clamped to 64 bits; no digits read as 0.
fn atoi64(z: &[u8]) -> i64 {
    if let Some(h) = z
        .strip_prefix(b"0x")
        .or_else(|| z.strip_prefix(b"0X"))
        .filter(|h| h.first().is_some_and(|c| c.is_ascii_hexdigit()))
    {
        let mut u: u64 = 0;
        for c in h.iter().take_while(|c| c.is_ascii_hexdigit()) {
            u = (u << 4) | u64::from((*c as char).to_digit(16).unwrap_or(0));
        }
        return u as i64;
    }
    let mut i = 0;
    while z.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
        i += 1;
    }
    let neg = z.get(i) == Some(&b'-');
    if matches!(z.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let mut v: i128 = 0;
    while let Some(c) = z.get(i).filter(|c| c.is_ascii_digit()) {
        v = (v * 10 + i128::from(*c - b'0')).min(i128::from(i64::MAX) + 1);
        i += 1;
    }
    let v = if neg { -v } else { v };
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// The pin's `sqlite3DecOrHexToI64` when it succeeds (v0.17): the
/// whole value (spaces around it allowed) is `0x` and at most 16 hex
/// digits, or an optionally signed decimal integer within 64 bits.
pub(super) fn dec_or_hex(z: &[u8]) -> Option<i64> {
    if let Some(h) = z.strip_prefix(b"0x").or_else(|| z.strip_prefix(b"0X")) {
        let n = h.iter().take_while(|c| c.is_ascii_hexdigit()).count();
        return (n > 0 && n <= 16 && n == h.len()).then(|| atoi64(z));
    }
    let t = z.trim_ascii();
    let digits = t
        .strip_prefix(b"-")
        .or_else(|| t.strip_prefix(b"+"))
        .unwrap_or(t);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = atoi64(t);
    // Clamped means out of range (the pin's rc 2), but for i64::MIN.
    let clamped = (v == i64::MAX
        && t != b"9223372036854775807".as_slice()
        && t != b"+9223372036854775807".as_slice())
        || (v == i64::MIN && t != b"-9223372036854775808".as_slice());
    (!clamped).then_some(v)
}

/// The pin's `sqlite3LogEst` (v0.17, `PRAGMA optimize`).
fn log_est(x: u64) -> i32 {
    const A: [i32; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut x = x;
    let mut y: i32 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        while x > 255 {
            y += 40;
            x >>= 4;
        }
        while x > 15 {
            y += 10;
            x >>= 1;
        }
    }
    A.get((x & 7) as usize).copied().unwrap_or(0) + y - 10
}

/// A STRICT column's standard type name for its declaration (the
/// pin's dequoted token, `record::decl_token`).
fn std_type(decl: &[u8]) -> &'static [u8] {
    let decl = crate::record::decl_token(decl);
    for t in [
        b"INT" as &[u8],
        b"INTEGER",
        b"REAL",
        b"TEXT",
        b"BLOB",
        b"ANY",
    ] {
        if eq_ci(decl, t) {
            return t;
        }
    }
    b""
}

/// A declared type as the pin shows it (v0.16 fix): dequoted as
/// `sqlite3AddColumn` keeps it (`record::decl_type_q`, doubled
/// closing quotes collapsed), and one of its standard type names
/// (`sqlite3StdType`: INT, INTEGER, REAL, TEXT, BLOB, ANY — any
/// case) in its own spelling.
fn shown_type(decl: &[u8]) -> AVec<u8> {
    match std_type(decl) {
        b"" => {
            let (d, close) = crate::record::decl_type_q(decl);
            let mut out = AVec::new();
            let mut prev_close = false;
            for c in d.iter() {
                if close != 0 && *c == close && prev_close {
                    prev_close = false;
                    continue;
                }
                prev_close = close != 0 && *c == close;
                out.push(*c);
            }
            out
        }
        t => copy_vec(t),
    }
}

/// The collation of item `k` of the first parenthesized list of the
/// CREATE TABLE or CREATE INDEX text `sql`, as written there (the pin
/// reports `COLLATE nocase` so): the last `COLLATE` of the item, inside
/// parentheses too for an index's. `None` when that is not `c`.
#[cfg(feature = "pragma_tables")]
fn written_coll<E>(
    sql: &[u8],
    k: usize,
    index: bool,
    c: crate::record::Coll,
    arena: &Arena,
) -> Option<AVec<u8>> {
    use crate::sql::lexer::Tok;
    let toks = crate::sql::parser::tokens::<E>(sql, arena).ok()?;
    let (mut depth, mut item) = (0usize, 0usize);
    let mut after = false;
    let mut found = None;
    for t in toks.iter() {
        let was = core::mem::replace(&mut after, false);
        match t.tok {
            Tok::LParen => depth += 1,
            Tok::RParen if depth <= 1 => break,
            Tok::RParen => depth -= 1,
            Tok::Comma if depth == 1 => item += 1,
            Tok::Ident(h, _) if item == k && (depth == 1 || (index && depth > 1)) => {
                let w = handle_bytes(arena, h);
                if was {
                    found = Some(w);
                } else {
                    after = eq_ci(w, b"COLLATE");
                }
            }
            _ => {}
        }
    }
    found.filter(|w| eq_ci(w, coll_name(c))).map(copy_vec)
}

fn coll_name(c: crate::record::Coll) -> &'static [u8] {
    match c {
        #[cfg(feature = "sql")]
        crate::record::Coll::Unknown => b"BINARY",
        #[cfg(feature = "functions")]
        crate::record::Coll::User(c) => c.name(),
        crate::record::Coll::Binary => b"BINARY",
        crate::record::Coll::NoCase => b"NOCASE",
        crate::record::Coll::Rtrim => b"RTRIM",
    }
}

fn action_name(a: u8) -> &'static [u8] {
    match a {
        1 => b"RESTRICT",
        2 => b"SET NULL",
        3 => b"SET DEFAULT",
        4 => b"CASCADE",
        _ => b"NO ACTION",
    }
}

/// The pin's `strHash` (hash.c): ASCII case folded by `& 0xdf`, then
/// Knuth's multiplicative step per byte.
fn pin_str_hash(key: &[u8]) -> u32 {
    key.iter().fold(0u32, |h, &c| {
        h.wrapping_add(u32::from(c & 0xdf))
            .wrapping_mul(0x9e37_79b1)
    })
}

/// The pin's `Hash` (hash.c, 3.54.1) as far as its walk order goes
/// (#66). Each insert goes to the front of the walk, or before the head
/// of its bucket's chain; at five or more keys and more than two per
/// bucket the table grows to three buckets per key, at most
/// `SQLITE_MALLOC_SOFT_LIMIT` (1024) bytes of 16-byte buckets,
/// re-inserting the walk in order. Keys are numbers the caller picks,
/// each less than the ones it has used plus one.
#[derive(Debug, Default)]
pub(super) struct PinHash {
    /// By key.
    hashes: AVec<u32>,
    walk: AVec<usize>,
    /// Per bucket: (count, the chain's first key).
    buckets: AVec<(usize, usize)>,
}

impl PinHash {
    const MAX_BUCKETS: usize = 1024 / 16;

    #[cfg(feature = "temp_triggers")]
    /// The keys in walk order.
    pub(super) fn walk(&self) -> &[usize] {
        self.walk.as_slice()
    }

    fn place(&mut self, e: usize) {
        let n = self.buckets.len();
        let head = if n == 0 {
            None
        } else {
            let b = self.hashes.as_slice().get(e).map_or(0, |h| *h as usize % n);
            self.buckets.as_mut_slice().get_mut(b).and_then(|slot| {
                let head = (slot.0 > 0).then_some(slot.1);
                *slot = (slot.0 + 1, e);
                head
            })
        };
        let at = head
            .and_then(|h| self.walk.iter().position(|x| *x == h))
            .unwrap_or(0);
        self.walk.insert(at, e);
    }

    /// Insert `name` as key `e` (`e` is not in the table).
    pub(super) fn insert(&mut self, e: usize, name: &[u8]) {
        let h = pin_str_hash(name);
        match self.hashes.as_mut_slice().get_mut(e) {
            Some(x) => *x = h,
            None => self.hashes.push(h),
        }
        let count = self.walk.len() + 1;
        if count >= 5 && count > 2 * self.buckets.len() {
            let size = (count * 3).min(Self::MAX_BUCKETS);
            if size != self.buckets.len() {
                let old = core::mem::take(&mut self.walk);
                self.buckets = AVec::new();
                for _ in 0..size {
                    self.buckets.push((0, 0));
                }
                for x in old.iter() {
                    self.place(*x);
                }
            }
        }
        self.place(e);
    }

    /// Remove key `e`; the buckets stay until the last key goes.
    #[cfg(feature = "temp_triggers")]
    pub(super) fn remove(&mut self, e: usize) {
        let Some(i) = self.walk.iter().position(|x| *x == e) else {
            return;
        };
        self.walk.remove_at(i);
        let next = self.walk.as_slice().get(i).copied().unwrap_or(0);
        for b in self.buckets.as_mut_slice().iter_mut() {
            if b.0 > 0 && b.1 == e {
                b.1 = next;
            }
        }
        let n = self.buckets.len();
        if n > 0
            && let Some(h) = self.hashes.as_slice().get(e)
            && let Some(b) = self.buckets.as_mut_slice().get_mut(*h as usize % n)
        {
            b.0 = b.0.saturating_sub(1);
        }
        if self.walk.is_empty() {
            *self = PinHash::default();
        }
    }
}

/// The order `PinHash` walks `keys` inserted in slice order: indexes
/// into `keys`.
pub(super) fn pin_hash_walk(keys: &[&[u8]]) -> AVec<usize> {
    let mut h = PinHash::default();
    for (e, k) in keys.iter().enumerate() {
        h.insert(e, k);
    }
    h.walk
}

/// A scratch arena for re-parsing stored schema text (the
/// catalog builder's bound).
fn scratch() -> Arena {
    Arena::new(Scope::Statement, 0, 1 << 20)
}

/// One object of the schema in the order the pin's schema hash
/// table walks it (see `Connection::hash_order`).
#[derive(Clone, Copy)]
pub(super) enum Obj<'x> {
    Table(&'x crate::schema::TableDef),
    View(&'x crate::schema::ViewDef),
    /// A virtual table (v0.16, `vtab`).
    #[cfg(feature = "vtab")]
    Vtab(&'x crate::schema::VtabDef),
    Schema,
}

impl<S: Storage> Connection<S> {
    /// This connection is an attached database of another (v0.16,
    /// `attach`).
    #[cfg(feature = "journal_modes")]
    fn is_attached(&self) -> bool {
        #[cfg(feature = "attach")]
        return self.alias.is_some();
        #[cfg(not(feature = "attach"))]
        false
    }

    /// Plan a PRAGMA (validated as far as the pin's prepare
    /// validates it).
    pub(super) fn plan_pragma(
        &self,
        arena: &Arena,
        schema: Option<ABytes>,
        name: ABytes,
        value: Option<ABytes>,
        numeric: bool,
    ) -> Result<Plan, S::Error> {
        let mut temp = false;
        // An attached database's name reaches here only for what the
        // router leaves to main (v0.16, `attach`): a connection-wide
        // setting, `database_list`.
        #[cfg(feature = "attach")]
        let att = schema.is_some_and(|h| self.att_index(handle_bytes(arena, h)).is_some());
        #[cfg(not(feature = "attach"))]
        let att = false;
        if let Some(h) = schema {
            let b = handle_bytes(arena, h);
            if eq_ci(b, b"temp") {
                temp = true;
            } else if !eq_ci(b, b"main") && !att {
                return Err(unknown_db(arena, b));
            }
        }
        let prag = lookup::<S::Error>(handle_bytes(arena, name))?;
        if att && prag.is_some_and(|p| !p.connection_wide() && p != Prag::DatabaseList) {
            return Err(Error::Unsupported);
        }
        // hipp has no temp database: a known pragma against it
        // is refused (an unknown one is still ignored).
        // (But for `table_info` of a TEMP view over main tables, which
        // the router leaves here.)
        #[cfg(feature = "pragma_tables")]
        let own = temp;
        #[cfg(not(feature = "pragma_tables"))]
        let own = false;
        #[cfg(feature = "pragma_tables")]
        let temp = temp && !matches!(prag, Some(Prag::TableInfo | Prag::TableXinfo));
        if temp && prag.is_some_and(|p| !p.connection_wide()) {
            return Err(Error::Unsupported);
        }
        let arg = value.map(|h| copy_vec(handle_bytes(arena, h)));
        // The pin refuses a safety-level change inside a transaction
        // when the statement is prepared (v0.16 fix).
        if prag == Some(Prag::Synchronous) && arg.is_some() && self.explicit_txn {
            return Err(Error::Schema {
                kind: SchemaKind::SafetyLevelInTransaction,
            });
        }
        // A table name — or a number outside 32 bits, which the pin
        // also reads as one (v0.16 fix) — must name a table.
        if let (Some(Prag::IntegrityCheck | Prag::QuickCheck), Some(a)) = (prag, &arg)
            && (!numeric
                || get_int32(a.as_slice().strip_prefix(b"-").unwrap_or(a.as_slice())).is_none())
            && self
                .catalog
                .find_readable(&self.catalog_arena, a.as_slice())
                .is_none()
        {
            #[cfg(feature = "vtab")]
            let vtab = self.catalog.find_vtab(&self.catalog_arena, a.as_slice());
            #[cfg(not(feature = "vtab"))]
            let vtab: Option<()> = None;
            if vtab.is_none() {
                return Err(crate::error::says!(
                    arena,
                    UnknownTable,
                    "no such table: {}",
                    crate::error::Qn(schema.map(|h| handle_bytes(arena, h)), a.as_slice())
                ));
            }
        }
        // `foreign_key_check(t)` must name a table (the pin's "no such
        // table").
        #[cfg(feature = "foreign_keys")]
        if let (Some(Prag::ForeignKeyCheck), Some(a)) = (prag, &arg)
            && self
                .catalog
                .find(&self.catalog_arena, a.as_slice())
                .is_none()
        {
            return Err(crate::error::says!(
                arena,
                UnknownTable,
                "no such table: {}",
                crate::error::Qn(schema.map(|h| handle_bytes(arena, h)), a.as_slice())
            ));
        }
        // A view's columns are named here on the pin, so what is wrong with
        // the view is `prepare`'s error.
        if let (Some(p @ (Prag::TableInfo | Prag::TableXinfo)), Some(a)) = (prag, &arg)
            && !own
            && self
                .catalog
                .find_view(&self.catalog_arena, a.as_slice())
                .is_some()
        {
            self.table_info_rows(arena, a.as_slice(), p == Prag::TableXinfo)?;
        }
        Ok(Plan::Pragma(alloc::rc::Rc::new(PragmaPlan {
            prag,
            arg,
            numeric,
            main_only: schema.is_some() && !own,
        })))
    }

    /// Discard the TEMP database (the pin's `invalidateTempStorage`),
    /// which a transaction forbids.
    pub(super) fn discard_temp(&mut self) -> Result<(), S::Error> {
        if self.temp.is_some() {
            if self.explicit_txn {
                return Err(Error::Schema {
                    kind: SchemaKind::TempStoreInTransaction,
                });
            }
            self.temp = None;
        }
        Ok(())
    }

    /// The schema's tables, views and virtual tables in the order the
    /// pin's schema hash table walks them, `sqlite_schema` included
    /// (#66): the pin inserts `sqlite_master` (`sqlite_temp_master`)
    /// first, then each object in `sqlite_schema` rowid order, which
    /// is `catalog.objects`' order; `pin_hash_walk` replays its
    /// `Hash`. (A connection that dropped objects may hold a larger
    /// table than a fresh load: an honest gap, STATUS.md.)
    pub(super) fn hash_order(&self) -> AVec<Obj<'_>> {
        let ca = &self.catalog_arena;
        let schema: &[u8] = if self.is_temp {
            b"sqlite_temp_master"
        } else {
            b"sqlite_master"
        };
        let mut keys: AVec<&[u8]> = AVec::new();
        keys.push(schema);
        for h in self.catalog.objects.iter() {
            keys.push(handle_bytes(ca, *h));
        }
        let mut out = AVec::new();
        for k in pin_hash_walk(keys.as_slice()).iter() {
            let Some(n) = keys.as_slice().get(*k) else {
                continue;
            };
            if *k == 0 {
                out.push(Obj::Schema);
            } else if let Some(t) = self.catalog.find(ca, n) {
                out.push(Obj::Table(t));
            } else if let Some(v) = self.catalog.find_view(ca, n) {
                out.push(Obj::View(v));
            } else {
                #[cfg(feature = "vtab")]
                if let Some(v) = self.catalog.find_vtab(ca, n) {
                    out.push(Obj::Vtab(v));
                }
            }
        }
        out
    }

    /// A read-only pragma's rows (also the rows of its
    /// table-valued form).
    pub(super) fn pragma_rows(&self, arena: &Arena, p: &PragmaPlan) -> Result<Rows, S::Error> {
        let Some(prag) = p.prag else {
            return Ok(AVec::new());
        };
        let arg = p.arg.as_ref().map(|a| a.as_slice());
        let h = self.pager.header();
        let ca = &self.catalog_arena;
        Ok(match prag {
            Prag::UserVersion => row1(int(i64::from(h.user_version as i32))),
            Prag::ApplicationId => row1(int(i64::from(h.application_id as i32))),
            Prag::SchemaVersion => row1(int(i64::from(h.schema_cookie as i32))),
            Prag::PageSize => row1(int(i64::from(h.page_size))),
            Prag::PageCount => row1(int(if self.pager.pristine() {
                0
            } else {
                i64::from(h.page_count)
            })),
            Prag::FreelistCount => row1(int(i64::from(h.freelist_count))),
            // The connection's mode (v0.16, `autovacuum`: the pin's
            // in-memory one, which a ROLLBACK keeps).
            #[cfg(feature = "autovacuum")]
            Prag::AutoVacuum => row1(int(i64::from(self.pager.av_mode()))),
            #[cfg(not(feature = "autovacuum"))]
            Prag::AutoVacuum => row1(int(i64::from(h.auto_vacuum))),
            Prag::Encoding => row1(text(match self.pager.text_enc() {
                crate::record::TextEnc::Utf8 => b"UTF-8",
                #[cfg(feature = "utf16")]
                crate::record::TextEnc::Utf16le => b"UTF-16le",
                #[cfg(feature = "utf16")]
                crate::record::TextEnc::Utf16be => b"UTF-16be",
            })),
            // The mode in force (v0.17, `journal_modes`).
            #[cfg(feature = "journal_modes")]
            Prag::JournalMode => {
                #[cfg(feature = "wal")]
                if self.pager.wal_mode() {
                    return Ok(row1(text(b"wal")));
                }
                row1(text(self.pager.journal_mode().name()))
            }
            // An in-memory database's mode is `memory` (v0.16 fix:
            // hipp's `:memory:` reported `delete`).
            #[cfg(not(feature = "journal_modes"))]
            Prag::JournalMode if self.pager.storage().is_memory() => row1(text(b"memory")),
            #[cfg(not(any(feature = "wal", feature = "journal_modes")))]
            Prag::JournalMode => row1(text(b"delete")),
            #[cfg(all(feature = "wal", not(feature = "journal_modes")))]
            Prag::JournalMode => row1(text(if self.pager.wal_mode() {
                b"wal"
            } else {
                b"delete"
            })),
            // hipp syncs the journal before any page moves and
            // the file before the journal goes: FULL.
            #[cfg(not(feature = "wal"))]
            Prag::Synchronous => row1(int(2)),
            // The safety level `PRAGMA synchronous` set (v0.16, `wal`).
            #[cfg(feature = "wal")]
            Prag::Synchronous => row1(int(i64::from(self.pager.wal_cfg.sync) - 1)),
            #[cfg(feature = "wal")]
            Prag::JournalSizeLimit => row1(int(self.pager.wal_cfg.size_limit)),
            #[cfg(feature = "wal")]
            Prag::WalAutocheckpoint => row1(int(i64::from(self.pager.wal_cfg.autocheckpoint))),
            // A checkpoint is run by the statement (`step_pragma`).
            #[cfg(feature = "wal")]
            Prag::WalCheckpoint => return Err(Error::Unsupported),
            // Run by the statement (`run_pragma`).
            #[cfg(feature = "autovacuum")]
            Prag::IncrementalVacuum => return Err(Error::Unsupported),
            Prag::CacheSize => row1(int(i64::from(self.prag.cache_size))),
            Prag::TempStore => row1(int(i64::from(self.prag.temp_store))),
            Prag::CellSizeCheck => row1(int(i64::from(self.prag.cell_size_check))),
            Prag::QueryOnly => row1(int(i64::from(self.prag.query_only))),
            Prag::AnalysisLimit => row1(int(i64::from(self.prag.analysis_limit))),
            Prag::DataVersion => row1(int(i64::from(self.pager.data_version))),
            Prag::SecureDelete => row1(int(i64::from(self.pager.secure_delete))),
            Prag::MaxPageCount => row1(int(i64::from(self.pager.max_pages))),
            // No row for an in-memory or TEMP database (the pin's
            // file control is not found there).
            Prag::MmapSize if self.pager.storage().is_memory() || self.is_temp => AVec::new(),
            Prag::MmapSize => row1(int(self.prag.mmap_size)),
            // Rows only with mask bit 0x01, which the statement runs
            // (`Statement::optimize`).
            Prag::Optimize => AVec::new(),
            // The TEMP database's (and an in-memory one's) locking is
            // always EXCLUSIVE; unqualified, the default mode.
            #[cfg(feature = "journal_modes")]
            Prag::LockingMode => {
                let x = if self.is_temp {
                    true
                } else if p.main_only || self.is_attached() {
                    self.pager.exclusive()
                } else {
                    self.prag.lock_exclusive
                };
                row1(text(if x { b"exclusive" } else { b"normal" }))
            }
            #[cfg(feature = "pragma_lists")]
            Prag::CompileOptions | Prag::FunctionList | Prag::ModuleList | Prag::PragmaList => {
                self.list_rows(prag)
            }
            #[cfg(feature = "pragma_settings")]
            Prag::Set(s) => self.setting_rows(s),
            Prag::BusyTimeout => row1(int(i64::from(self.prag.busy_timeout))),
            Prag::ForeignKeys => row1(int(i64::from(self.prag.foreign_keys))),
            #[cfg(feature = "foreign_keys")]
            Prag::DeferForeignKeys => row1(int(i64::from(self.fk.defer))),
            // Reads the file (`Statement::fk_check`): not as a
            // table-valued function.
            #[cfg(feature = "foreign_keys")]
            Prag::ForeignKeyCheck => return Err(Error::Unsupported),
            Prag::RecursiveTriggers => row1(int(i64::from(self.prag.recursive_triggers))),
            #[cfg(feature = "vtab")]
            Prag::WritableSchema => row1(int(i64::from(self.prag.writable_schema))),
            Prag::IgnoreCheckConstraints => row1(int(i64::from(self.prag.ignore_checks))),
            Prag::CaseSensitiveLike => AVec::new(),
            Prag::CollationList => {
                let mut rows = AVec::new();
                let mut names: AVec<&[u8]> = AVec::new();
                #[cfg(feature = "functions")]
                for n in self.env.notes.collations.names().into_iter().rev() {
                    if crate::record::Coll::named(n).is_none() {
                        names.push(n);
                    }
                }
                for n in [b"BINARY" as &[u8], b"NOCASE", b"RTRIM"] {
                    names.push(n);
                }
                for (i, n) in names.iter().enumerate() {
                    push_row(&mut rows, &[int(i as i64), text(n)]);
                }
                rows
            }
            Prag::DatabaseList => {
                let mut rows = AVec::new();
                push_row(
                    &mut rows,
                    &[
                        int(0),
                        text(b"main"),
                        text(self.pager.storage().file_name()),
                    ],
                );
                if self.temp.is_some() {
                    push_row(&mut rows, &[int(1), text(b"temp"), text(b"")]);
                }
                // The attached databases, numbered from 2 (v0.16,
                // `attach`).
                #[cfg(feature = "attach")]
                for (i, a) in self.attached.iter().enumerate() {
                    push_row(
                        &mut rows,
                        &[
                            int(i as i64 + 2),
                            text(a.name.as_slice()),
                            text(a.conn.pager.storage().file_name()),
                        ],
                    );
                }
                rows
            }
            #[cfg(feature = "pragma_tables")]
            Prag::TableInfo | Prag::TableXinfo
                if !p.main_only
                    && arg.is_some_and(|a| self.temp_view(a).is_some())
                    && let Some(s) = self.temp_view_select(arg.unwrap_or_default(), arena)? =>
            {
                self.view_rows(arena, &s, AVec::new(), prag == Prag::TableXinfo)?
            }
            Prag::TableInfo | Prag::TableXinfo => match arg {
                Some(a) => self.table_info_rows(arena, a, prag == Prag::TableXinfo)?,
                None => AVec::new(),
            },
            Prag::IndexList => match arg {
                Some(a) => self.index_list_rows(a)?,
                None => AVec::new(),
            },
            Prag::IndexInfo | Prag::IndexXinfo => match arg {
                Some(a) => self.index_info_rows(a, prag == Prag::IndexXinfo)?,
                None => AVec::new(),
            },
            Prag::ForeignKeyList => match arg {
                Some(a) => self.fk_rows(a)?,
                None => AVec::new(),
            },
            Prag::TableList => {
                let mut rows = AVec::new();
                for o in self.hash_order().iter() {
                    #[allow(clippy::type_complexity)]
                    let (name, shown, ty, ncol, strict, wr): (
                        &[u8],
                        &[u8],
                        &[u8],
                        usize,
                        bool,
                        bool,
                    ) = match o {
                        Obj::Table(t) => {
                            let n = handle_bytes(ca, t.name);
                            // A virtual table's shadow table (v0.16,
                            // `vtab`).
                            #[cfg(feature = "vtab")]
                            let ty: &[u8] = if self.catalog.is_shadow(ca, n) {
                                b"shadow"
                            } else {
                                b"table"
                            };
                            #[cfg(not(feature = "vtab"))]
                            let ty: &[u8] = b"table";
                            (n, n, ty, t.columns.len(), t.strict, !t.has_rowid())
                        }
                        #[cfg(feature = "vtab")]
                        Obj::Vtab(v) => {
                            let n = handle_bytes(ca, v.name);
                            let ncol = v.tab.as_ref().map_or(0, |t| t.cols.len());
                            (n, n, b"virtual", ncol, false, false)
                        }
                        Obj::View(v) => {
                            // The planned columns (v0.16 fix: the
                            // catalog's list is empty for a view
                            // hipp did not derive at load); none
                            // for one that cannot be planned, as
                            // on the pin.
                            let n = handle_bytes(ca, v.name);
                            // (None while one is being found: a
                            // view over pragma_table_list.)
                            let ncol = if self.listing.replace(true) {
                                0
                            } else {
                                let c = self.view_columns(n).map_or(0, |c| c.len());
                                self.listing.set(false);
                                c
                            };
                            (n, n, b"view", ncol, false, false)
                        }
                        Obj::Schema => (
                            b"sqlite_master",
                            b"sqlite_schema",
                            b"table",
                            5,
                            false,
                            false,
                        ),
                    };
                    if arg.is_some_and(|a| !eq_ci(a, name)) {
                        continue;
                    }
                    // An attached database lists itself by its name
                    // (v0.16, `attach`).
                    #[cfg(feature = "attach")]
                    let label = self.schema_label();
                    #[cfg(not(feature = "attach"))]
                    let label = b"main";
                    push_row(
                        &mut rows,
                        &[
                            text(label),
                            text(shown),
                            text(ty),
                            int(ncol as i64),
                            int(i64::from(wr)),
                            int(i64::from(strict)),
                        ],
                    );
                }
                #[cfg(feature = "attach")]
                let main_only = p.main_only || self.alias.is_some();
                #[cfg(not(feature = "attach"))]
                let main_only = p.main_only;
                // The TEMP database's objects (v0.16), as `temp`.
                if !main_only && let Some(tc) = &self.temp {
                    let tp = PragmaPlan {
                        prag: Some(Prag::TableList),
                        arg: p.arg.clone(),
                        numeric: false,
                        main_only: true,
                    };
                    let trows = tc.pragma_rows(arena, &tp).map_err(temp::mem_err)?;
                    for r in trows.iter() {
                        if matches!(r.as_slice().get(1), Some(OwnedValue::Text(n)) if n.as_slice() == b"sqlite_schema")
                        {
                            continue;
                        }
                        let mut r = r.clone();
                        if let Some(v) = r.as_mut_slice().first_mut() {
                            *v = text(b"temp");
                        }
                        // A view over main tables is planned here, as
                        // for `table_info`.
                        #[cfg(feature = "pragma_tables")]
                        if let Some(OwnedValue::Text(n)) = r.as_slice().get(1)
                            && let Ok(Some(s)) = self.temp_view_select(n.as_slice(), arena)
                            && let Ok(names) = self.select_names(arena, &s, AVec::new())
                            && let Some(v) = r.as_mut_slice().get_mut(3)
                        {
                            *v = int(names.len() as i64);
                        }
                        rows.push(r);
                    }
                }
                if !main_only && arg.is_none_or(|a| eq_ci(a, b"sqlite_temp_master")) {
                    push_row(
                        &mut rows,
                        &[
                            text(b"temp"),
                            text(b"sqlite_temp_schema"),
                            text(b"table"),
                            int(5),
                            int(0),
                            int(0),
                        ],
                    );
                }
                // Then each attached database's, under its name (v0.16,
                // `attach`).
                #[cfg(feature = "attach")]
                if !main_only {
                    let ap = PragmaPlan {
                        prag: Some(Prag::TableList),
                        arg: p.arg.clone(),
                        numeric: false,
                        main_only: true,
                    };
                    for a in self.attached.iter() {
                        if self.explicit_txn {
                            a.used.set(true);
                        }
                        for r in a.conn.pragma_rows(arena, &ap)?.iter() {
                            rows.push(r.clone());
                        }
                    }
                }
                rows
            }
            // Statement-time only (they read the file).
            Prag::IntegrityCheck | Prag::QuickCheck => return Err(Error::Unsupported),
        })
    }

    /// `table_info` / `table_xinfo` of a table, view or schema
    /// table.
    pub(super) fn table_info_rows(
        &self,
        arena: &Arena,
        name: &[u8],
        x: bool,
    ) -> Result<Rows, S::Error> {
        let ca = &self.catalog_arena;
        let mut rows = AVec::new();
        let schema_cols: [(&[u8], &[u8]); 5] = [
            (b"type", b"TEXT"),
            (b"name", b"TEXT"),
            (b"tbl_name", b"TEXT"),
            (b"rootpage", b"INT"),
            (b"sql", b"TEXT"),
        ];
        if crate::schema::Catalog::is_schema_name(name)
            || eq_ci(name, b"sqlite_temp_schema")
            || eq_ci(name, b"sqlite_temp_master")
        {
            for (i, (n, d)) in schema_cols.iter().enumerate() {
                let mut r = [
                    int(i as i64),
                    text(n),
                    text(d),
                    int(0),
                    OwnedValue::Null,
                    int(0),
                    int(0),
                ];
                if !x {
                    r[6] = OwnedValue::Null;
                }
                push_row(&mut rows, &r[..if x { 7 } else { 6 }]);
            }
            return Ok(rows);
        }
        // A virtual table's declared columns (v0.16, `vtab`): HIDDEN
        // ones only in table_xinfo.
        #[cfg(feature = "vtab")]
        if let Some(found) = self.vtab_named(name) {
            let (tab, _) = found?;
            let mut cid = 0i64;
            for c in tab.cols.iter() {
                #[cfg(feature = "fts4")]
                if c.name.as_slice() == crate::vtab::FTS3_ROW {
                    continue;
                }
                if c.hidden && !x {
                    continue;
                }
                let mut r = AVec::new();
                r.push(int(cid));
                r.push(text(c.name.as_slice()));
                r.push(text(c.decl));
                r.push(int(0));
                r.push(OwnedValue::Null);
                r.push(int(0));
                if x {
                    r.push(int(i64::from(c.hidden)));
                }
                push_row(&mut rows, r.as_slice());
                cid += 1;
            }
            let _ = arena;
            return Ok(rows);
        }
        if let Some(t) = self.catalog.find(ca, name) {
            let t = t.usable::<S::Error>()?;
            let sc = self.ddl_scratch();
            let Ast::CreateTable {
                columns,
                pk_columns,
                ..
            } = crate::sql::parse::<S::Error>(handle_bytes(ca, t.sql), &sc, self.lim())?
            else {
                return Err(Error::CorruptRecord);
            };
            let mut cid = 0i64;
            for (i, c) in columns.iter().enumerate() {
                let hidden = if c.generated {
                    if c.stored { 3 } else { 2 }
                } else {
                    0
                };
                if hidden != 0 && !x {
                    continue;
                }
                let cname = handle_bytes(&sc, c.name);
                let pk = pk_columns
                    .iter()
                    .position(|p| eq_ci(handle_bytes(&sc, *p), cname))
                    .map_or(0, |k| k as i64 + 1);
                let dflt = match c.dflt_text {
                    Some(h) => text(handle_bytes(&sc, h)),
                    None => OwnedValue::Null,
                };
                let mut r = AVec::new();
                r.push(int(if x { i as i64 } else { cid }));
                r.push(text(cname));
                r.push(text(shown_type(handle_bytes(&sc, c.decl)).as_slice()));
                // The catalog's flag: a WITHOUT ROWID table's key
                // columns are NOT NULL too (v0.16).
                let nn = t
                    .columns
                    .as_slice()
                    .get(i)
                    .map_or(c.not_null, |tc| tc.not_null);
                r.push(int(i64::from(nn)));
                r.push(dflt);
                r.push(int(pk));
                if x {
                    r.push(int(hidden));
                }
                rows.push(r);
                cid += 1;
            }
            return Ok(rows);
        }
        if let Some(v) = self.catalog.find_view(ca, name) {
            let (select, cols) = self.expand_view(arena, v)?;
            return self.view_rows(arena, &select, cols, x);
        }
        Ok(rows)
    }

    /// `table_info` / `table_xinfo` of a view that reads `select`, its
    /// column list `cols`: the columns as planned (v0.16: views
    /// execute); one that cannot be planned is the planner's error, as
    /// on the pin ("no such table: ...").
    fn view_rows(
        &self,
        arena: &Arena,
        select: &crate::sql::SelectStmt,
        cols: AVec<ABytes>,
        x: bool,
    ) -> Result<Rows, S::Error> {
        let mut rows = AVec::new();
        let names = self.select_names(arena, select, cols)?;
        let mut types = self.view_types(arena, select);
        if types.len() != names.len() {
            // A column list of another length than the SELECT
            // (planned anyway, as on the pin): no types.
            types = AVec::new();
        }
        for (i, c) in names.iter().enumerate() {
            let ty = types.as_slice().get(i).cloned().unwrap_or_default();
            let mut r = AVec::new();
            r.push(int(i as i64));
            r.push(text(c.as_slice()));
            r.push(OwnedValue::Text(ty));
            r.push(int(0));
            r.push(OwnedValue::Null);
            r.push(int(0));
            if x {
                r.push(int(0));
            }
            rows.push(r);
        }
        Ok(rows)
    }

    /// A view's column declared types, the pin's
    /// `sqlite3SubqueryColumnTypes`: a column reference keeps its
    /// column's declared type when the expression's affinity
    /// agrees; otherwise the affinity's standard name (`NUM` for
    /// NUMERIC), or none for an expression without affinity. The
    /// view's SELECT is planned with the views and CTEs it reads
    /// expanded as derived tables (`Connection::expand_view`); a
    /// SELECT hipp cannot plan gives no types.
    fn view_types(&self, arena: &Arena, select: &crate::sql::SelectStmt) -> AVec<AVec<u8>> {
        let mut out = AVec::new();
        let ckpt = arena.checkpoint();
        let r = (|| -> Result<AVec<AVec<u8>>, S::Error> {
            // (The pin types the SELECT as written, not as flattened.)
            #[cfg(feature = "planner")]
            let select = &{
                let mut s = select.clone();
                super::unfold::unmark(&mut s);
                s
            };
            let plan = self.plan_uncoded(select, arena, false)?;
            let mut types = AVec::new();
            let w = plan.width();
            for i in 0..w {
                let item = plan.items.as_slice().get(i).or_else(|| {
                    plan.values
                        .as_slice()
                        .first()
                        .and_then(|r| r.as_slice().get(i))
                });
                let aff = crate::rules::compound_affinity(
                    item.and_then(|e| item_aff(&plan, e)),
                    &plan,
                    plan.compound.as_slice(),
                    i,
                );
                let z = item.and_then(|e| self.ztype(&plan, e));
                let ty: AVec<u8> = match (z, aff) {
                    (Some(z), Some(a)) if crate::record::affinity_of(z.as_slice()) == a => {
                        shown_type(z.as_slice())
                    }
                    (_, Some(Affinity::Numeric)) => copy_vec(b"NUM"),
                    (_, Some(Affinity::Blob)) => copy_vec(b"BLOB"),
                    (_, Some(Affinity::Integer)) => copy_vec(b"INT"),
                    (_, Some(Affinity::Real)) => copy_vec(b"REAL"),
                    (_, Some(Affinity::Text)) => copy_vec(b"TEXT"),
                    (_, None | Some(Affinity::None)) => AVec::new(),
                };
                types.push(ty);
            }
            Ok(types)
        })();
        if let Ok(t) = r {
            out = t;
        }
        arena.rewind(ckpt);
        out
    }

    /// The declared type a result item carries through (the
    /// pin's `columnType`): a table column's (none when it was
    /// declared without one), a derived table's item's, the
    /// rowid's `INTEGER`.
    fn ztype(&self, plan: &crate::query::SubPlan, e: &RExpr) -> Option<AVec<u8>> {
        match e {
            RExpr::Collate(x, ..) => self.ztype(plan, x),
            RExpr::Rowid(_) => Some(copy_vec(b"INTEGER")),
            RExpr::Column(slot, ..) => {
                let mut base = 0usize;
                for sp in plan.sources.iter() {
                    if let Some(k) = slot.checked_sub(base).filter(|k| *k < sp.ncols) {
                        // A table-valued function's columns have no
                        // declared type (v0.16, `json`).
                        #[cfg(any(feature = "json", feature = "vtab"))]
                        if sp.tvf != 0 {
                            return None;
                        }
                        if let Some(d) = &sp.derived {
                            // A compound's select is its rightmost
                            // core on the pin (`pSel` of the FROM
                            // item), whose item `columnType` reads
                            // (v0.17: `(SELECT a ... UNION ALL SELECT
                            // 2.5)` names no type, so `INT`).
                            let d = d.compound.as_slice().last().map_or(&**d, |(_, c)| &**c);
                            let it = d.items.as_slice().get(k).or_else(|| {
                                d.values
                                    .as_slice()
                                    .first()
                                    .and_then(|r| r.as_slice().get(k))
                            })?;
                            return self.ztype(d, it);
                        }
                        #[cfg(feature = "attach")]
                        if sp.ext != 0 {
                            let decl = self.ext_col(sp.ext, k)?.1;
                            return if decl.is_empty() { None } else { Some(decl) };
                        }
                        let (cat, ca) = match self.temp.as_deref() {
                            Some(tc) if sp.temp => (&tc.catalog, &tc.catalog_arena),
                            _ => (&self.catalog, &self.catalog_arena),
                        };
                        let t = cat.tables.iter().find(|t| t.root == sp.root)?;
                        let decl = handle_bytes(ca, t.columns.as_slice().get(k)?.decl);
                        return if decl.is_empty() {
                            None
                        } else {
                            Some(copy_vec(decl))
                        };
                    }
                    base = base.saturating_add(sp.ncols);
                }
                None
            }
            _ => None,
        }
    }

    /// The indexes of table `t` in the pin's `pIndex` list order
    /// (newest first, those of an ON CONFLICT REPLACE constraint last).
    pub(super) fn table_indexes<'x>(&'x self, t: &'x [u8]) -> AVec<&'x crate::schema::IndexDef> {
        let ca = &self.catalog_arena;
        let mut v: AVec<&crate::schema::IndexDef> = AVec::new();
        for i in self.catalog.indexes_for(ca, t) {
            v.push(i);
        }
        let mut out = AVec::new();
        for last in [false, true] {
            for i in v.iter().rev() {
                if (i.conflict == Some(crate::sql::ConflictAction::Replace)) == last {
                    out.push(*i);
                }
            }
        }
        out
    }

    fn index_list_rows(&self, name: &[u8]) -> Result<Rows, S::Error> {
        let ca = &self.catalog_arena;
        let mut rows = AVec::new();
        let Some(t) = self.catalog.find(ca, name) else {
            return Ok(rows);
        };
        let tname = handle_bytes(ca, t.name);
        // The k-th autoindex of the table serves its k-th
        // constraint set (catalog order).
        let mut auto_pos: AVec<(u32, bool)> = AVec::new();
        let mut k = 0usize;
        for ix in self.catalog.indexes_for(ca, tname) {
            if ix.origin == crate::schema::IndexOrigin::Auto {
                let pk = t.auto_sets.as_slice().get(k).is_some_and(|s| s.primary_key);
                auto_pos.push((ix.root, pk));
                k += 1;
            }
        }
        for (seq, ix) in self.table_indexes(tname).iter().enumerate() {
            let origin: &[u8] = match ix.origin {
                crate::schema::IndexOrigin::Explicit => b"c",
                crate::schema::IndexOrigin::Auto => {
                    if auto_pos.iter().any(|(r, pk)| *r == ix.root && *pk) {
                        b"pk"
                    } else {
                        b"u"
                    }
                }
            };
            let partial = ix
                .sql
                .is_some_and(|h| sql_has_where::<S::Error>(handle_bytes(ca, h)));
            push_row(
                &mut rows,
                &[
                    int(seq as i64),
                    text(handle_bytes(ca, ix.name)),
                    int(i64::from(ix.unique)),
                    text(origin),
                    int(i64::from(partial)),
                ],
            );
        }
        Ok(rows)
    }

    fn index_info_rows(&self, name: &[u8], x: bool) -> Result<Rows, S::Error> {
        let ca = &self.catalog_arena;
        let mut rows = AVec::new();
        let ix = self.catalog.find_index(ca, name);
        // No index of that name: a WITHOUT ROWID table's name
        // describes its PRIMARY KEY index (v0.16), as on the pin.
        #[cfg(feature = "without_rowid")]
        let ix = ix.or_else(|| {
            let t = self.catalog.find(ca, name).filter(|t| !t.has_rowid())?;
            self.catalog
                .indexes_for(ca, handle_bytes(ca, t.name))
                .find(|i| i.clustered)
        });
        let Some(ix) = ix else {
            return Ok(rows);
        };
        if ix.opaque && !ix.coll_missing() {
            // An expression / partial index hipp cannot describe.
            return Err(Error::Unsupported);
        }
        let Some(t) = self.catalog.find(ca, handle_bytes(ca, ix.table)) else {
            return Ok(rows);
        };
        let n = ix.columns.len();
        // Key column `i`'s collation `c`, as the index's text or else
        // the text of its table column `k` spells it (v0.17,
        // `pragma_tables`; the canonical name without it).
        #[cfg(not(feature = "pragma_tables"))]
        let spelled =
            |_: Option<usize>, _: Option<usize>, c: crate::record::Coll| text(coll_name(c));
        #[cfg(feature = "pragma_tables")]
        let sc = scratch();
        #[cfg(feature = "pragma_tables")]
        let spelled = |i: Option<usize>, k: Option<usize>, c| {
            let of =
                |sql, k, index| written_coll::<S::Error>(handle_bytes(ca, sql), k, index, c, &sc);
            i.zip(ix.sql)
                .and_then(|(i, q)| of(q, i, true))
                .or_else(|| of(t.sql, k?, false))
                .map_or_else(|| text(coll_name(c)), OwnedValue::Text)
        };
        for (i, c) in ix.columns.iter().enumerate() {
            let col = c.col.or(t.rowid_alias);
            // An expression column (v0.16, `expr_index`): cid -2,
            // no name, as on the pin.
            #[cfg(feature = "expr_index")]
            let col = match &ix.ext {
                Some(x) if x.exprs.as_slice().get(i).is_some_and(|e| e.is_some()) => {
                    Some(usize::MAX)
                }
                _ => col,
            };
            let (cid, cname) = match col {
                #[cfg(feature = "expr_index")]
                Some(usize::MAX) => (-2, OwnedValue::Null),
                Some(k) => (
                    k as i64,
                    t.columns
                        .as_slice()
                        .get(k)
                        .map_or(OwnedValue::Null, |c| text(handle_bytes(ca, c.name))),
                ),
                None => (-1, OwnedValue::Null),
            };
            let mut r = AVec::new();
            r.push(int(i as i64));
            r.push(int(cid));
            r.push(cname);
            if x {
                r.push(int(i64::from(c.desc)));
                r.push(spelled(Some(i), c.col, c.coll));
                r.push(int(1));
            }
            rows.push(r);
        }
        // A WITHOUT ROWID table's index ends with columns, not the
        // rowid (v0.16): the clustered key with every other stored
        // column (BINARY), a secondary index with the key columns
        // it does not hold.
        #[cfg(feature = "without_rowid")]
        if !t.has_rowid() {
            if x {
                let col_row = |rows: &mut Rows, seq: usize, k: usize, desc: bool, coll| {
                    let cname = t
                        .columns
                        .as_slice()
                        .get(k)
                        .map_or(OwnedValue::Null, |c| text(handle_bytes(ca, c.name)));
                    push_row(
                        rows,
                        &[
                            int(seq as i64),
                            int(k as i64),
                            cname,
                            int(i64::from(desc)),
                            spelled(None, Some(k), coll),
                            int(0),
                        ],
                    );
                };
                let mut seq = n;
                if ix.clustered {
                    for (k, c) in t.columns.iter().enumerate() {
                        let virt = c.gen_expr.is_some() && !c.stored;
                        if virt || ix.columns.iter().any(|kc| kc.col == Some(k)) {
                            continue;
                        }
                        col_row(&mut rows, seq, k, false, crate::record::Coll::Binary);
                        seq += 1;
                    }
                } else if let Some(pk) = self
                    .catalog
                    .indexes_for(ca, handle_bytes(ca, t.name))
                    .find(|i| i.clustered)
                {
                    for pc in pk.columns.iter() {
                        let held = ix.columns.iter().enumerate().any(|(i, kc)| {
                            #[cfg(feature = "expr_index")]
                            if ix.ext.as_ref().is_some_and(|e| {
                                e.exprs.as_slice().get(i).is_some_and(|x| x.is_some())
                            }) {
                                return false;
                            }
                            let _ = i;
                            kc.col == pc.col && kc.coll == pc.coll
                        });
                        if held {
                            continue;
                        }
                        // A UNIQUE constraint's index appends them
                        // ascending (the pin's `bAscKeyBug`).
                        let desc = pc.desc && ix.origin != crate::schema::IndexOrigin::Auto;
                        if let Some(k) = pc.col {
                            col_row(&mut rows, seq, k, desc, pc.coll);
                            seq += 1;
                        }
                    }
                }
            }
            return Ok(rows);
        }
        if x {
            push_row(
                &mut rows,
                &[
                    int(n as i64),
                    int(-1),
                    OwnedValue::Null,
                    int(0),
                    text(b"BINARY"),
                    int(0),
                ],
            );
        }
        Ok(rows)
    }

    /// An arena to parse stored SQL in, which may name the application's
    /// collations.
    fn ddl_scratch(&self) -> Arena {
        #[cfg(feature = "sql")]
        return scratch().with_functions(&self.env.notes);
        #[cfg(not(feature = "sql"))]
        scratch()
    }

    /// The parsed FOREIGN KEY clauses of one table.
    fn fk_rows(&self, name: &[u8]) -> Result<Rows, S::Error> {
        let ca = &self.catalog_arena;
        let mut rows = AVec::new();
        let Some(t) = self.catalog.find(ca, name) else {
            return Ok(rows);
        };
        let t = t.usable::<S::Error>()?;
        let sc = self.ddl_scratch();
        let Ast::CreateTable { fkeys, .. } =
            crate::sql::parse::<S::Error>(handle_bytes(ca, t.sql), &sc, self.lim())?
        else {
            return Err(Error::CorruptRecord);
        };
        for (id, fk) in fkeys.iter().rev().enumerate() {
            for (seq, f) in fk.from.iter().enumerate() {
                let fb = handle_bytes(&sc, *f);
                let from = t
                    .columns
                    .iter()
                    .map(|c| handle_bytes(ca, c.name))
                    .find(|c| eq_ci(c, fb))
                    .unwrap_or(fb);
                let to = match fk.to.as_slice().get(seq) {
                    Some(h) => text(handle_bytes(&sc, *h)),
                    None => OwnedValue::Null,
                };
                push_row(
                    &mut rows,
                    &[
                        int(id as i64),
                        int(seq as i64),
                        text(handle_bytes(&sc, fk.table)),
                        text(from),
                        to,
                        text(action_name(fk.on_update)),
                        text(action_name(fk.on_delete)),
                        text(b"NONE"),
                    ],
                );
            }
        }
        Ok(rows)
    }

    /// Whether table `name` takes part in a foreign key, as child
    /// or parent (v0.16): with `PRAGMA foreign_keys = ON` a write
    /// to it is refused in a build without `foreign_keys`, which
    /// does not enforce them.
    #[cfg(not(feature = "foreign_keys"))]
    pub(super) fn fk_guard(&self, name: &[u8]) -> Result<(), S::Error> {
        if !self.prag.foreign_keys {
            return Ok(());
        }
        let ca = &self.catalog_arena;
        let sc = self.ddl_scratch();
        for t in self.catalog.tables.iter() {
            sc.reset();
            let Ok(Ast::CreateTable { fkeys, .. }) =
                crate::sql::parse::<S::Error>(handle_bytes(ca, t.sql), &sc, self.lim())
            else {
                continue;
            };
            let child = eq_ci(handle_bytes(ca, t.name), name);
            if fkeys
                .iter()
                .any(|f| child || eq_ci(handle_bytes(&sc, f.table), name))
            {
                return Err(Error::Unsupported);
            }
        }
        Ok(())
    }

    /// A table-valued pragma function in FROM (`pragma_table_info
    /// ('t')`), as the SELECT of its rows: `None` when `name` is
    /// no such function. Arguments must be constant (a
    /// correlated argument is refused); a second argument names
    /// the schema (`main`; any other gives no rows).
    pub(super) fn pragma_source(
        &self,
        arena: &Arena,
        name: &[u8],
        args: Option<&AVec<Expr>>,
    ) -> Result<Option<SelectStmt>, S::Error> {
        // The empty temp schema — or, on the temp database itself
        // (a TEMP view's stored text), its own schema table.
        if eq_ci(name, b"sqlite_temp_schema") || eq_ci(name, b"sqlite_temp_master") {
            if args.is_some() {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                });
            }
            if self.is_temp {
                let sql = b"SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema";
                return self.select_of(arena, sql).map(Some);
            }
            let sql = b"SELECT CAST(NULL AS TEXT) AS type, CAST(NULL AS TEXT) AS name, \
CAST(NULL AS TEXT) AS tbl_name, CAST(NULL AS INT) AS rootpage, CAST(NULL AS TEXT) AS sql LIMIT 0";
            return self.select_of(arena, sql).map(Some);
        }
        let Some(rest) = name
            .get(7..)
            .filter(|_| eq_ci(name.get(..7).unwrap_or_default(), b"pragma_"))
        else {
            return Ok(None);
        };
        let prag = match PRAGMAS.iter().find(|(n, _)| eq_ci(n.as_bytes(), rest)) {
            // (The pin has no `pragma_wal_checkpoint` /
            // `pragma_wal_autocheckpoint`, v0.16 `wal`.)
            Some((_, p)) if *p != Prag::CaseSensitiveLike && !p.no_table() => *p,
            _ => return Ok(None),
        };
        if matches!(prag, Prag::IntegrityCheck | Prag::QuickCheck) {
            // These read the file, which planning cannot.
            return Err(Error::Unsupported);
        }
        let mut vals: AVec<Option<AVec<u8>>> = AVec::new();
        for e in args.map(|a| a.as_slice()).unwrap_or_default() {
            let v = match crate::query::eval_const::<S::Error>(e, arena) {
                Ok(v) => v,
                Err(Error::Schema {
                    kind: SchemaKind::UnknownColumn | SchemaKind::AmbiguousColumn,
                }) => return Err(Error::Unsupported),
                Err(e) => return Err(e),
            };
            vals.push(match v {
                OwnedValue::Null => None,
                OwnedValue::Integer(i) => {
                    let mut t = AVec::new();
                    dec(i, &mut t);
                    Some(t)
                }
                OwnedValue::Text(t) | OwnedValue::Blob(t) => Some(t),
                OwnedValue::Real(_) => return Err(Error::Unsupported),
            });
        }
        // The pin's hidden columns (v0.16 fix): `arg` for a pragma
        // that takes a name, `schema` for one that reads a database
        // (not table_list); more arguments are its "too many
        // arguments on pragma_x() - max N".
        let (has_arg, has_schema) = prag.hidden();
        if vals.len() > usize::from(has_arg) + usize::from(has_schema) {
            return Err(crate::error::says!(
                arena,
                WrongArgumentCount,
                "too many arguments on {}() - max {}",
                crate::error::Nm(name),
                usize::from(has_arg) + usize::from(has_schema)
            ));
        }
        let arg = vals
            .as_slice()
            .first()
            .filter(|_| has_arg)
            .cloned()
            .flatten();
        let schema = vals
            .as_slice()
            .get(usize::from(has_arg))
            .filter(|_| has_schema)
            .cloned()
            .flatten();
        // An attached database named by the schema argument, or —
        // without one — holding the object (temp, main, then attached
        // in order) answers (v0.16, `attach`).
        #[cfg(feature = "attach")]
        {
            let att = match (&schema, &arg) {
                (Some(s), _) => self.att_index(s.as_slice()),
                (None, Some(a)) if prag != Prag::TableList && !self.attached.is_empty() => {
                    // (`main_has` counts views.)
                    let elsewhere = self.temp_taken(a.as_slice())
                        || self.main_has(a.as_slice(), false)
                        || self.main_has(a.as_slice(), true);
                    if elsewhere {
                        None
                    } else {
                        self.attached.iter().position(|x| {
                            let ca = &x.conn.catalog_arena;
                            x.conn.catalog.taken(ca, a.as_slice()).is_some()
                        })
                    }
                }
                _ => None,
            };
            if let Some(i) = att
                && let Some(x) = self.attached.as_slice().get(i)
            {
                // It reads that database: inside a transaction, DETACH
                // finds it locked (v0.16 review fix).
                if self.explicit_txn {
                    x.used.set(true);
                }
                let mut a2 = AVec::new();
                if let Some(a) = args {
                    for (k, e) in a.iter().enumerate() {
                        if k < usize::from(has_arg) {
                            a2.push(e.clone());
                        }
                    }
                }
                return x.conn.pragma_source(arena, name, Some(&a2));
            }
        }
        // A schema other than main: the temp database holds no
        // objects in hipp (`sqlite_temp_schema` is empty), but its
        // header values are not hipp's to report (as for `PRAGMA
        // temp.x`); any other name is unknown.
        let temp = schema
            .as_ref()
            .is_some_and(|s| eq_ci(s.as_slice(), b"temp"));
        if let Some(s) = &schema {
            if temp && !has_arg {
                return Err(Error::Unsupported);
            }
            if !temp && !eq_ci(s.as_slice(), b"main") {
                return Err(crate::error::says!(
                    arena,
                    UnknownDatabase,
                    "unknown database {}",
                    crate::error::Nm(literal(s.as_slice()).as_slice())
                ));
            }
        }
        // v0.16: a name the TEMP database has (temp first, as on the
        // pin), or the `temp` schema: that database's rows.
        let in_temp = has_arg
            && prag != Prag::TableList
            && !self.is_temp
            && match (&schema, &arg) {
                (Some(_), Some(_)) => temp,
                (None, Some(a)) => self.temp_taken(a.as_slice()),
                _ => false,
            };
        let rows = if in_temp {
            match self.temp.as_deref() {
                Some(tc) => tc
                    .pragma_rows(
                        arena,
                        &PragmaPlan {
                            prag: Some(prag),
                            arg,
                            numeric: false,
                            main_only: false,
                        },
                    )
                    .map_err(super::temp::mem_err)?,
                None => AVec::new(),
            }
        } else if temp || (has_arg && prag != Prag::TableList && arg.is_none()) {
            AVec::new()
        } else {
            self.pragma_rows(
                arena,
                &PragmaPlan {
                    prag: Some(prag),
                    arg,
                    numeric: false,
                    main_only: schema.is_some(),
                },
            )?
        };
        // The rows as `SELECT column1 AS c1, ... FROM (VALUES ...)`.
        let cols: &[&str] = match prag.columns() {
            [] => &[],
            c => c,
        };
        let one = [prag.value_name()];
        let cols = if cols.is_empty() { &one[..] } else { cols };
        let mut sql: AVec<u8> = AVec::new();
        sql.extend_from_slice(b"SELECT ");
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                sql.extend_from_slice(b", ");
            }
            if rows.is_empty() {
                sql.extend_from_slice(b"NULL");
            } else {
                sql.extend_from_slice(b"column");
                dec(i as i64 + 1, &mut sql);
            }
            sql.extend_from_slice(b" AS \"");
            sql.extend_from_slice(c.as_bytes());
            sql.push(b'"');
        }
        if rows.is_empty() {
            sql.extend_from_slice(b" LIMIT 0");
        } else {
            sql.extend_from_slice(b" FROM (VALUES ");
            for (ri, r) in rows.iter().enumerate() {
                if ri > 0 {
                    sql.push(b',');
                }
                sql.push(b'(');
                for (i, v) in r.iter().enumerate() {
                    if i > 0 {
                        sql.push(b',');
                    }
                    sql_literal(v, &mut sql, self.pager.text_enc());
                }
                sql.push(b')');
            }
            sql.push(b')');
        }
        self.select_of(arena, sql.as_slice()).map(Some)
    }

    fn select_of(&self, arena: &Arena, sql: &[u8]) -> Result<SelectStmt, S::Error> {
        match crate::sql::parse::<S::Error>(sql, arena, self.lim())? {
            Ast::Select(s) => Ok(s),
            _ => Err(Error::Unsupported),
        }
    }
}

/// An SQL literal for a pragma value: integers in decimal, text
/// as `CAST(x'..' AS TEXT)` (any bytes survive; in a UTF-16
/// database, v0.16 `utf16`, the blob holds the text's UTF-16 bytes,
/// which that CAST reads back), NULL.
fn sql_literal(v: &OwnedValue, out: &mut AVec<u8>, enc: crate::record::TextEnc) {
    match v {
        OwnedValue::Integer(i) => {
            // i64::MIN has no positive literal.
            if *i == i64::MIN {
                out.extend_from_slice(b"(-9223372036854775807-1)");
            } else {
                dec(*i, out);
            }
        }
        OwnedValue::Text(t) | OwnedValue::Blob(t) => {
            let blob = matches!(v, OwnedValue::Blob(_));
            if !blob {
                out.extend_from_slice(b"CAST(");
            }
            out.extend_from_slice(b"x'");
            #[cfg(feature = "utf16")]
            let t = &if blob {
                t.clone()
            } else {
                crate::utf16::encode(t.as_slice(), enc)
            };
            let _ = enc;
            for b in t.iter() {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push(HEX[usize::from(b >> 4)]);
                out.push(HEX[usize::from(b & 15)]);
            }
            out.push(b'\'');
            if !blob {
                out.extend_from_slice(b" AS TEXT)");
            }
        }
        _ => out.extend_from_slice(b"NULL"),
    }
}

/// Whether stored CREATE INDEX text has a WHERE clause (a
/// partial index).
fn sql_has_where<E>(sql: &[u8]) -> bool {
    let sc = scratch();
    match crate::sql::lexer::lex::<E>(sql, &sc) {
        Ok(toks) => toks.iter().any(|t| {
            matches!(t.tok, crate::sql::lexer::Tok::Ident(h, false)
                if eq_ci(handle_bytes(&sc, h), b"WHERE"))
        }),
        Err(_) => false,
    }
}

/// The affinity a view column's expression has (the pin's
/// `sqlite3ExprAffinity`, `None` for an expression with none;
/// `query::item_result_affinity`, whose scalar subquery is its
/// rightmost core's — v0.17 review fix: the leftmost's was read)
/// looking through a derived table's (an expanded
/// view's or CTE's) column to the item it reads (v0.16): such a
/// column has its item's affinity, none for a literal — where the
/// derived source's comparison affinity says BLOB.
fn item_aff(plan: &crate::query::SubPlan, e: &RExpr) -> Option<Affinity> {
    match e {
        RExpr::Collate(x, ..) => item_aff(plan, x),
        RExpr::Column(slot, ..) => {
            let mut base = 0usize;
            for sp in plan.sources.iter() {
                if let Some(k) = slot.checked_sub(base).filter(|k| *k < sp.ncols) {
                    #[cfg(any(feature = "json", feature = "vtab"))]
                    if sp.tvf != 0 {
                        return None;
                    }
                    if let Some(d) = &sp.derived {
                        let it = d.items.as_slice().get(k).or_else(|| {
                            d.values
                                .as_slice()
                                .first()
                                .and_then(|r| r.as_slice().get(k))
                        })?;
                        // (A compound's column: its cores' affinity,
                        // v0.17 review fix.)
                        return crate::rules::compound_affinity(
                            item_aff(d, it),
                            d,
                            d.compound.as_slice(),
                            k,
                        );
                    }
                    break;
                }
                base = base.saturating_add(sp.ncols);
            }
            crate::query::item_result_affinity(e)
        }
        _ => crate::query::item_result_affinity(e),
    }
}

// ----------------------------------------------------------------
// Statement-time execution: writes and the integrity check.
// ----------------------------------------------------------------

/// The virtual table of `pragma_*` function `name` (leaf
/// `pragma_tables`; the pin's `sqlite3PragmaVtabRegister` and
/// `pragmaVtabConnect`): the pragma's result columns, then `arg` and
/// `schema` HIDDEN. `None`: no pragma, or one with no table form.
/// (`pragma_integrity_check` / `pragma_quick_check` are
/// `Module::Pragma`.)
#[cfg(feature = "pragma_tables")]
pub(super) fn tvf_tab(name: &[u8]) -> Option<crate::vtab::VTab> {
    use crate::vtab::{Module, VCol, Vtab};
    let (pre, rest) = name.split_at_checked(7)?;
    if !eq_ci(pre, b"pragma_") {
        return None;
    }
    let p = lookup::<()>(rest).ok().flatten()?;
    if p.no_table()
        || matches!(
            p,
            Prag::CaseSensitiveLike | Prag::IntegrityCheck | Prag::QuickCheck
        )
    {
        return None;
    }
    let mut tab = Module::PragFn.connect(rest, &[], false).ok()?;
    for c in column_names(rest).iter() {
        tab.cols.push(VCol::new(c.as_slice(), b"", false));
    }
    let (arg, schema) = match p {
        Prag::Optimize => (true, false),
        #[cfg(feature = "foreign_keys")]
        Prag::ForeignKeyCheck => (true, true),
        _ => p.hidden(),
    };
    for (has, n) in [(arg, &b"arg"[..]), (schema, b"schema")] {
        if has {
            tab.cols.push(VCol::new(n, b"", true));
        }
    }
    Some(tab)
}

/// `s` as an SQL string literal.
pub(super) fn literal(s: &[u8]) -> AVec<u8> {
    let mut out = copy_vec(b"'");
    for b in s {
        out.push(*b);
        if *b == b'\'' {
            out.push(b'\'');
        }
    }
    out.push(b'\'');
    out
}

#[cfg(feature = "pragma_tables")]
impl<S: Storage> Statement<'_, S> {
    /// The rows (at most `need`) of pragma function `tab` for the
    /// filter's arguments `argv`: the pin's `pragmaVtabFilter`, which
    /// prepares and runs `PRAGMA "schema".name='arg'`. Rowids count
    /// from 1; the k-th hidden column reads the k-th of (`arg`,
    /// `schema`), so `schema` alone reads NULL, as on the pin.
    pub(super) async fn pragma_tvf(
        &mut self,
        tab: &crate::vtab::VTab,
        argv: &[OwnedValue],
        need: Option<usize>,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // As the pin's `%s`, up to a NUL.
        let txt = |v: &OwnedValue| match v {
            OwnedValue::Null => None,
            v => super::attach::value_text(v)
                .as_slice()
                .split(|b| *b == 0)
                .next()
                .map(copy_vec),
        };
        let mut az = [None, None];
        let first = usize::from(
            !tab.cols
                .iter()
                .any(|c| c.hidden && c.name.as_slice() == b"arg"),
        );
        for (slot, v) in az.iter_mut().skip(first).zip(argv) {
            *slot = txt(v);
        }
        let name = tab.schema.as_slice();
        // `optimize` runs ANALYZE, which would change the schema under
        // this statement: its debug form (mask bit 1) says whether there
        // is anything to run, and only then is it refused.
        let mut would_run = false;
        if eq_ci(name, b"optimize") {
            let mask = az[0]
                .as_ref()
                .map_or(0xfffe, |a| dec_or_hex(a.as_slice()).unwrap_or(0));
            would_run = mask & 1 == 0;
        }
        let mut sql = copy_vec(b"PRAGMA ");
        if let Some(s) = &az[1] {
            sql.extend_from_slice(super::alter::quoted(s.as_slice()).as_slice());
            sql.push(b'.');
        }
        sql.extend_from_slice(name);
        if would_run {
            let mask = az[0]
                .as_ref()
                .map_or(0xfffe, |a| dec_or_hex(a.as_slice()).unwrap_or(0));
            sql.push(b'=');
            dec(mask | 1, &mut sql);
        } else if let Some(a) = &az[0] {
            sql.push(b'=');
            sql.extend_from_slice(literal(a.as_slice()).as_slice());
        }
        let text = core::str::from_utf8(sql.as_slice()).map_err(|_| Error::Unsupported)?;
        // The other databases' tables this statement reads stay its own
        // (`prepare` would forget them).
        let ext = core::mem::take(&mut *self.conn.ext.borrow_mut());
        let was = core::mem::replace(&mut self.conn.prag_nest, true);
        let place = self.conn.env.notes.place();
        let r = self.conn.pragma_nested(text, need).await;
        self.conn.env.notes.set_place(place);
        self.conn.prag_nest = was;
        *self.conn.ext.borrow_mut() = ext;
        // (The pin's text names the schema as a string, and its error
        // shows the token.)
        #[cfg(feature = "error_text")]
        if let (Err(Error::Schema { kind }), Some(s)) = (&r, &az[1])
            && *kind == SchemaKind::UnknownDatabase
        {
            return Err(crate::error::says!(
                self.conn.env.notes,
                UnknownDatabase,
                "unknown database {}",
                crate::error::Nm(literal(s.as_slice()).as_slice())
            ));
        }
        let rows = r?;
        if would_run && !rows.is_empty() {
            return Err(Error::Unsupported);
        }
        let hidden = tab.cols.len() - tab.visible();
        let mut out = AVec::new();
        for (i, mut r) in rows.into_iter().enumerate() {
            for a in az.iter().take(hidden) {
                r.push(a.clone().map_or(OwnedValue::Null, OwnedValue::Text));
            }
            out.push((r, Some(i as i64 + 1)));
        }
        Ok(out)
    }
}

#[cfg(feature = "pragma_tables")]
impl<S: Storage> Connection<S> {
    /// The rows of the PRAGMA statement `text`, run inside another
    /// statement (`prag_nest`).
    async fn pragma_nested(&mut self, text: &str, need: Option<usize>) -> Result<Rows, S::Error> {
        let prep: Prep<'_, '_, S> = Box::pin(self.prepare(text));
        let mut st = prep.await?;
        let mut rows = AVec::new();
        while need.is_none_or(|n| rows.len() < n) {
            let step: core::pin::Pin<Box<dyn core::future::Future<Output = _> + '_>> =
                Box::pin(st.step());
            if step.await? == Step::Done {
                break;
            }
            let mut r = AVec::new();
            for i in 0..st.column_count() {
                r.push(
                    st.column_value(i)
                        .map_or(OwnedValue::Null, OwnedValue::from_value),
                );
            }
            rows.push(r);
        }
        Ok(rows)
    }
}

impl<S: Storage> Statement<'_, S> {
    /// Step a PRAGMA: compute its rows on the first step, then
    /// serve them; an error met after some integrity rows were
    /// produced is returned once they have been served (as the
    /// pin returns a corruption error after its result rows).
    pub(super) async fn step_pragma(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if !self.query_loaded {
            let rows = match self.run_pragma().await {
                Ok(r) => r,
                Err(e) => {
                    if self.conn.pager.in_txn() && !self.conn.explicit_txn {
                        let _ = self.conn.pager.rollback().await;
                    }
                    return Err(e);
                }
            };
            for _ in 0..rows.len() {
                self.query_rowids.push(None);
            }
            self.query_rows = rows;
            self.query_loaded = true;
            self.query_pos = 0;
        }
        if self.query_pos >= self.query_rows.len()
            && let Some(e) = self.deferred.take()
        {
            self.phase = Phase::Done;
            return Err(e);
        }
        self.step_query().await
    }

    /// `PRAGMA auto_vacuum = mode` (v0.16, `autovacuum`), as on the
    /// pin: the mode is always kept for the next VACUUM; an empty
    /// database takes it at once (its header written, as the pin's
    /// pragma creates the file); an auto-vacuum file switches between
    /// FULL and INCREMENTAL (header offset 64); a change to or from
    /// NONE otherwise waits for VACUUM.
    #[cfg(feature = "autovacuum")]
    async fn set_auto_vacuum(&mut self, want: u8, pristine: bool) -> Result<Rows, S::Error> {
        let cur = self.conn.pager.av_mode();
        if !pristine {
            self.conn.prag.vacuum_autovac = Some(want);
        }
        if want == cur {
            return Ok(AVec::new());
        }
        if pristine && want != 0 {
            crate::autovac::set_mode(&mut self.conn.pager, want).await?;
        } else if !pristine && want != 0 && cur != 0 {
            let pager = &mut self.conn.pager;
            pager.set_header_u32(64, u32::from(want == 2)).await?;
            pager.set_av_mode(want);
            pager.header_mut().auto_vacuum = want;
        } else {
            return Ok(AVec::new());
        }
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(AVec::new())
    }

    async fn run_pragma(&mut self) -> Result<Rows, S::Error> {
        let Plan::Pragma(p) = &self.plan else {
            return Err(Error::Unsupported);
        };
        // Shared, not deep-copied, per execution (v0.17 size pass).
        let p = alloc::rc::Rc::clone(p);
        let Some(prag) = p.prag else {
            return Ok(AVec::new());
        };
        if matches!(prag, Prag::IntegrityCheck | Prag::QuickCheck) {
            let quick = prag == Prag::QuickCheck;
            // v0.17 (`attach`): unqualified, the pin goes on to the
            // temp and attached databases.
            #[cfg(feature = "attach")]
            {
                let rows = self.integrity(&p, quick).await?;
                if p.main_only {
                    return Ok(rows);
                }
                return self.integrity_rest(&p, quick, rows, None).await;
            }
            #[cfg(not(feature = "attach"))]
            return self.integrity(&p, quick).await;
        }
        #[cfg(feature = "foreign_keys")]
        if prag == Prag::ForeignKeyCheck {
            return self.fk_check(&p).await;
        }
        #[cfg(feature = "wal")]
        if prag == Prag::WalCheckpoint {
            return self
                .wal_checkpoint(
                    p.arg.as_ref().map(|a| a.as_slice()),
                    #[cfg(feature = "locking")]
                    !p.main_only,
                )
                .await;
        }
        // v0.16 (`autovacuum`): one empty row per page removed; a
        // limit that is not a positive 32-bit integer (or none) is
        // every page, as the pin reads it (`sqlite3GetInt32`).
        #[cfg(feature = "autovacuum")]
        if prag == Prag::IncrementalVacuum {
            let limit = match p.arg.as_ref().and_then(|a| get_int32(a.as_slice())) {
                Some(n) if n > 0 => n as u32,
                _ => i32::MAX as u32,
            };
            #[cfg(feature = "locking")]
            self.conn.create_empty().await?;
            let steps = crate::autovac::incremental(&mut self.conn.pager, limit).await?;
            if self.conn.pager.in_txn() && !self.conn.explicit_txn {
                auto_commit!(self.conn)?;
            }
            let mut rows: Rows = AVec::new();
            for _ in 0..steps {
                rows.push(AVec::new());
            }
            return Ok(rows);
        }
        if prag == Prag::Optimize {
            return self.optimize(p.arg.as_ref().map(|a| a.as_slice())).await;
        }
        #[cfg(feature = "pragma_settings")]
        {
            if let Prag::Set(s) = prag {
                return self.run_setting(s, &p).await;
            }
            if prag == Prag::CacheSize {
                self.load_cache_size().await?;
            }
        }
        let Some(arg) = p.arg.as_ref().map(|a| copy_vec(a.as_slice())) else {
            return self.conn.pragma_rows(&self.arena, &p);
        };
        let arg = arg.as_slice();
        let pristine = self.conn.pager.layout_open()
            && self.conn.catalog.tables.is_empty()
            && self.conn.catalog.views.is_empty();
        match prag {
            Prag::UserVersion | Prag::ApplicationId => {
                let off = if prag == Prag::UserVersion { 60 } else { 68 };
                self.conn
                    .pager
                    .set_header_u32(off, atoi(arg) as u32)
                    .await?;
                if !self.conn.explicit_txn {
                    auto_commit!(self.conn)?;
                }
                Ok(AVec::new())
            }
            // Read-only counters: the argument is ignored.
            Prag::PageCount | Prag::FreelistCount => self.conn.pragma_rows(&self.arena, &p),
            // The pin's shell runs in defensive mode, where this
            // write does nothing; so does hipp.
            // (The transaction it opens creates an empty file.)
            Prag::SchemaVersion => {
                #[cfg(feature = "locking")]
                self.conn.create_empty().await?;
                Ok(AVec::new())
            }
            Prag::PageSize => {
                let n = atoi(arg);
                let ok = (512..=65536).contains(&n) && (n as u32).is_power_of_two();
                if ok && pristine && n as u32 != self.conn.pager.page_size() {
                    self.conn.pager.reformat(n as u32).await?;
                } else if ok && !pristine {
                    // Otherwise the pin records it for the next
                    // VACUUM (a bad size is ignored).
                    self.conn.prag.vacuum_page_size = Some(n as u32);
                }
                Ok(AVec::new())
            }
            Prag::Encoding => {
                const NAMES: [(&str, bool); 8] = [
                    ("UTF8", true),
                    ("UTF-8", true),
                    ("UTF-16le", false),
                    ("UTF-16be", false),
                    ("UTF16le", false),
                    ("UTF16be", false),
                    ("UTF-16", false),
                    ("UTF16", false),
                ];
                // v0.16 (`utf16`): the pin's encoding stays open
                // while the database has no schema and neither it nor
                // the TEMP database has had a schema change since the
                // open (`Pager::enc_open`).
                #[cfg(feature = "utf16")]
                let pristine = self.conn.pager.enc_open()
                    && self.conn.catalog.tables.is_empty()
                    && self.conn.catalog.views.is_empty()
                    && !self
                        .conn
                        .temp
                        .as_deref()
                        .is_some_and(|t| t.pager.schema_changed());
                if !pristine {
                    // Fixed once the database has content: ignored.
                    return Ok(AVec::new());
                }
                match NAMES.iter().position(|(n, _)| eq_ci(n.as_bytes(), arg)) {
                    #[cfg(feature = "utf16")]
                    Some(i) => {
                        use crate::record::TextEnc;
                        // `UTF-16` alone is the native order; hipp
                        // takes the pin's (x86-64): little-endian.
                        let enc = match i {
                            0 | 1 => TextEnc::Utf8,
                            3 | 5 => TextEnc::Utf16be,
                            _ => TextEnc::Utf16le,
                        };
                        self.conn.set_text_enc(enc);
                        Ok(AVec::new())
                    }
                    #[cfg(not(feature = "utf16"))]
                    Some(i) if NAMES.get(i).is_some_and(|n| n.1) => Ok(AVec::new()),
                    #[cfg(not(feature = "utf16"))]
                    Some(_) => Err(Error::UnsupportedEncoding),
                    None => Err(crate::error::says!(
                        self.conn.env.notes,
                        UnknownEncoding,
                        "unsupported encoding: {}",
                        crate::error::Nm(arg)
                    )),
                }
            }
            Prag::AutoVacuum => {
                let want = if eq_ci(arg, b"none") {
                    0
                } else if eq_ci(arg, b"full") {
                    1
                } else if eq_ci(arg, b"incremental") {
                    2
                } else {
                    match atoi(arg) {
                        x @ 0..=2 => x as u8,
                        _ => 0,
                    }
                };
                #[cfg(feature = "autovacuum")]
                return self.set_auto_vacuum(want, pristine).await;
                #[cfg(not(feature = "autovacuum"))]
                let cur = self.conn.pager.header().auto_vacuum;
                #[cfg(not(feature = "autovacuum"))]
                if want == cur || (!pristine && (want == 0 || cur == 0)) {
                    // Unchanged, or (as on the pin) a change that
                    // waits for the next VACUUM.
                    if !pristine {
                        self.conn.prag.vacuum_autovac = Some(want);
                    }
                    Ok(AVec::new())
                } else {
                    // hipp keeps no pointer maps without `autovacuum`.
                    Err(Error::Unsupported)
                }
            }
            Prag::JournalMode => {
                const MODES: [&str; 6] = ["delete", "persist", "off", "truncate", "memory", "wal"];
                // The pin takes the first mode the value is a prefix
                // of, ignoring case (`w` is WAL, `''` DELETE; v0.16
                // fix: hipp compared whole names).
                let mode = MODES.iter().position(|m| {
                    m.len() >= arg.len()
                        && eq_ci(m.as_bytes().get(..arg.len()).unwrap_or_default(), arg)
                });
                match mode {
                    // An unknown mode queries the current one.
                    None => self.conn.pragma_rows(&self.arena, &p_query(&p)),
                    #[cfg(feature = "journal_modes")]
                    Some(m) => self.set_jmode(m, &p).await,
                    // An in-memory database keeps `memory` whatever is
                    // asked, as on the pin (v0.16 fix: hipp's
                    // `:memory:` entered WAL mode).
                    #[cfg(not(feature = "journal_modes"))]
                    Some(_) if self.conn.pager.storage().is_memory() => {
                        self.conn.pragma_rows(&self.arena, &p_query(&p))
                    }
                    #[cfg(all(feature = "wal", not(feature = "journal_modes")))]
                    Some(m @ (0 | 5)) => self.set_journal_mode(m == 5, &p).await,
                    #[cfg(not(any(feature = "wal", feature = "journal_modes")))]
                    Some(0) => Ok(row1(text(b"delete"))),
                    #[cfg(not(feature = "journal_modes"))]
                    Some(_) => Err(Error::Unsupported),
                }
            }
            #[cfg(not(feature = "wal"))]
            Prag::Synchronous => {
                let level = (u32::from(safety_level(arg, false, 1)) + 1) & 7;
                let level = if level == 0 { 1 } else { level };
                if level == 3 {
                    Ok(AVec::new())
                } else {
                    // hipp always syncs as FULL does.
                    Err(Error::Unsupported)
                }
            }
            // Any safety level (v0.16, `wal`): OFF skips every sync,
            // NORMAL syncs a WAL-mode log only at checkpoints, FULL
            // and EXTRA at every commit (`pager::WalCfg::sync`).
            #[cfg(feature = "wal")]
            Prag::Synchronous => {
                let level = (safety_level(arg, false, 1).wrapping_add(1)) & 7;
                self.conn.pager.wal_cfg.sync = if level == 0 { 1 } else { level };
                Ok(AVec::new())
            }
            #[cfg(feature = "wal")]
            Prag::WalAutocheckpoint => {
                self.conn.pager.wal_cfg.autocheckpoint = atoi(arg).max(0) as u32;
                self.conn.pragma_rows(&self.arena, &p)
            }
            #[cfg(feature = "wal")]
            Prag::JournalSizeLimit => {
                self.conn.pager.wal_cfg.size_limit = atoi64(arg).max(-1);
                self.conn.pragma_rows(&self.arena, &p)
            }
            // Stored and reported (v0.17): the page pool is fixed by
            // `Config::cache_pages`.
            Prag::CacheSize => {
                self.conn.prag.cache_size = atoi(arg);
                Ok(AVec::new())
            }
            // v0.17: as the pin's `getTempStore`. A change discards
            // the TEMP database (its `invalidateTempStorage`), which
            // a transaction forbids.
            Prag::TempStore => {
                let ts = match arg.first() {
                    Some(c @ b'0'..=b'2') => c - b'0',
                    _ if eq_ci(arg, b"file") => 1,
                    _ if eq_ci(arg, b"memory") => 2,
                    _ => 0,
                };
                if ts != self.conn.prag.temp_store {
                    self.conn.discard_temp()?;
                    self.conn.prag.temp_store = ts;
                }
                Ok(AVec::new())
            }
            Prag::CellSizeCheck => {
                self.conn.prag.cell_size_check = boolean(arg);
                Ok(AVec::new())
            }
            Prag::QueryOnly => {
                self.conn.set_query_only(boolean(arg));
                Ok(AVec::new())
            }
            // v0.17: a non-negative whole number (the pin's
            // `sqlite3DecOrHexToI64` succeeding), its low 31 bits.
            Prag::AnalysisLimit => {
                if let Some(n) = dec_or_hex(arg).filter(|n| *n >= 0) {
                    self.conn.prag.analysis_limit = (n & 0x7fff_ffff) as i32;
                }
                self.conn.pragma_rows(&self.arena, &p)
            }
            // v0.17: FAST is 2, else the pin's boolean; unqualified it
            // sets every database's.
            Prag::SecureDelete => {
                let b = if eq_ci(arg, b"fast") {
                    2
                } else {
                    u8::from(boolean(arg))
                };
                self.conn.pager.secure_delete = b;
                if !p.main_only {
                    if let Some(t) = self.conn.temp.as_deref_mut() {
                        t.pager.secure_delete = b;
                    }
                    #[cfg(feature = "attach")]
                    for a in self.conn.attached.as_mut_slice().iter_mut() {
                        a.conn.pager.secure_delete = b;
                    }
                }
                self.conn.pragma_rows(&self.arena, &p)
            }
            // v0.17: a positive count, at least the file's size (the
            // pin's `OP_MaxPgcnt`); anything else queries.
            Prag::MaxPageCount => {
                let x = dec_or_hex(arg).map_or(0, |x| x.clamp(0, 0xffff_fffe));
                if x > 0 {
                    let last = if self.conn.pager.pristine() {
                        0
                    } else {
                        self.conn.pager.header().page_count
                    };
                    self.conn.pager.max_pages = (x as u32).max(last);
                }
                self.conn.pragma_rows(&self.arena, &p)
            }
            // v0.17: negative is the default (0), capped at the pin's
            // SQLITE_MAX_MMAP_SIZE.
            Prag::MmapSize => {
                self.conn.prag.mmap_size = atoi64(arg).clamp(0, 0x7fff_0000);
                self.conn.pragma_rows(&self.arena, &p)
            }
            // v0.17 (`journal_modes`): NORMAL or EXCLUSIVE, else a
            // query. Unqualified, the default mode and every attached
            // database's (not TEMP's, always EXCLUSIVE) change too.
            #[cfg(feature = "journal_modes")]
            Prag::LockingMode => {
                let want = if eq_ci(arg, b"exclusive") {
                    Some(true)
                } else if eq_ci(arg, b"normal") {
                    Some(false)
                } else {
                    None
                };
                let Some(x) = want else {
                    return self.conn.pragma_rows(&self.arena, &p_query(&p));
                };
                if self.conn.is_temp {
                    return Ok(row1(text(b"exclusive")));
                }
                if !p.main_only && !self.conn.is_attached() {
                    self.conn.prag.lock_exclusive = x;
                    #[cfg(feature = "attach")]
                    for a in self.conn.attached.as_mut_slice().iter_mut() {
                        a.conn.pager.locking_mode(Some(x)).await;
                    }
                }
                let now = self.conn.pager.locking_mode(Some(x)).await;
                Ok(row1(text(if now { b"exclusive" } else { b"normal" })))
            }
            Prag::BusyTimeout => {
                self.conn.prag.busy_timeout = atoi(arg).max(0);
                #[cfg(feature = "locking")]
                {
                    let ms = self.conn.prag.busy_timeout;
                    self.conn.set_busy_timeout(ms.unsigned_abs());
                }
                self.conn.pragma_rows(&self.arena, &p)
            }
            Prag::ForeignKeys => {
                // A no-op inside a transaction, as on the pin.
                if !self.conn.explicit_txn {
                    self.conn.prag.foreign_keys = boolean(arg);
                }
                Ok(AVec::new())
            }
            Prag::RecursiveTriggers => {
                self.conn.prag.recursive_triggers = boolean(arg);
                Ok(AVec::new())
            }
            #[cfg(feature = "vtab")]
            Prag::WritableSchema => {
                self.conn.prag.writable_schema = boolean(arg);
                // `RESET` reparses the schema (v0.17 review fix,
                // `fts5_delete`: the fts5 tables' state goes).
                #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
                if eq_ci(arg, b"reset") {
                    self.conn.fts5_schema_reset();
                }
                Ok(AVec::new())
            }
            #[cfg(feature = "foreign_keys")]
            Prag::DeferForeignKeys => {
                self.conn.fk.defer = boolean(arg);
                Ok(AVec::new())
            }
            Prag::IgnoreCheckConstraints => {
                self.conn.prag.ignore_checks = boolean(arg);
                Ok(AVec::new())
            }
            Prag::CaseSensitiveLike => {
                self.conn.env.case_like.set(boolean(arg));
                self.conn.prag.like_redefined = true;
                Ok(AVec::new())
            }
            _ => self.conn.pragma_rows(&self.arena, &p),
        }
    }

    /// `foreign_key_check [table]` (v0.16, `foreign_keys`): every
    /// child row whose parent key is missing — `table, rowid,
    /// parent, fkid` — table by table (the pin's hash order, see
    /// `hash_order`), rows in rowid order, keys in list order. Every
    /// key is resolved first: a mismatch fails the pragma.
    #[cfg(feature = "foreign_keys")]
    async fn fk_check(&mut self, p: &PragmaPlan) -> Result<Rows, S::Error> {
        let mut names: AVec<AVec<u8>> = AVec::new();
        {
            let ca = &self.conn.catalog_arena;
            match &p.arg {
                Some(a) => {
                    let t = self.conn.catalog.find(ca, a.as_slice()).ok_or_else(|| {
                        crate::error::says!(
                            self.conn.env.notes,
                            UnknownTable,
                            "no such table: {}",
                            crate::error::Nm(a.as_slice())
                        )
                    })?;
                    names.push(copy_vec(handle_bytes(ca, t.name)));
                }
                None => {
                    for o in self.conn.hash_order().iter() {
                        if let Obj::Table(t) = o {
                            names.push(copy_vec(handle_bytes(ca, t.name)));
                        }
                    }
                }
            }
        }
        let plan = self.conn.fk_check_plan(names.as_slice(), &self.arena)?;
        let found = super::fkey::fk_check_rows(&mut self.conn.pager, plan.as_slice()).await?;
        let mut rows = AVec::new();
        for (t, rowid, parent, id) in found.iter() {
            push_row(
                &mut rows,
                &[
                    text(t.as_slice()),
                    int(*rowid),
                    text(parent.as_slice()),
                    int(*id as i64),
                ],
            );
        }
        Ok(rows)
    }

    /// `integrity_check` / `quick_check` (see the module docs):
    /// the pin's result rows, limit and order.
    pub(super) async fn integrity(
        &mut self,
        p: &PragmaPlan,
        quick: bool,
    ) -> Result<Rows, S::Error> {
        // The limit: a number argument that is a 32-bit integer
        // (the pin reads the token without its sign), else 100; a
        // name argument — or a number outside 32 bits, sign
        // included (v0.16 fix) — checks one table.
        let mut mx: i64 = 100;
        let mut only: Option<AVec<u8>> = None;
        if let Some(a) = &p.arg {
            let s = a.as_slice();
            match get_int32(s.strip_prefix(b"-").unwrap_or(s)) {
                Some(n) if p.numeric => mx = if n <= 0 { 100 } else { i64::from(n) },
                _ => only = Some(a.clone()),
            }
        }
        let mut out = Out {
            rows: AVec::new(),
            budget: mx,
            stop: false,
        };
        // The tables (with their indexes) in hash order.
        let mut tables: AVec<CheckedTable> = AVec::new();
        // The virtual tables whose module has an xIntegrity.
        #[cfg(any(feature = "rtree", feature = "fts5"))]
        let mut vtabs: AVec<AVec<u8>> = AVec::new();
        {
            let ca = &self.conn.catalog_arena;
            for o in self.conn.hash_order().iter() {
                let (name, root): (&[u8], u32) = match o {
                    Obj::Table(t) => (handle_bytes(ca, t.name), t.root),
                    Obj::Schema => (b"sqlite_master", 1),
                    Obj::View(_) => continue,
                    #[cfg(any(feature = "rtree", feature = "fts5"))]
                    Obj::Vtab(v)
                        if v.tab
                            .as_ref()
                            .is_ok_and(|t| crate::vtab::Vtab::writable(&t.module))
                            && only
                                .as_ref()
                                .is_none_or(|o| eq_ci(o.as_slice(), handle_bytes(ca, v.name))) =>
                    {
                        vtabs.push(copy_vec(handle_bytes(ca, v.name)));
                        continue;
                    }
                    #[cfg(feature = "vtab")]
                    Obj::Vtab(_) => continue,
                };
                if let Some(o) = &only
                    && !(eq_ci(o.as_slice(), name)
                        || (root == 1 && crate::schema::Catalog::is_schema_name(o.as_slice())))
                {
                    continue;
                }
                let mut ixs = AVec::new();
                for ix in self.conn.table_indexes(name).iter() {
                    // A WITHOUT ROWID table's key is the table's own
                    // tree (v0.16), checked as the table.
                    #[cfg(feature = "without_rowid")]
                    if ix.clustered {
                        continue;
                    }
                    // The full check computes each row's key in
                    // every index; hipp cannot for an expression or
                    // partial index, so it refuses before reporting
                    // anything (v0.16 fix: it printed a false
                    // "wrong # of entries" or "ok", then failed).
                    if ix.opaque && (!quick || ix.coll_missing()) {
                        return Err(ix.unusable());
                    }
                    let partial = ix
                        .sql
                        .is_some_and(|h| sql_has_where::<S::Error>(handle_bytes(ca, h)));
                    ixs.push((copy_vec(handle_bytes(ca, ix.name)), ix.root, partial));
                }
                tables.push((copy_vec(name), root, ixs));
            }
        }
        let mut roots: AVec<u32> = AVec::new();
        for (_, r, ixs) in tables.iter() {
            roots.push(*r);
            for (_, ir, _) in ixs.iter() {
                roots.push(*ir);
            }
        }
        // 1. The B-tree check.
        let mut ck = Ck::new(&self.conn.pager, mx)?;
        let mut counts: AVec<u64> = AVec::new();
        match bt_check(
            &mut ck,
            &mut self.conn.pager,
            roots.as_slice(),
            only.is_some(),
            &mut counts,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => self.deferred = Some(e),
        }
        if !ck.msgs.is_empty() {
            let mut m: AVec<u8> = AVec::new();
            // v0.17 (`attach`): an attached database's own name.
            #[cfg(feature = "attach")]
            {
                m.extend_from_slice(b"*** in database ");
                m.extend_from_slice(self.conn.schema_label());
                m.extend_from_slice(b" ***\n");
            }
            #[cfg(not(feature = "attach"))]
            m.extend_from_slice(b"*** in database main ***\n");
            m.extend_from_slice(ck.msgs.as_slice());
            let mut r = AVec::new();
            r.push(OwnedValue::Text(m));
            out.rows.push(r);
        }
        out.budget -= ck.nerr as i64;
        out.stop = out.budget <= 0;
        if self.deferred.is_some() || out.stop {
            return Ok(out.finish(self.deferred.is_some()));
        }
        // 2. Index entry counts against the table's (a partial
        // index holds only some rows: the pin skips it here).
        let mut k = 0usize;
        for (_, _, ixs) in tables.iter() {
            let tc = counts.as_slice().get(k).copied();
            k += 1;
            for (iname, _, partial) in ixs.iter() {
                let ic = counts.as_slice().get(k).copied();
                k += 1;
                if tc != ic && !*partial && !out.stop {
                    let mut m = copy_vec(b"wrong # of entries in index ");
                    m.extend_from_slice(iname.as_slice());
                    out.emit(m);
                }
            }
        }
        // 3. Row checks.
        for (tname, root, _) in tables.iter() {
            if out.stop || *root == 1 {
                continue;
            }
            if let Err(e) = self.check_rows(tname.as_slice(), quick, &mut out).await {
                self.deferred = Some(e);
                break;
            }
        }
        // 4. The virtual tables' own checks.
        #[cfg(any(feature = "rtree", feature = "fts5"))]
        if self.deferred.is_none() {
            for n in vtabs.iter() {
                if out.stop {
                    break;
                }
                match self.vtab_check(n.as_slice()).await {
                    Ok(Some(m)) => {
                        out.emit(m);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.deferred = Some(e);
                        break;
                    }
                }
            }
        }
        Ok(out.finish(self.deferred.is_some()))
    }

    /// Virtual table `name`'s xIntegrity: what it finds wrong.
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    async fn vtab_check(&mut self, name: &[u8]) -> Result<Option<AVec<u8>>, S::Error> {
        let Some(vt) = self.conn.vtab_named(name) else {
            return Ok(None);
        };
        let tab = vt?.0;
        #[cfg(feature = "fts4")]
        if tab.fts3.is_some() {
            return self.ft3_check(name).await;
        }
        #[cfg(feature = "attach")]
        let mut full = copy_vec(self.conn.schema_label());
        #[cfg(not(feature = "attach"))]
        let mut full = copy_vec(b"main");
        full.push(b'.');
        full.extend_from_slice(name);
        #[cfg(feature = "fts5")]
        if let Some(cfg) = tab.fts.as_deref() {
            return Ok(if Box::pin(self.fts5_intact(name, cfg)).await? {
                None
            } else {
                let mut m = copy_vec(b"malformed inverted index for FTS5 table ");
                m.extend_from_slice(full.as_slice());
                Some(m)
            });
        }
        #[cfg(feature = "rtree")]
        if let Some(r) = Box::pin(self.rtree_report(name, &tab)).await? {
            let mut m = copy_vec(b"In RTree ");
            m.extend_from_slice(full.as_slice());
            m.extend_from_slice(b":\n");
            m.extend_from_slice(r.as_slice());
            return Ok(Some(m));
        }
        Ok(None)
    }

    /// Check one table's rows: NOT NULL, STRICT types, CHECK
    /// (unless ignored) and, for the full check, each row's index
    /// entries. The future keeps only the reads; what is checked is
    /// set up by [`Self::row_check_plan`] and each row is checked by
    /// [`Self::check_row`] (sync, ADR 0005 Stage 1).
    async fn check_rows(
        &mut self,
        tname: &[u8],
        quick: bool,
        out: &mut Out,
    ) -> Result<(), S::Error> {
        let Some(rc) = self.row_check_plan(tname, quick)? else {
            return Ok(());
        };
        if rc.trivial() {
            if walk_pages(&mut self.conn.pager, rc.root, rc.p2).await? {
                out.malformed();
            }
            return Ok(());
        }
        let mut cursor = ScanCursor::new(rc.root);
        let mut buf = AVec::new();
        // The pin's messages name a row by its scan ordinal.
        let mut nrow: i64 = 0;
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            if out.stop {
                return Ok(());
            }
            nrow += 1;
            let Some(rec) = self.check_row(&rc, tname, buf.as_slice(), rowid, out)? else {
                return Ok(());
            };
            #[cfg(feature = "indexes")]
            for (ix, iname) in rc.indexes.iter().zip(rc.inames.iter()) {
                // v0.16 (`expr_index`): an expression index's key is
                // computed; a row a partial index's WHERE rejects
                // has no entry to find.
                let Some(key) = ix_key::<S::Error>(
                    ix,
                    rec.as_slice(),
                    rowid,
                    rc.alias,
                    #[cfg(feature = "expr_index")]
                    &self.conn.env,
                )?
                else {
                    continue;
                };
                let unique = ix.unique && key_has_no_null(key.as_slice());
                let (found, dup) = btree::index_check_entry(
                    &mut self.conn.pager,
                    ix.root,
                    ix.desc.as_slice(),
                    key.as_slice(),
                    rowid,
                    unique,
                )
                .await?;
                if !index_finding(found, dup, nrow, iname.as_slice(), out) {
                    return Ok(());
                }
            }
            #[cfg(not(feature = "indexes"))]
            let _ = rec;
        }
        // A partial index is not counted: the pin reports neither
        // an extra nor a missing total for one, only each admitted
        // row's missing entry (v0.17 review fix: a "wrong # of
        // entries" tail here had no counterpart on the pin).
        let _ = nrow;
        Ok(())
    }

    /// The sync preamble of `check_rows`: the table's columns,
    /// rules and (for the full check) indexes; `None` when there is
    /// no such usable table.
    #[inline(never)]
    fn row_check_plan(&self, tname: &[u8], quick: bool) -> Result<Option<RowCheck>, S::Error> {
        let ca = &self.conn.catalog_arena;
        let Some(t) = self.conn.catalog.find(ca, tname) else {
            return Ok(None);
        };
        let Ok(t) = t.usable::<S::Error>() else {
            return Ok(None);
        };
        let root = t.root;
        let ncols = t.columns.len();
        let alias = t.rowid_alias;
        let mut defaults = AVec::new();
        let mut affs = AVec::new();
        let mut nn = AVec::new();
        let mut strict = AVec::new();
        let mut cols = AVec::new();
        for c in t.columns.iter() {
            defaults.push(read_default(ca, c));
            affs.push(c.affinity);
            nn.push(c.not_null);
            strict.push(if t.strict {
                crate::rules::StrictType::of(handle_bytes(ca, c.decl).trim_ascii())
                    .filter(|s| *s != crate::rules::StrictType::Any)
                    .map(|_| std_type(handle_bytes(ca, c.decl)))
            } else {
                None
            });
            // Each finding's tail, ` value in <table>.<column>`.
            let mut m = copy_vec(b" value in ");
            m.extend_from_slice(tname);
            m.push(b'.');
            m.extend_from_slice(handle_bytes(ca, c.name));
            cols.push(m);
        }
        let rules = self.conn.table_rules(&self.arena, t)?;
        // (The check codes every CHECK: v0.17 review fix.)
        if let Some(r) = rules.as_deref() {
            r.coded::<S::Error>(None)?;
        }
        // Plans and names both in the pin's `pIndex` order (newest
        // first: `write_index_plans` and `table_indexes` each reverse
        // the catalog's), zipped position by position below (v0.17
        // review fix: a second reverse here paired each plan with
        // another index's name).
        #[cfg(feature = "indexes")]
        let indexes = if quick {
            AVec::new()
        } else {
            self.conn.write_index_plans(
                &scratch().with_functions(&self.conn.env.notes),
                tname,
                #[cfg(feature = "functions")]
                None,
            )?
        };
        #[cfg(feature = "indexes")]
        let inames: AVec<AVec<u8>> = {
            let mut n = AVec::new();
            for ix in self.conn.table_indexes(tname).iter() {
                n.push(copy_vec(handle_bytes(ca, ix.name)));
            }
            n
        };
        // A WITHOUT ROWID table's key is its own tree (v0.16): no
        // entry to look for.
        #[cfg(feature = "without_rowid")]
        let (indexes, inames) = {
            let mut a = AVec::new();
            let mut b = AVec::new();
            for (ix, n) in indexes.iter().zip(inames.iter()) {
                if ix.root != root {
                    a.push(ix.clone());
                    b.push(n.clone());
                }
            }
            (a, b)
        };
        #[cfg(not(feature = "indexes"))]
        let _ = quick;
        let virt = rules.as_ref().and_then(|r| r.virt().map(copy_bools));
        // The pin reads each row's right-most stored column (not
        // the rowid alias, not a VIRTUAL one) first, which parses
        // and checks the record header up to it: `p2` is its index
        // in the record.
        let is_virt = |j: usize| {
            virt.as_ref()
                .is_some_and(|v| v.as_slice().get(j).copied().unwrap_or(false))
        };
        let p2 = (0..ncols)
            .rev()
            .find(|j| Some(*j) != alias && !is_virt(*j))
            .map(|m| (0..m).filter(|j| !is_virt(*j)).count());
        Ok(Some(RowCheck {
            root,
            ncols,
            alias,
            defaults,
            affs,
            nn,
            strict,
            cols,
            rules,
            #[cfg(feature = "indexes")]
            indexes,
            #[cfg(feature = "indexes")]
            inames,
            virt,
            p2,
        }))
    }

    /// Check one row (record `buf`) against NOT NULL, STRICT and
    /// CHECK; the decoded row for the index probes, or `None` once
    /// the check stops (a malformed header, or the error budget
    /// spent).
    #[inline(never)]
    fn check_row(
        &self,
        rc: &RowCheck,
        tname: &[u8],
        buf: &[u8],
        rowid: i64,
        out: &mut Out,
    ) -> Result<Option<AVec<OwnedValue>>, S::Error> {
        if rc
            .p2
            .is_some_and(|p| record_header_corrupt(buf, buf.len() as u64, p))
        {
            out.malformed();
            return Ok(None);
        }
        // A record whose header does not decode reads as one
        // with no fields (the pin's page check reports it).
        let mut rec = match crate::rules::decode_rec::<S::Error>(
            buf,
            rc.ncols,
            rc.defaults.as_slice(),
            rc.virt.as_ref().map(|v| v.as_slice()),
        ) {
            Ok(r) => r,
            Err(_) => {
                let mut r = AVec::new();
                for d in rc.defaults.iter() {
                    r.push(d.clone());
                }
                r
            }
        };
        if let Some(g) = rc.rules.as_ref().and_then(|r| r.gcols.as_ref()) {
            g.fill::<S::Error>(rec.as_mut_slice(), rowid, true)?;
        }
        let rd = crate::rules::eval_row(rc.alias, rc.affs.as_slice(), rec.as_slice(), rowid);
        for (i, v) in rd.vals.iter().enumerate() {
            let col = rc.cols.as_slice().get(i).map_or(&[][..], |c| c.as_slice());
            if matches!(v, OwnedValue::Null)
                && rc.nn.as_slice().get(i) == Some(&true)
                && !out.emit(col_finding(b"", b"NULL", col))
            {
                return Ok(None);
            }
            if Some(i) == rc.alias {
                continue;
            }
            // A STRICT column's type; any other column's stored type
            // against its affinity (the pin's checks 4 and 5: no
            // number in a TEXT column, no text a NUMERIC conversion
            // takes in a numeric one; v0.17 review fix, hipp said
            // "ok"). A STRICT table's ANY column has no affinity.
            let bad = if let Some(Some(ty)) = rc.strict.as_slice().get(i) {
                match crate::rules::StrictType::of(ty) {
                    Some(st) if !st.admits(v) => Some((&b"non-"[..], *ty)),
                    _ => None,
                }
            } else {
                let aff = rc.affs.as_slice().get(i).copied();
                aff_mismatch(aff.unwrap_or(Affinity::Blob), v).map(|k| (&b""[..], k))
            };
            if let Some((pre, kind)) = bad
                && !out.emit(col_finding(pre, kind, col))
            {
                return Ok(None);
            }
        }
        if let Some(r) = &rc.rules {
            let ctx = crate::query::Ctx::of(&rd).with(&self.conn.env);
            let mut failed = false;
            for c in r.checks.iter() {
                if crate::query::truthy(&crate::query::eval::<S::Error>(c, &ctx)?) == Some(false) {
                    failed = true;
                }
            }
            if failed {
                let mut s = copy_vec(b"CHECK constraint failed in ");
                s.extend_from_slice(tname);
                if !out.emit(s) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(rec))
    }
}

/// What `check_rows` checks in one table, read from the catalog
/// before any page is (sync, ADR 0005 Stage 1).
struct RowCheck {
    root: u32,
    ncols: usize,
    alias: Option<usize>,
    defaults: AVec<OwnedValue>,
    affs: AVec<Affinity>,
    nn: AVec<bool>,
    strict: AVec<Option<&'static [u8]>>,
    /// Each column's finding tail, ` value in <table>.<column>`.
    cols: AVec<AVec<u8>>,
    rules: Option<Box<crate::rules::TableRules>>,
    #[cfg(feature = "indexes")]
    indexes: AVec<IndexPlan>,
    #[cfg(feature = "indexes")]
    inames: AVec<AVec<u8>>,
    virt: Option<AVec<bool>>,
    /// The record index of the right-most stored column.
    p2: Option<usize>,
}

impl RowCheck {
    /// Nothing to check row by row: the pin then reads only each
    /// record's header, so hipp reads only the cells' local bytes
    /// (a damaged overflow chain is the page check's finding alone).
    /// Otherwise hipp reads whole rows, overflow chains included,
    /// where the pin's NOT NULL, STRICT and affinity checks read
    /// only the header (a known gap: a damaged chain there fails
    /// hipp's check after the page check's findings).
    fn trivial(&self) -> bool {
        #[cfg(feature = "indexes")]
        let no_index = self.indexes.is_empty();
        #[cfg(not(feature = "indexes"))]
        let no_index = true;
        // A typed column is checked against its affinity (v0.17).
        no_index
            && !self.nn.iter().any(|b| *b)
            && self.affs.iter().all(|a| *a == Affinity::Blob)
            && self.strict.iter().all(|s| s.is_none())
            && self.rules.as_ref().is_none_or(|r| r.checks.is_empty())
    }
}

/// A non-STRICT column's stored value against its affinity: the
/// pin's `NUMERIC` (a number in a TEXT column) or `TEXT` (text a
/// NUMERIC conversion takes, in a numeric column) finding.
#[inline(never)]
fn aff_mismatch(aff: Affinity, v: &OwnedValue) -> Option<&'static [u8]> {
    match (aff, v) {
        (Affinity::Text, OwnedValue::Integer(_) | OwnedValue::Real(_)) => Some(b"NUMERIC"),
        (Affinity::Text | Affinity::Blob, _) => None,
        (_, OwnedValue::Text(t)) => {
            crate::record::text_to_number(t.as_slice()).map(|_| &b"TEXT"[..])
        }
        _ => None,
    }
}

/// A column finding: `<pre><kind>` and the column's `tail`
/// (` value in <table>.<column>`).
fn col_finding(pre: &[u8], kind: &[u8], tail: &[u8]) -> AVec<u8> {
    let mut s = copy_vec(pre);
    s.extend_from_slice(kind);
    s.extend_from_slice(tail);
    s
}

/// Report one index probe's finding; false once the error budget
/// is spent.
#[cfg(feature = "indexes")]
#[inline(never)]
fn index_finding(found: bool, dup: bool, nrow: i64, iname: &[u8], out: &mut Out) -> bool {
    if !found {
        let mut s = copy_vec(b"row ");
        dec(nrow, &mut s);
        s.extend_from_slice(b" missing from index ");
        s.extend_from_slice(iname);
        out.emit(s)
    } else if dup {
        let mut s = copy_vec(b"non-unique entry in index ");
        s.extend_from_slice(iname);
        out.emit(s)
    } else {
        true
    }
}

/// Visit a table tree's pages without reading its cells' overflow
/// chains (the pin's header-only pass over a table with nothing to
/// check per row): a page that is not a B-tree page, or a child
/// outside the file, is the corruption error the pin's scan meets.
/// True when a leaf cell's record header fails the pin's check for
/// record column `p2` (`record_header_corrupt`, on the local bytes;
/// a header that runs into an overflow page is not checked).
async fn walk_pages<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    p2: Option<usize>,
) -> Result<bool, S::Error> {
    let mut stack: AVec<u32> = AVec::new();
    stack.push(root);
    let mut budget = pager.page_count();
    let usable = pager.usable() as usize;
    // Leaves are visited in reverse order here; the pin reports the
    // first bad row in scan order — but the message is the same
    // whichever row it is, and the check stops at it.
    while let Some(page) = stack.pop() {
        if budget == 0 {
            return Err(Error::CorruptPage { page });
        }
        budget -= 1;
        let d = page_copy(pager, page).await?;
        let h = btree::head::<S::Error>(d.as_slice(), page)?;
        if h.is_leaf() {
            let Some(p2) = p2 else { continue };
            let d = d.as_slice();
            for i in 0..usize::from(h.ncell) {
                let at = h.cell_ptrs_off() + 2 * i;
                let Some(pc) = d.get(at..at + 2).map(|_| usize::from(be_u16(d, at))) else {
                    continue;
                };
                let Some(cell) = d.get(pc..) else { continue };
                let Ok((plen, n1)) = decode_varint::<()>(cell) else {
                    continue;
                };
                let Some(Ok((_, n2))) = cell.get(n1..).map(decode_varint::<()>) else {
                    continue;
                };
                let local =
                    usize::try_from(plen).map_or(usable, |p| btree::table_leaf_local(usable, p));
                let Some(body) = cell.get(n1 + n2..) else {
                    continue;
                };
                let body = body.get(..local).unwrap_or(body);
                if record_header_corrupt(body, plen, p2) {
                    return Ok(true);
                }
            }
            continue;
        }
        for i in 0..usize::from(h.ncell) {
            let at = h.cell_ptrs_off() + 2 * i;
            let pc = d
                .as_slice()
                .get(at..at + 2)
                .map(|_| usize::from(be_u16(d.as_slice(), at)))
                .ok_or(Error::CorruptPage { page })?;
            let child = d
                .as_slice()
                .get(pc..pc + 4)
                .map(|_| be_u32(d.as_slice(), pc))
                .ok_or(Error::CorruptPage { page })?;
            stack.push(child);
        }
        stack.push(h.rightmost);
    }
    Ok(false)
}

/// The pin's `OP_Column` record-header test (v0.16 fix): reading
/// record column `p2` of a table row whose record bytes start
/// `rec` (all of them, or the cell's local part) and whose payload
/// is `payload` bytes. The integrity check reads each row's
/// right-most stored column, and the pin answers a failure with the
/// result row "database disk image is malformed" and stops. A
/// header size of 0 is accepted (all columns NULL), as on the pin;
/// a header whose bytes are not all at hand passes.
fn record_header_corrupt(rec: &[u8], payload: u64, p2: usize) -> bool {
    let Some((hdr, mut z)) = varint32(rec) else {
        return false;
    };
    if hdr > 98_307 || u64::from(hdr) > payload {
        return true;
    }
    let end = hdr as usize;
    let mut off = u64::from(hdr);
    let mut i = 0usize;
    loop {
        let Some((t, n)) = rec.get(z..).and_then(varint32) else {
            return false;
        };
        z += n;
        off = off.saturating_add(u64::from(serial_len(t)));
        i += 1;
        if i > p2 || z >= end {
            break;
        }
    }
    let bad = (z >= end && (z > end || off != payload)) || off > payload;
    bad && hdr != 0
}

/// The pin's `getVarint32`: a varint, saturated to 32 bits.
fn varint32(b: &[u8]) -> Option<(u32, usize)> {
    match b.first() {
        Some(c) if *c < 0x80 => Some((u32::from(*c), 1)),
        Some(_) => decode_varint::<()>(b)
            .ok()
            .map(|(v, n)| (u32::try_from(v).unwrap_or(u32::MAX), n)),
        None => None,
    }
}

/// A serial type's content length (`sqlite3VdbeSerialTypeLen`).
fn serial_len(t: u32) -> u32 {
    match t {
        0..=4 => t,
        5 => 6,
        6 | 7 => 8,
        8..=11 => 0,
        _ => (t - 12) / 2,
    }
}

fn copy_bools(b: &[bool]) -> AVec<bool> {
    let mut v = AVec::new();
    v.extend_from_slice(b);
    v
}

/// The integrity check's result rows under the pin's error
/// budget: the limit counts every message (each page-check
/// message, each row message); the check stops when it is spent.
struct Out {
    rows: Rows,
    budget: i64,
    stop: bool,
}

impl Out {
    /// Emit one message row; false when the check must stop.
    fn emit(&mut self, m: AVec<u8>) -> bool {
        if self.stop {
            return false;
        }
        let mut r = AVec::new();
        r.push(OwnedValue::Text(m));
        self.rows.push(r);
        self.budget -= 1;
        self.stop = self.budget <= 0;
        !self.stop
    }

    /// The pin's answer to a record it cannot read: one more row,
    /// "database disk image is malformed", and the check stops.
    fn malformed(&mut self) {
        if !self.stop {
            let mut r = AVec::new();
            r.push(text(b"database disk image is malformed"));
            self.rows.push(r);
        }
        self.stop = true;
    }

    /// The result rows: `ok` when nothing was reported, unless
    /// the check stops on an error (`deferred`), which follows the
    /// rows reported so far — none, then, as on the pin.
    fn finish(mut self, deferred: bool) -> Rows {
        if self.rows.is_empty() && !deferred {
            self.rows = row1(text(b"ok"));
        }
        self.rows
    }
}

// ----------------------------------------------------------------
// The B-tree page check (the pin's `sqlite3BtreeIntegrityCheck`
// shapes: "Tree R page P cell C: ...", "Page N: never used",
// "Freelist: size is X but should be Y", ...).
// ----------------------------------------------------------------

#[derive(Clone, Copy)]
enum Pfx {
    None,
    Freelist,
    Page {
        root: u32,
        page: u32,
    },
    Cell {
        root: u32,
        page: u32,
        cell: u32,
    },
    /// "Tree R page P right child: " (an auto-vacuum file's
    /// right-child pointer-map check, and that child's own check).
    Right {
        root: u32,
        page: u32,
    },
}

struct Ck {
    /// One bit per page: referenced so far.
    seen: AVec<u8>,
    npage: u32,
    usable: usize,
    page_size: usize,
    mx: i64,
    nerr: usize,
    msgs: AVec<u8>,
    /// The file is auto-vacuum (header offset 52 nonzero): its
    /// pointer map is checked (v0.16 fix).
    autovac: bool,
}

impl Ck {
    fn new<S: Storage>(pager: &Pager<S>, mx: i64) -> Result<Ck, S::Error> {
        let npage = pager.page_count();
        let bytes = npage as usize / 8 + 1;
        let mut seen = AVec::new();
        // A header can claim far more pages than memory holds:
        // fail cleanly instead of aborting on allocation.
        seen.try_reserve(bytes)?;
        for _ in 0..bytes {
            seen.push(0);
        }
        let mut ck = Ck {
            seen,
            npage,
            usable: pager.usable() as usize,
            page_size: pager.page_size() as usize,
            mx,
            nerr: 0,
            msgs: AVec::new(),
            autovac: pager.header().auto_vacuum != 0,
        };
        // The lock-byte page is never part of the database.
        let pending = 1_073_741_824 / pager.page_size() + 1;
        if pending <= npage {
            ck.mark(pending);
        }
        Ok(ck)
    }

    fn is_seen(&self, page: u32) -> bool {
        self.seen
            .as_slice()
            .get(page as usize / 8)
            .is_some_and(|b| b & (1 << (page % 8)) != 0)
    }

    fn mark(&mut self, page: u32) {
        if let Some(b) = self.seen.as_mut_slice().get_mut(page as usize / 8) {
            *b |= 1 << (page % 8);
        }
    }

    fn msg(&mut self, pfx: Pfx, body: &[u8]) {
        if self.mx <= 0 {
            return;
        }
        self.mx -= 1;
        self.nerr += 1;
        if !self.msgs.is_empty() {
            self.msgs.push(b'\n');
        }
        let m = &mut self.msgs;
        match pfx {
            Pfx::None => {}
            Pfx::Freelist => m.extend_from_slice(b"Freelist: "),
            Pfx::Page { root, page } => {
                m.extend_from_slice(b"Tree ");
                dec(i64::from(root), m);
                m.extend_from_slice(b" page ");
                dec(i64::from(page), m);
                m.extend_from_slice(b": ");
            }
            Pfx::Right { root, page } => {
                m.extend_from_slice(b"Tree ");
                dec(i64::from(root), m);
                m.extend_from_slice(b" page ");
                dec(i64::from(page), m);
                m.extend_from_slice(b" right child: ");
            }
            Pfx::Cell { root, page, cell } => {
                m.extend_from_slice(b"Tree ");
                dec(i64::from(root), m);
                m.extend_from_slice(b" page ");
                dec(i64::from(page), m);
                m.extend_from_slice(b" cell ");
                dec(i64::from(cell), m);
                m.extend_from_slice(b": ");
            }
        }
        m.extend_from_slice(body);
    }

    fn msg_n(&mut self, pfx: Pfx, a: &[u8], n: i64, b: &[u8]) {
        let mut s = copy_vec(a);
        dec(n, &mut s);
        s.extend_from_slice(b);
        self.msg(pfx, s.as_slice());
    }

    /// The pin's `checkRef`: true when `page` may not be walked.
    fn check_ref(&mut self, page: u32, pfx: Pfx) -> bool {
        if page == 0 || page > self.npage {
            self.msg_n(pfx, b"invalid page number ", i64::from(page), b"");
            return true;
        }
        if self.is_seen(page) {
            self.msg_n(pfx, b"2nd reference to page ", i64::from(page), b"");
            return true;
        }
        self.mark(page);
        false
    }
}

async fn page_copy<S: Storage>(pager: &mut Pager<S>, page: u32) -> Result<AVec<u8>, S::Error> {
    let idx = pager.load(page).await?;
    Ok(copy_vec(pager.frame_data(idx)))
}

/// The pin's `ptrmapPageno`: the pointer-map page holding `page`'s
/// entry (0 below page 2; the lock-byte page is skipped).
fn ptrmap_page(ck: &Ck, page: u32) -> u32 {
    if page < 2 {
        return 0;
    }
    let per = (ck.usable / 5 + 1) as u32;
    let p = ((page - 2) / per) * per + 2;
    let pending = 1_073_741_824 / (ck.page_size as u32).max(1) + 1;
    if p == pending { p + 1 } else { p }
}

/// The pin's `checkPtrmap` (v0.16 fix: auto-vacuum pointer maps
/// were not checked): `child`'s entry must read `(kind, parent)`.
async fn check_ptrmap<S: Storage>(
    ck: &mut Ck,
    pager: &mut Pager<S>,
    child: u32,
    kind: u8,
    parent: u32,
    pfx: Pfx,
) -> Result<(), S::Error> {
    let pm = ptrmap_page(ck, child);
    let off = (child as usize).checked_sub(pm as usize + 1).map(|k| 5 * k);
    let got = match off {
        Some(off) if pm != 0 && pm <= ck.npage => {
            let d = page_copy(pager, pm).await?;
            d.as_slice()
                .get(off..off + 5)
                .map(|e| (e[0], be_u32(e, 1)))
                .filter(|(t, _)| (1..=5).contains(t))
        }
        _ => None,
    };
    match got {
        None => ck.msg_n(pfx, b"Failed to read ptrmap key=", i64::from(child), b""),
        Some((t, p)) if t != kind || p != parent => {
            let mut s = copy_vec(b"Bad ptr map entry key=");
            dec(i64::from(child), &mut s);
            s.extend_from_slice(b" expected=(");
            dec(i64::from(kind), &mut s);
            s.push(b',');
            dec(i64::from(parent), &mut s);
            s.extend_from_slice(b") got=(");
            dec(i64::from(t), &mut s);
            s.push(b',');
            dec(i64::from(p), &mut s);
            s.push(b')');
            ck.msg(pfx, s.as_slice());
        }
        Some(_) => {}
    }
    Ok(())
}

/// The pin's pointer-map entry kinds.
const PTRMAP_ROOTPAGE: u8 = 1;
const PTRMAP_FREEPAGE: u8 = 2;
const PTRMAP_OVERFLOW1: u8 = 3;
const PTRMAP_OVERFLOW2: u8 = 4;
const PTRMAP_BTREE: u8 = 5;

/// The pin's `checkList`: a freelist trunk chain or an overflow
/// chain of `expected` pages from `first`.
async fn check_list<S: Storage>(
    ck: &mut Ck,
    pager: &mut Pager<S>,
    free: bool,
    first: u32,
    expected: u32,
    pfx: Pfx,
) -> Result<(), S::Error> {
    let mut n = expected;
    let start = ck.nerr;
    let mut page = first;
    while page != 0 && ck.mx > 0 {
        if ck.check_ref(page, pfx) {
            break;
        }
        n = n.wrapping_sub(1);
        let d = page_copy(pager, page).await?;
        if free {
            let leaves = d
                .as_slice()
                .get(4..8)
                .map_or(0, |_| be_u32(d.as_slice(), 4));
            if ck.autovac {
                check_ptrmap(ck, pager, page, PTRMAP_FREEPAGE, 0, pfx).await?;
            }
            if leaves as usize > ck.usable / 4 - 2 {
                ck.msg_n(
                    pfx,
                    b"freelist leaf count too big on page ",
                    i64::from(page),
                    b"",
                );
                n = n.wrapping_sub(1);
            } else {
                for i in 0..leaves as usize {
                    let off = 8 + i * 4;
                    if off + 4 <= d.len() {
                        let leaf = be_u32(d.as_slice(), off);
                        if ck.autovac {
                            check_ptrmap(ck, pager, leaf, PTRMAP_FREEPAGE, 0, pfx).await?;
                        }
                        ck.check_ref(leaf, pfx);
                    }
                }
                n = n.wrapping_sub(leaves);
            }
        } else if ck.autovac && n > 0 {
            // The next overflow page names this one as its parent.
            let next = d.as_slice().get(..4).map_or(0, |_| be_u32(d.as_slice(), 0));
            check_ptrmap(ck, pager, next, PTRMAP_OVERFLOW2, page, pfx).await?;
        }
        page = if d.len() >= 4 {
            be_u32(d.as_slice(), 0)
        } else {
            0
        };
    }
    if n != 0 && ck.nerr == start {
        let mut s: AVec<u8> = AVec::new();
        s.extend_from_slice(if free {
            b"size is "
        } else {
            b"overflow list length is "
        });
        dec(i64::from(expected.wrapping_sub(n)), &mut s);
        s.extend_from_slice(b" but should be ");
        dec(i64::from(expected), &mut s);
        ck.msg(pfx, s.as_slice());
    }
    Ok(())
}

/// One parsed cell: its on-page size, rowid (table pages),
/// payload / local sizes, left child (interior pages).
struct CellInfo {
    size: usize,
    /// Where the local payload starts, from the cell's start.
    body: usize,
    key: i64,
    payload: u64,
    local: usize,
    child: u32,
}

fn parse_cell(d: &[u8], pc: usize, kind: u8, usable: usize) -> Option<CellInfo> {
    let cell = d.get(pc..)?;
    let mut off = 0usize;
    let mut child = 0;
    if kind == btree::KIND_INTERIOR_TABLE || kind == btree::KIND_INTERIOR_INDEX {
        child = be_u32(cell.get(..4)?, 0);
        off = 4;
    }
    if kind == btree::KIND_INTERIOR_TABLE {
        let (k, n) = decode_varint::<()>(cell.get(off..)?).ok()?;
        return Some(CellInfo {
            size: off + n,
            body: off + n,
            key: k as i64,
            payload: 0,
            local: 0,
            child,
        });
    }
    let (plen, n1) = decode_varint::<()>(cell.get(off..)?).ok()?;
    off += n1;
    let mut key = 0i64;
    let local_max;
    if kind == btree::KIND_LEAF_TABLE {
        let (k, n2) = decode_varint::<()>(cell.get(off..)?).ok()?;
        key = k as i64;
        off += n2;
        local_max = usable - 35;
    } else {
        local_max = (usable - 12) * 64 / 255 - 23;
    }
    let min = (usable - 12) * 32 / 255 - 23;
    let p = usize::try_from(plen).unwrap_or(usize::MAX);
    let local = if p <= local_max {
        p
    } else {
        let surplus = min + (p - min) % (usable - 4);
        if surplus <= local_max { surplus } else { min }
    };
    let mut size = off.checked_add(local)?;
    if (local as u64) < plen {
        size += 4;
    }
    Some(CellInfo {
        size: size.max(4),
        body: off,
        key,
        payload: plen,
        local,
        child,
    })
}

type TreeFuture<'a, E> = core::pin::Pin<
    Box<dyn core::future::Future<Output = core::result::Result<(i64, i64, u64), Error<E>>> + 'a>,
>;

/// The pin's `checkTreePage`: returns (depth + 1, the page's
/// minimum rowid, the entries below it — leaf cells of a table
/// tree, every cell of an index tree).
#[allow(clippy::too_many_arguments)]
fn check_tree<'a, S: Storage>(
    ck: &'a mut Ck,
    pager: &'a mut Pager<S>,
    root: u32,
    page: u32,
    v2: u32,
    parent: Pfx,
    max_key: i64,
) -> TreeFuture<'a, S::Error> {
    Box::pin(async move {
        if page == 0 {
            return Ok((0, max_key, 0));
        }
        if ck.check_ref(page, parent) {
            return Ok((0, max_key, 0));
        }
        let d = page_copy(pager, page).await?;
        let d = d.as_slice();
        let hdr = if page == 1 { 100 } else { 0 };
        let usable = ck.usable;
        let kind = d.get(hdr).copied().unwrap_or(0);
        let ncell = d
            .get(hdr + 3..hdr + 5)
            .map_or(0, |_| usize::from(be_u16(d, hdr + 3)));
        let valid = matches!(
            kind,
            btree::KIND_INTERIOR_INDEX
                | btree::KIND_INTERIOR_TABLE
                | btree::KIND_LEAF_INDEX
                | btree::KIND_LEAF_TABLE
        );
        let ppfx = Pfx::Page { root, page };
        if !valid || ncell > (ck.page_size - 8) / 6 || d.len() < hdr + 12 {
            ck.msg(ppfx, b"btreeInitPage() returns error code 11");
            return Ok((0, max_key, 0));
        }
        let leaf = kind == btree::KIND_LEAF_TABLE || kind == btree::KIND_LEAF_INDEX;
        let int_key = kind == btree::KIND_LEAF_TABLE || kind == btree::KIND_INTERIOR_TABLE;
        let cell_start = hdr + if leaf { 8 } else { 12 };
        let cs = usize::from(be_u16(d, hdr + 5));
        let content = if cs == 0 { 65536 } else { cs };
        let frag = usize::from(d.get(hdr + 7).copied().unwrap_or(0));
        // The pin's `btreeComputeFreeSpace`.
        {
            let first = cell_start + 2 * ncell;
            let last = usable - 4;
            let mut nfree = frag + content;
            let mut pc = usize::from(be_u16(d, hdr + 1));
            let mut bad = false;
            if pc > 0 {
                if pc < content {
                    bad = true;
                } else {
                    let mut next = 0;
                    let mut size = 0;
                    loop {
                        if pc > last || pc + 4 > d.len() {
                            bad = true;
                            break;
                        }
                        next = usize::from(be_u16(d, pc));
                        size = usize::from(be_u16(d, pc + 2));
                        nfree += size;
                        if next <= pc + size + 3 {
                            break;
                        }
                        pc = next;
                    }
                    if !bad && (next > 0 || pc + size > usable) {
                        bad = true;
                    }
                }
            }
            if bad || nfree > usable || nfree < first {
                ck.msg(ppfx, b"free space corruption");
                return Ok((0, max_key, 0));
            }
        }
        let mut max_key = max_key;
        let mut key_eq = true;
        let mut depth: i64 = -1;
        let mut count: u64 = 0;
        let mut cover = true;
        let mut heap: AVec<(usize, usize)> = AVec::new();
        // Entries: every cell of a leaf, and of an index's
        // interior pages (the pin counts by page, so a damaged
        // cell still counts).
        if leaf || !int_key {
            count += ncell as u64;
        }
        if !leaf {
            let right = be_u32(d, hdr + 8);
            let mut rpfx = Pfx::Cell {
                root,
                page,
                cell: v2,
            };
            if ck.autovac {
                rpfx = Pfx::Right { root, page };
                check_ptrmap(ck, pager, right, PTRMAP_BTREE, page, rpfx).await?;
            }
            let (dp, mk, c) = check_tree(ck, pager, root, right, v2, rpfx, max_key).await?;
            depth = dp;
            max_key = mk;
            count += c;
            key_eq = false;
        }
        // In an auto-vacuum file the pin's prefix stays at the
        // right child's for the rest of an interior page.
        let right_pfx = ck.autovac && !leaf;
        let mut i = ncell;
        while i > 0 && ck.mx > 0 {
            i -= 1;
            let cpfx = if right_pfx {
                Pfx::Right { root, page }
            } else {
                Pfx::Cell {
                    root,
                    page,
                    cell: i as u32,
                }
            };
            let at = cell_start + 2 * i;
            let pc = if at + 2 <= d.len() {
                usize::from(be_u16(d, at))
            } else {
                0
            };
            if pc < content || pc > usable - 4 {
                let mut s = copy_vec(b"Offset ");
                dec(pc as i64, &mut s);
                s.extend_from_slice(b" out of range ");
                dec(content as i64, &mut s);
                s.extend_from_slice(b"..");
                dec((usable - 4) as i64, &mut s);
                ck.msg(cpfx, s.as_slice());
                cover = false;
                continue;
            }
            let info = match parse_cell(d, pc, kind, usable) {
                Some(x) if pc + x.size <= usable => x,
                _ => {
                    ck.msg(cpfx, b"Extends off end of page");
                    cover = false;
                    continue;
                }
            };
            // A table row's record header size must cover at least
            // its own byte (the pin flags a first byte of 0 or 1,
            // nothing larger: an oversized header is the row
            // check's "malformed" — v0.16 fix).
            if kind == btree::KIND_LEAF_TABLE && info.payload > 0 {
                let rec = pc + info.body;
                // (The pin tests the record's first byte: a two-byte
                // varint 0x80 0x00 passes.)
                if d.get(rec).is_none_or(|h| *h < 2) {
                    ck.msg(cpfx, b"Bad cell header size");
                    cover = false;
                    continue;
                }
            }
            if int_key {
                if if key_eq {
                    info.key > max_key
                } else {
                    info.key >= max_key
                } {
                    let mut s = copy_vec(b"Rowid ");
                    dec(info.key, &mut s);
                    s.extend_from_slice(b" out of order");
                    ck.msg(cpfx, s.as_slice());
                }
                max_key = info.key;
                key_eq = false;
            }
            if info.payload > info.local as u64 {
                let extra = info.payload - info.local as u64;
                let npage = (extra + usable as u64 - 5) / (usable as u64 - 4);
                let ovfl = d
                    .get(pc + info.size - 4..pc + info.size)
                    .map_or(0, |_| be_u32(d, pc + info.size - 4));
                if ck.autovac {
                    check_ptrmap(ck, pager, ovfl, PTRMAP_OVERFLOW1, page, cpfx).await?;
                }
                check_list(ck, pager, false, ovfl, npage as u32, cpfx).await?;
            }
            if !leaf {
                if ck.autovac {
                    check_ptrmap(ck, pager, info.child, PTRMAP_BTREE, page, cpfx).await?;
                }
                let (d2, mk, c) =
                    check_tree(ck, pager, root, info.child, i as u32, cpfx, max_key).await?;
                max_key = mk;
                count += c;
                key_eq = false;
                if d2 != depth {
                    ck.msg(cpfx, b"Child page depth differs");
                    depth = d2;
                }
            } else {
                heap.push((pc, pc + info.size - 1));
            }
        }
        if cover && ck.mx > 0 {
            if !leaf {
                heap.clear();
                for j in (0..ncell).rev() {
                    let pc = usize::from(be_u16(d, cell_start + 2 * j));
                    if let Some(x) = parse_cell(d, pc, kind, usable) {
                        heap.push((pc, pc + x.size - 1));
                    }
                }
            }
            let mut fb = usize::from(be_u16(d, hdr + 1));
            while fb > 0 && fb + 4 <= d.len() {
                let size = usize::from(be_u16(d, fb + 2));
                heap.push((fb, (fb + size).saturating_sub(1)));
                let j = usize::from(be_u16(d, fb));
                if j <= fb {
                    break;
                }
                fb = j;
            }
            crate::arena::sort_by(heap.as_mut_slice(), &mut |x, y| x.cmp(y));
            let mut nfrag: i64 = 0;
            let mut prev_end = content as i64 - 1;
            // The pin pulls the heap in order and stops at an
            // overlap; the fragmentation test still runs when that
            // overlap was the last entry (v0.16 fix: it was skipped).
            let mut emptied = true;
            let n = heap.len();
            for (k, (a, b)) in heap.iter().enumerate() {
                if prev_end >= *a as i64 {
                    let mut s = copy_vec(b"Multiple uses for byte ");
                    dec(*a as i64, &mut s);
                    s.extend_from_slice(b" of page ");
                    dec(i64::from(page), &mut s);
                    ck.msg(Pfx::None, s.as_slice());
                    emptied = k + 1 == n;
                    break;
                }
                nfrag += *a as i64 - prev_end - 1;
                prev_end = *b as i64;
            }
            nfrag += usable as i64 - prev_end - 1;
            if emptied && nfrag != frag as i64 {
                let mut s = copy_vec(b"Fragmentation of ");
                dec(nfrag, &mut s);
                s.extend_from_slice(b" bytes reported as ");
                dec(frag as i64, &mut s);
                s.extend_from_slice(b" on page ");
                dec(i64::from(page), &mut s);
                ck.msg(Pfx::None, s.as_slice());
            }
        }
        Ok((depth + 1, max_key, count))
    })
}

/// The whole B-tree check: the freelist, each root's tree (its
/// entry count into `counts`), then pages nothing referenced.
/// `partial` (one table) skips the freelist and the unused pages.
async fn bt_check<S: Storage>(
    ck: &mut Ck,
    pager: &mut Pager<S>,
    roots: &[u32],
    partial: bool,
    counts: &mut AVec<u64>,
) -> Result<(), S::Error> {
    #[cfg(feature = "autovacuum")]
    if ck.autovac {
        crate::autovac::refresh_map(pager).await?;
    }
    if !partial {
        let (trunk, n) = (pager.header().freelist_trunk, pager.header().freelist_count);
        check_list(ck, pager, true, trunk, n, Pfx::Freelist).await?;
        // The header's auto-vacuum fields (v0.16 fix: unchecked).
        let p1 = page_copy(pager, 1).await?;
        let field = |o: usize| {
            p1.as_slice()
                .get(o..o + 4)
                .map_or(0, |_| be_u32(p1.as_slice(), o))
        };
        if ck.autovac {
            let mx = roots.iter().copied().max().unwrap_or(0);
            let hdr = field(52);
            if mx != hdr {
                let mut s = copy_vec(b"max rootpage (");
                dec(i64::from(mx), &mut s);
                s.extend_from_slice(b") disagrees with header (");
                dec(i64::from(hdr), &mut s);
                s.push(b')');
                ck.msg(Pfx::None, s.as_slice());
            }
        } else if field(64) != 0 {
            ck.msg(
                Pfx::None,
                b"incremental_vacuum enabled with a max rootpage of zero",
            );
        }
    }
    for r in roots {
        if ck.mx <= 0 {
            counts.push(0);
            continue;
        }
        if ck.autovac && *r > 1 && !partial {
            check_ptrmap(ck, pager, *r, PTRMAP_ROOTPAGE, 0, Pfx::None).await?;
        }
        let (_, _, c) = check_tree(ck, pager, *r, *r, 0, Pfx::None, i64::MAX).await?;
        counts.push(c);
    }
    if !partial {
        for i in 1..=ck.npage {
            if ck.mx <= 0 {
                break;
            }
            let ptrmap = ck.autovac && ptrmap_page(ck, i) == i;
            if !ck.is_seen(i) && !ptrmap {
                ck.msg_n(Pfx::None, b"Page ", i64::from(i), b": never used");
            }
            if ck.is_seen(i) && ptrmap {
                ck.msg_n(
                    Pfx::None,
                    b"Page ",
                    i64::from(i),
                    b": pointer map referenced",
                );
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------
// WAL mode (v0.16, `wal`).
// ----------------------------------------------------------------

#[cfg(feature = "wal")]
impl<S: Storage> Statement<'_, S> {
    /// `PRAGMA journal_mode = WAL | DELETE` (v0.16, `wal`), as the
    /// pin's `OP_JournalMode` decides: no change once the open
    /// transaction has written (the current mode is reported), "cannot
    /// change into / out of wal mode from within a transaction" in an
    /// explicit one that has not, else the switch (`Pager::enter_wal`
    /// / `leave_wal`). Reports the mode in force after it.
    async fn set_journal_mode(&mut self, wal: bool, p: &PragmaPlan) -> Result<Rows, S::Error> {
        // The TEMP database never enters WAL mode (the pin's temporary
        // storage): the request reports its mode.
        if wal != self.conn.pager.wal_mode() && !self.conn.pager.in_txn() && !self.conn.is_temp {
            if self.conn.explicit_txn {
                return Err(Error::Schema {
                    kind: SchemaKind::WalModeInTransaction,
                });
            }
            // The pin switches under `query_only` (v0.17): the header's
            // version bytes are not a write it checks.
            let qo = core::mem::replace(&mut self.conn.pager.query_only, false);
            let r = if wal {
                self.conn.pager.enter_wal().await
            } else {
                self.conn.pager.leave_wal().await
            };
            self.conn.pager.query_only = qo;
            r?;
        }
        self.conn.pragma_rows(&self.arena, &p_query(p))
    }

    /// `PRAGMA wal_checkpoint [(PASSIVE | FULL | RESTART | TRUNCATE |
    /// NOOP)]` (v0.16, `wal`; any other value is PASSIVE): the pin's
    /// row `busy | log | checkpointed` — without `locking` hipp is the
    /// file's only user, so never busy; `0 | -1 | -1` outside WAL mode. A
    /// transaction that has read or written the database refuses it
    /// (the pin's "database table is locked"), in either mode.
    /// With `locking`, `all` checkpoints the attached databases too, as
    /// the pin does when no schema is named; the counts are main's.
    async fn wal_checkpoint(
        &mut self,
        arg: Option<&[u8]>,
        #[cfg(feature = "locking")] all: bool,
    ) -> Result<Rows, S::Error> {
        use crate::pager::Checkpoint;
        let is = |w: &[u8]| arg.is_some_and(|a| eq_ci(a, w));
        if self.conn.pager.in_txn() || (self.conn.explicit_txn && self.conn.pager.touched()) {
            return Err(Error::Schema {
                kind: SchemaKind::CheckpointLocked,
            });
        }
        #[cfg(feature = "locking")]
        if self.conn.pager.shared() {
            let mode = if is(b"noop") {
                None
            } else if is(b"full") {
                Some(Checkpoint::Full)
            } else if is(b"restart") {
                Some(Checkpoint::Restart)
            } else if is(b"truncate") {
                Some(Checkpoint::Truncate)
            } else {
                Some(Checkpoint::Passive)
            };
            let (mut busy, log, done) = self.conn.pager.checkpoint_shared(mode).await?;
            self.conn.pager.open_fresh_wal();
            if all {
                for a in self.conn.attached.as_mut_slice().iter_mut() {
                    let c = &mut a.conn;
                    if !c.pager.shared() {
                        continue;
                    }
                    if c.pager.in_txn() || (c.explicit_txn && c.pager.touched()) {
                        return Err(Error::Schema {
                            kind: SchemaKind::CheckpointLocked,
                        });
                    }
                    busy |= c.pager.checkpoint_shared(mode).await?.0;
                    c.pager.open_fresh_wal();
                }
            }
            let mut rows = AVec::new();
            push_row(&mut rows, &[int(i64::from(busy)), int(log), int(done)]);
            return Ok(rows);
        }
        let r = if is(b"noop") {
            self.conn.pager.wal_frames()
        } else {
            let mode = if is(b"full") {
                Checkpoint::Full
            } else if is(b"restart") {
                Checkpoint::Restart
            } else if is(b"truncate") {
                Checkpoint::Truncate
            } else {
                Checkpoint::Passive
            };
            self.conn.pager.checkpoint(mode).await?
        };
        self.conn.pager.open_fresh_wal();
        let (log, done) = r.map_or((-1, -1), |(a, b)| (i64::from(a), i64::from(b)));
        let mut rows = AVec::new();
        push_row(&mut rows, &[int(0), int(log), int(done)]);
        Ok(rows)
    }
}

impl<S: Storage> Connection<S> {
    /// `PRAGMA query_only` (v0.17): the flag, and every database's
    /// pager, which refuses to begin a write while it is set.
    pub(super) fn set_query_only(&mut self, on: bool) {
        self.prag.query_only = on;
        self.pager.query_only = on;
        if let Some(t) = self.temp.as_deref_mut() {
            t.prag.query_only = on;
            t.pager.query_only = on;
        }
        #[cfg(feature = "attach")]
        for a in self.attached.as_mut_slice().iter_mut() {
            a.conn.set_query_only(on);
        }
    }
}

#[cfg(feature = "journal_modes")]
impl<S: Storage> Statement<'_, S> {
    /// `PRAGMA journal_mode = m` (v0.17, `journal_modes`; `m` indexes
    /// delete, persist, off, truncate, memory, wal), as the pin's
    /// `OP_JournalMode` decides: no change once the open transaction
    /// has written (the mode in force is reported); WAL in or out as
    /// `set_journal_mode` (v0.16, `wal`) does it; the other modes
    /// through `Pager::set_journal_mode`. Reports the mode after.
    async fn set_jmode(&mut self, m: usize, p: &PragmaPlan) -> Result<Rows, S::Error> {
        use crate::pager::JournalMode as J;
        // The pin's shell runs in defensive mode, where OFF is read as
        // a query (pragma.c: SQLITE_Defensive); so does hipp, as for
        // `schema_version` writes.
        if m == 2 {
            return self.conn.pragma_rows(&self.arena, &p_query(p));
        }
        let target = match m {
            0 => Some(J::Delete),
            1 => Some(J::Persist),
            3 => Some(J::Truncate),
            4 => Some(J::Memory),
            _ => None,
        };
        #[cfg(feature = "wal")]
        {
            let in_wal = self.conn.pager.wal_mode();
            // An in-memory database never enters WAL mode.
            if target.is_none() && self.conn.pager.storage().is_memory() {
                return self.conn.pragma_rows(&self.arena, &p_query(p));
            }
            if target.is_none() || in_wal {
                let rows = self.set_journal_mode(target.is_none(), p).await?;
                if let Some(t) = target
                    && !self.conn.pager.wal_mode()
                {
                    self.conn.pager.set_journal_mode(t).await;
                    return self.conn.pragma_rows(&self.arena, &p_query(p));
                }
                return Ok(rows);
            }
        }
        let Some(t) = target else {
            // WAL mode needs the `wal` leaf.
            return Err(Error::Unsupported);
        };
        self.conn.pager.set_journal_mode(t).await;
        self.conn.pragma_rows(&self.arena, &p_query(p))
    }
}

impl<S: Storage> Statement<'_, S> {
    /// `PRAGMA optimize [(mask)]` (v0.17), as the pin's (3.46+): for
    /// each ordinary table of the database (not `sqlite_*`), in the
    /// schema's hash order, that has an index without statistics, or
    /// any table under mask bit 0x10000: ANALYZE it unless its size
    /// (the pin's `sqlite3BtreeRowCountEst` estimate, as a LogEst) is
    /// within 10x of the size its statistics recorded (or, with an
    /// unanalyzed index, the table is empty). Mask bit 0x01 lists the
    /// ANALYZE statements instead of running them; without bit 0x02
    /// nothing is done; bit 0x10 (in the default 0xfffe) limits each
    /// ANALYZE to 2000 rows (`analysis_limit`). Honest gaps: the pin
    /// also re-checks a table a query of this connection used with
    /// statistics (its TF_MaybeReanalyze), which hipp does not track;
    /// and it visits every attached database, where hipp visits the
    /// one the statement names.
    async fn optimize(&mut self, arg: Option<&[u8]>) -> Result<Rows, S::Error> {
        let mut rows: Rows = AVec::new();
        let mask = match arg {
            Some(a) => atoi(a) as u32,
            None => 0xfffe,
        };
        if mask & 0x02 == 0 {
            return Ok(rows);
        }
        let lim0 = self.conn.prag.analysis_limit;
        let mut limit = if mask & 0x10 == 0 || (1..2000).contains(&lim0) {
            0
        } else {
            2000
        };
        // The statistics as the pin loads them: a table's row LogEst
        // (200 without any) and the indexes that have a row.
        let ca = &self.conn.catalog_arena;
        let mut stat_rows: AVec<(AVec<u8>, Option<AVec<u8>>, u64)> = AVec::new();
        if let Some(t) = self.conn.catalog.find(ca, b"sqlite_stat1") {
            let mut cur = ScanCursor::new(t.root);
            while let Some((_, payload)) = cur.next_row(&mut self.conn.pager).await? {
                let vals = crate::record::decode_record::<S::Error>(payload.as_slice(), 3)?;
                let txt = |i: usize| match vals.as_slice().get(i) {
                    Some(Value::Text(t)) => Some(copy_vec(t)),
                    _ => None,
                };
                let (Some(tbl), idx, Some(stat)) = (txt(0), txt(1), txt(2)) else {
                    continue;
                };
                let first = stat
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .fold(0u64, |a, c| {
                        a.saturating_mul(10).saturating_add(u64::from(c - b'0'))
                    });
                stat_rows.push((tbl, idx, first));
            }
        }
        let ca = &self.conn.catalog_arena;
        let mut todo: AVec<(AVec<u8>, u32, i32)> = AVec::new();
        let mut nbtree = 0usize;
        for o in self.conn.hash_order().iter() {
            let Obj::Table(t) = o else { continue };
            let tn = handle_bytes(ca, t.name);
            if tn.len() >= 7 && eq_ci(tn.get(..7).unwrap_or_default(), b"sqlite_") {
                continue;
            }
            let mut thr: i32 = 200;
            for (tbl, idx, n) in stat_rows.iter() {
                if !eq_ci(tbl.as_slice(), tn) {
                    continue;
                }
                let partial = idx.as_ref().is_some_and(|i| {
                    self.conn
                        .catalog
                        .find_index(ca, i.as_slice())
                        .is_some_and(ix_partial)
                });
                if !partial {
                    thr = log_est(*n);
                }
            }
            let mut nidx = 0usize;
            for ix in self.conn.catalog.indexes_for(ca, tn) {
                nidx += 1;
                let iname = handle_bytes(ca, ix.name);
                let has = stat_rows.iter().any(|(tbl, idx, _)| {
                    eq_ci(tbl.as_slice(), tn)
                        && idx.as_ref().is_some_and(|i| {
                            eq_ci(i.as_slice(), iname)
                                || (ix_clustered(ix) && eq_ci(i.as_slice(), tn))
                        })
                });
                if !has {
                    thr = -1;
                }
            }
            if !(mask & 0x10000 != 0 || (nidx > 0 && thr < 0)) {
                continue;
            }
            nbtree += nidx + 1;
            todo.push((copy_vec(tn), t.root, thr));
        }
        if limit > 0 && nbtree > 100 {
            limit = (100 * limit / nbtree).max(100);
        }
        for (tn, root, thr) in todo.iter() {
            let sz = match row_count_est(&mut self.conn.pager, *root).await? {
                0 => -1,
                n => log_est(n),
            };
            let skip = if *thr >= 0 {
                let lo = if *thr >= 33 { thr - 33 } else { -1 };
                sz >= lo && sz <= thr + 33
            } else {
                sz < 0
            };
            if skip {
                continue;
            }
            if mask & 0x01 != 0 {
                let mut q = copy_vec(b"ANALYZE \"main\".\"");
                for &c in tn.iter() {
                    if c == b'"' {
                        q.push(b'"');
                    }
                    q.push(c);
                }
                q.push(b'"');
                rows.push({
                    let mut r = AVec::new();
                    r.push(text(q.as_slice()));
                    r
                });
                continue;
            }
            if limit > 0 {
                self.conn.prag.analysis_limit = limit as i32;
            }
            let r = self
                .analyze(&super::maint::Analyze::Table(tn.clone()))
                .await;
            self.conn.prag.analysis_limit = lim0;
            self.finish_write(r).await?;
        }
        Ok(rows)
    }
}

/// A partial index (v0.16, `expr_index`).
fn ix_partial(ix: &crate::schema::IndexDef) -> bool {
    #[cfg(feature = "expr_index")]
    return ix.ext.as_ref().is_some_and(|e| e.filter.is_some());
    #[cfg(not(feature = "expr_index"))]
    {
        let _ = ix;
        false
    }
}

/// A WITHOUT ROWID table's key (v0.16, `without_rowid`).
fn ix_clustered(ix: &crate::schema::IndexDef) -> bool {
    #[cfg(feature = "without_rowid")]
    return ix.clustered;
    #[cfg(not(feature = "without_rowid"))]
    {
        let _ = ix;
        false
    }
}

/// The pin's `sqlite3BtreeRowCountEst` on a cursor at the tree's first
/// entry (v0.17, `PRAGMA optimize`): the leftmost leaf's cell count
/// times each interior page's on the way down; 0 for an empty tree.
async fn row_count_est<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<u64, S::Error> {
    let mut page = root;
    let mut n: u64 = 1;
    for _ in 0..64 {
        let idx = pager.load(page).await?;
        let d = pager.frame_data(idx);
        let h = btree::head::<S::Error>(d, page)?;
        n = n.saturating_mul(u64::from(h.ncell));
        if h.is_leaf() {
            return Ok(n);
        }
        if h.ncell == 0 {
            page = h.rightmost;
            continue;
        }
        let off = btree::cell_ptr::<S::Error>(d, &h, 0, page)?;
        page = crate::pager::be_u32(d, off);
    }
    Err(Error::CorruptPage { page })
}
