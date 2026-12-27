//! Session API (SPEC §5.8): `Connection` / `Statement` over the
//! async-primitives `Storage` trait, with the planner and the
//! tree-walking executor (§5.7).
//!
//! Ownership encodes the spec's concurrency rules: a `Statement`
//! borrows its `Connection` mutably, so one operation is in flight
//! per connection (§5.1.2) and a catalog rebuild can only happen
//! when no statement is live (§7.5.5) — both by construction.

#[cfg(feature = "query")]
use alloc::boxed::Box;

use crate::arena::{AVec, Arena};
use crate::btree::{self, ScanCursor};
use crate::error::{Error, Nm, Qn, Result, SchemaKind, Scope, says};
use crate::pager::Pager;
use crate::record::{OwnedValue, Value, apply_affinity, encode_record};
use crate::schema::{Catalog, build_catalog};
use crate::sql::{
    Ast, BinOp, ConflictAction, Expr, Literal, SelectItem, SelectStmt, eq_ci, handle_bytes,
};
use crate::storage::Storage;

#[cfg(feature = "indexes")]
use crate::schema::IndexOrigin;

#[cfg(feature = "query")]
use crate::query::{Ctx, RExpr, RowData};

/// Undo a write statement that failed with error `$e` (§7.5.4: a
/// failed write leaves no trace). Inside a transaction with `sql`,
/// only the statement's own savepoint is rolled back and the
/// transaction stays open, as on the pin — unless the error is a
/// storage, memory or cache failure, after which (as the pin's
/// I/O and out-of-memory errors do) the whole transaction rolls
/// back (`Statement::stmt_rollback`). Otherwise (autocommit, or a
/// build without `sql`, where a failed statement still ends the
/// whole bracket) the transaction is rolled back. A macro, so the
/// tiny profile's abort stays the inline two statements it was.
macro_rules! abort_write {
    ($s:ident, $e:expr) => {{
        #[cfg(feature = "sql")]
        $s.abort_stmt($e).await;
        #[cfg(not(feature = "sql"))]
        {
            let _ = $e;
            let _ = $s.conn.pager.rollback().await;
            $s.conn.explicit_txn = false;
        }
    }};
}

/// The end of an autocommit write: fts5 tables' pending terms
/// (written by trigger programs, v0.16 `fts5`) are flushed into the
/// same transaction first, as the pin's xSync does; then the commit.
macro_rules! auto_commit {
    ($c:expr) => {{
        #[cfg(feature = "fts5")]
        let r = match $c.fts_sync_all().await {
            Ok(()) => $c.pager.drive_commit().await,
            Err(e) => Err(e),
        };
        #[cfg(not(feature = "fts5"))]
        let r = $c.pager.drive_commit().await;
        r
    }};
}

/// [`auto_commit!`], first committing the attached databases a TEMP
/// trigger wrote (v0.17, #57; `Connection::xdb_commit`). Builds
/// without both leaves expand to `auto_commit!` itself.
#[cfg(feature = "temp_triggers")]
macro_rules! auto_commit_all {
    ($c:expr) => {{
        if $c.trig.xdb.is_empty() {
            auto_commit!($c)
        } else {
            match $c.xdb_commit().await {
                Ok(()) => auto_commit!($c),
                Err(e) => Err(e),
            }
        }
    }};
}
#[cfg(not(feature = "temp_triggers"))]
macro_rules! auto_commit_all {
    ($c:expr) => {{ auto_commit!($c) }};
}

/// A new table's or index's root page: in an auto-vacuum file
/// (v0.16, `autovacuum`) the pin's slot after the largest root
/// (`crate::autovac::alloc_root`), elsewhere any page. A macro, so
/// builds without the leaf pay for no extra future.
macro_rules! alloc_root {
    ($pager:expr) => {{
        #[cfg(feature = "autovacuum")]
        let r = crate::autovac::alloc_root($pager).await?;
        #[cfg(not(feature = "autovacuum"))]
        let (r, _) = $pager.alloc_page(1).await?;
        r
    }};
    ($pager:expr, $err:expr) => {{
        #[cfg(feature = "autovacuum")]
        let r = crate::autovac::alloc_root($pager).await.map_err($err)?;
        #[cfg(not(feature = "autovacuum"))]
        let (r, _) = $pager.alloc_page(1).await.map_err($err)?;
        r
    }};
}

#[cfg(feature = "sql")]
mod alter;
#[cfg(feature = "attach")]
mod attach;
#[cfg(feature = "sql")]
mod backup;
#[cfg(feature = "sql")]
mod colnames;
#[cfg(feature = "sql")]
mod cte;
#[cfg(feature = "explain")]
mod eqp;
#[cfg(feature = "sql")]
mod errname;
#[cfg(feature = "functions")]
mod functions;

/// A boxed `Connection::prepare` future (v0.16, `explain`: the
/// EXPLAIN QUERY PLAN prepare recurses; v0.17, a TEMP trigger
/// program prepares its statements while one runs).
#[cfg(any(
    feature = "explain",
    feature = "temp_triggers",
    feature = "pragma_tables"
))]
type Prep<'a, 'f, S> = core::pin::Pin<
    Box<dyn core::future::Future<Output = Result<Statement<'a, S>, <S as Storage>::Error>> + 'f>,
>;
#[cfg(feature = "vm")]
mod drive;
#[cfg(feature = "attach")]
mod far;
#[cfg(feature = "foreign_keys")]
mod fkey;
#[cfg(feature = "planner")]
mod flatten;
#[cfg(feature = "fts4")]
mod fts3;
#[cfg(feature = "fts5")]
mod fts5;
#[cfg(feature = "planner")]
mod join;
#[cfg(any(feature = "json", feature = "vtab"))]
mod json_tvf;
#[cfg(feature = "sql")]
mod maint;
#[cfg(feature = "sql")]
mod merge;
#[cfg(feature = "sql")]
mod pragma;
#[cfg(feature = "rtree")]
mod rtree;
#[cfg(feature = "pragma_settings")]
pub(crate) mod settings;
#[cfg(feature = "locking")]
mod share;
#[cfg(feature = "sql")]
mod stream;
#[cfg(feature = "sql")]
mod temp;
#[cfg(feature = "triggers")]
mod trigger;
#[cfg(feature = "pragma_settings")]
mod trust;
#[cfg(feature = "planner")]
mod unfold;
#[cfg(feature = "nested_from")]
mod update_agg;
#[cfg(feature = "vtab")]
mod vtab;
#[cfg(feature = "vtab_db")]
mod vtab_db;
#[cfg(all(feature = "sql", feature = "indexes"))]
mod xfer;
#[cfg(feature = "expr_index")]
mod xindex;
#[cfg(all(feature = "vm", feature = "sql"))]
pub(crate) use cte::RecQueue;
#[cfg(all(feature = "vm", feature = "planner"))]
pub(crate) use join::{BLOOM_BYTES, auto_sort, auto_span, bloom_build, bloom_hash, bloom_may};
#[cfg(all(feature = "vm", feature = "expr_index"))]
pub(crate) use xindex::rowid_end;

/// Output-column sentinel for the `rowid` pseudo-column in a scan
/// plan (also `oid` / `_rowid_` when no real column bears the name).
const ROWID_COL: usize = usize::MAX;

/// Caller configuration (SPEC §5.8, §7.5.3): page-pool size and
/// per-scope arena initial/maximum bytes.
#[derive(Debug, Clone)]
pub struct Config {
    pub cache_pages: usize,
    /// Page size used when creating a new database file.
    pub create_page_size: u32,
    pub stmt_init: usize,
    pub stmt_max: usize,
    pub txn_init: usize,
    pub txn_max: usize,
    pub catalog_init: usize,
    pub catalog_max: usize,
    /// Seed for journal nonces. Targets with real entropy should
    /// seed this; the built-in mixing is the documented floor
    /// (SPEC §5.3, RISKS R2).
    pub nonce_seed: u64,
    /// The wall clock (v0.16): a caller-supplied function
    /// returning the current Unix time in milliseconds, read by
    /// `DEFAULT CURRENT_TIME` / `CURRENT_DATE` /
    /// `CURRENT_TIMESTAMP` (at most once per statement) and, with
    /// `datetime`, by `'now'` and the `CURRENT_*` keywords in any
    /// expression (once per statement execution, shared by all of
    /// them, as the pin's `sqlite3StmtCurrentTime`). The core has
    /// no clock of its own; with `None` a statement that needs one
    /// fails with `Error::NoClock`. Under `std`, `Config::default()`
    /// supplies the system clock (`systime::now_ms`).
    #[cfg(feature = "query")]
    pub clock: Option<fn() -> i64>,
    /// The time zone (v0.16, `datetime`): the offset east of UTC,
    /// in seconds, at an instant given in Unix seconds — what the
    /// `'localtime'` and `'utc'` modifiers convert by (the pin asks
    /// `localtime_r`; it does so for instants in 1970..2038 only,
    /// and so is this hook asked). `None` is UTC. Under `std`,
    /// `Config::default()` supplies the process's zone
    /// (`systime::local_offset`, which reads `TZ` as the C library
    /// does). A hook returning `None` fails the statement with
    /// `SchemaKind::LocalTimeUnavailable`.
    #[cfg(feature = "datetime")]
    pub tz_offset: Option<crate::datetime::TzOffset>,
    /// The `VACUUM INTO 'file'` writer (v0.16, `sql`): called with
    /// the file name as written and the finished database image,
    /// it creates the file and returns `true`, or returns `false`
    /// (the statement then fails with `SchemaKind::VacuumTarget`)
    /// when the file already holds data or cannot be written. The
    /// core opens no files itself; with `None`, VACUUM INTO is
    /// `Error::Unsupported`. With feature `std` the default is
    /// `storage::write_new_file`.
    #[cfg(feature = "sql")]
    pub vacuum_into: Option<VacuumWriter>,
    /// How deep view and CTE bodies may nest inside one another
    /// (v0.16, `sql`): a statement reaching this many levels fails
    /// with `SchemaKind::NestedTooDeep`. The pin allows 999 nested
    /// views (1000 is its "nested too deep"). Each level costs
    /// hipp's planner and executor stack — measured on x86_64 up to
    /// about 24 KiB in a release build (a view reading the last one
    /// in an `IN` subquery) and 130 KiB in a debug one — on top of
    /// what `max_expr_depth` / `max_parser_depth` bound, so the
    /// default (250) suits an 8 MiB thread in release (about 32 MiB
    /// in debug); `Config::stack_budget` does not lower it. Raise it
    /// to 1000 for the pin's limit on a thread with the stack for it
    /// (the CLI does).
    #[cfg(feature = "sql")]
    pub max_nesting: usize,
    /// The deepest expression a statement may hold (v0.16), counted
    /// as the pin counts `SQLITE_LIMIT_EXPR_DEPTH` (whose default,
    /// 1000, is `sql::parser::PIN_EXPR_DEPTH`); deeper is
    /// `ParseKind::ExprTooDeep`. Every recursive walk of a statement
    /// — the parser, the resolver and planner, the evaluator, the
    /// tree's Clone and Drop — is bounded by it and by
    /// `max_parser_depth`. A view or CTE body counts where it is
    /// read, as on the pin: the depths of a chain of bodies read
    /// inside one another add up to this limit, and the chain is at
    /// most `max_nesting` long. Together they bound the stack a
    /// statement's own text needs: about `STACK_BASE + max_parser_depth *
    /// STACK_PER_SYMBOL + max_expr_depth * STACK_PER_HEIGHT` bytes
    /// (measured on x86_64; see `Config::stack_budget`). The
    /// defaults (1000, the pin's, and 500 symbols) need about
    /// 1.4 MiB in a release build and 5.3 MiB in a debug one; the
    /// pin's limits about 4.3 MiB and 13 MiB — set them on a thread
    /// with that stack (the CLI does), or derive limits from the
    /// stack you have with `stack_budget`. The views and CTEs a
    /// statement reads cost their nesting levels on top (see
    /// `max_nesting`).
    #[cfg(feature = "query")]
    pub max_expr_depth: usize,
    /// The deepest nesting the parser takes (v0.16), counted in the
    /// pin's LALR parser-stack symbols (the pin: 2500,
    /// `sql::parser::PIN_PARSER_DEPTH` — about 2490 nested
    /// parentheses, 830 nested function calls, 410 nested FROM
    /// subqueries); deeper is `ParseKind::RecursionLimit` ("Recursion
    /// limit").
    #[cfg(feature = "query")]
    pub max_parser_depth: usize,
    /// How deep trigger programs may nest (v0.16, `triggers`): a
    /// trigger that would run as program number
    /// `max_trigger_depth + 1` of a nest fails its statement with
    /// `SchemaKind::TriggerDepth` (the pin's limit is 1000; a program
    /// counts before its WHEN clause is read). Each level costs
    /// hipp's planner and executor stack — up to `STACK_PER_TRIGGER`
    /// (measured on x86_64 at about 15 KiB in a release build and
    /// 262 KiB in a debug one, a recursive trigger with a simple
    /// body), on top of what each level's statement needs by
    /// `max_expr_depth` / `max_parser_depth`. The default (24, v0.16
    /// review fix: 100 overflowed a 2 MiB thread) leaves a 2 MiB
    /// release thread room for the default statement limits, and
    /// fits an 8 MiB thread in a debug build; `Config::stack_budget`
    /// lowers it to the levels its stack holds. Raise it to 1000 for
    /// the pin's limit on a thread with the stack for it (about 15
    /// MiB in release, 260 MiB in debug; the CLI does). Only
    /// recursive triggers (`PRAGMA recursive_triggers`) nest deeper
    /// than the schema's number of triggers. Foreign-key action
    /// programs (`foreign_keys`: a cascade through a chain of rows)
    /// count as trigger programs, as on the pin.
    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
    pub max_trigger_depth: usize,
    /// The most rows one generate_series cursor may give a statement
    /// that holds them in memory (v0.16 review fix, `vtab`; v0.17:
    /// only where it holds them). A module whose rows cost nothing to
    /// describe — `generate_series(1)` is 4294967295 rows — would
    /// exhaust the heap; past this many rows the statement fails with
    /// `SchemaKind::VtabTooManyRows` instead. Since v0.17 a streamed
    /// top-level query (`session::stream`) holds no source rows, so
    /// this bounds only (a) its blocking operators that keep every
    /// row they are given — DISTINCT, GROUP BY, an aggregate that
    /// does not fold row by row, an ORDER BY without LIMIT — counted
    /// per cursor opening, and (b) the paths that still materialise a
    /// cursor's rows: subqueries (scalar, IN, EXISTS), derived tables
    /// and CTEs, compound members, RIGHT / FULL joins, window
    /// queries, trigger programs and the sources of INSERT ...
    /// SELECT, UPDATE ... FROM and CREATE TABLE ... AS. The default
    /// (`DEFAULT_VTAB_ROWS`, about 4 million) costs a few hundred MiB
    /// at its peak; lower it on a small heap, raise it where memory
    /// allows.
    #[cfg(feature = "vtab")]
    pub max_vtab_rows: usize,
    /// Refuse a SELECT the bytecode VM does not cover yet with
    /// `Error::VmFallback` instead of running it on today's executor
    /// (ADR 0005 Stage 2, hidden `vm` feature; a test switch, off by
    /// default — on by default in a build with `--cfg hipp_vm_strict`
    /// in `RUSTFLAGS`, which runs a whole test suite strict).
    #[cfg(feature = "vm")]
    pub vm_strict: bool,
    /// Run every SELECT on today's executor, as a build without the
    /// VM does (ADR 0005 Stage 2, hidden `vm` feature; a test switch
    /// for comparing the VM with the executor it replaces, off by
    /// default).
    #[cfg(feature = "vm")]
    #[doc(hidden)]
    pub vm_off: bool,
}

/// `Config::default()`'s virtual-table row bound (v0.16, `vtab`;
/// see `Config::max_vtab_rows`).
#[cfg(feature = "vtab")]
pub const DEFAULT_VTAB_ROWS: usize = 1 << 22;

/// The `VACUUM INTO` writer's type (v0.16, `sql`; see
/// `Config::vacuum_into`): file name, image → written.
#[cfg(feature = "sql")]
pub type VacuumWriter = fn(&[u8], &[u8]) -> bool;

impl Default for Config {
    /// Hosted defaults (§5.8's example values).
    fn default() -> Config {
        Config {
            cache_pages: 16,
            create_page_size: 4096,
            stmt_init: 16 * 1024,
            stmt_max: 64 * 1024,
            txn_init: 8 * 1024,
            txn_max: 32 * 1024,
            catalog_init: 16 * 1024,
            catalog_max: 256 * 1024,
            nonce_seed: 0x6869_7070_5eed_0001,
            #[cfg(all(feature = "query", feature = "std"))]
            clock: Some(crate::systime::now_ms),
            #[cfg(all(feature = "query", not(feature = "std")))]
            clock: None,
            #[cfg(all(feature = "datetime", feature = "std"))]
            tz_offset: Some(crate::systime::local_offset),
            #[cfg(all(feature = "datetime", not(feature = "std")))]
            tz_offset: None,
            #[cfg(all(feature = "sql", feature = "std"))]
            vacuum_into: Some(crate::storage::write_new_file),
            #[cfg(all(feature = "sql", not(feature = "std")))]
            vacuum_into: None,
            #[cfg(feature = "sql")]
            max_nesting: 250,
            #[cfg(feature = "query")]
            max_expr_depth: DEFAULT_EXPR_DEPTH,
            #[cfg(feature = "query")]
            max_parser_depth: DEFAULT_PARSER_DEPTH,
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            max_trigger_depth: DEFAULT_TRIGGER_DEPTH,
            #[cfg(feature = "vtab")]
            max_vtab_rows: DEFAULT_VTAB_ROWS,
            #[cfg(feature = "vm")]
            vm_strict: cfg!(hipp_vm_strict),
            #[cfg(feature = "vm")]
            vm_off: false,
        }
    }
}

/// `Config::default()`'s expression depth limit (v0.16): the pin's.
#[cfg(feature = "query")]
pub const DEFAULT_EXPR_DEPTH: usize = crate::sql::parser::PIN_EXPR_DEPTH;
/// `Config::default()`'s parser depth limit (v0.16): a fifth of the
/// pin's 2500, so that the default limits fit a 2 MiB thread in a
/// release build (about 490 nested parentheses, 160 nested calls, 80
/// nested FROM subqueries).
#[cfg(feature = "query")]
pub const DEFAULT_PARSER_DEPTH: usize = 500;

/// `Config::default()`'s trigger nesting limit (v0.16, `triggers` /
/// `foreign_keys`; see `Config::max_trigger_depth`).
#[cfg(any(feature = "triggers", feature = "foreign_keys"))]
pub const DEFAULT_TRIGGER_DEPTH: usize = 24;
/// The most stack one level of trigger (or foreign-key action)
/// program nesting costs (v0.16; measured on x86_64 over recursive
/// AFTER INSERT triggers with simple bodies, `FileStorage`).
#[cfg(all(any(feature = "triggers", feature = "foreign_keys"), debug_assertions))]
pub const STACK_PER_TRIGGER: usize = 272 * 1024;
#[cfg(all(
    any(feature = "triggers", feature = "foreign_keys"),
    not(debug_assertions)
))]
pub const STACK_PER_TRIGGER: usize = 16 * 1024;

/// The stack hipp needs for any statement, before nesting (v0.16;
/// measured on x86_64 — the step future and the call path to the
/// parser and executor). The debug figure was re-measured at 384 KiB
/// after the lazily decoded index cursor (`btree::LazyPage`) grew a
/// debug build's seek path, and at 512 KiB in v0.17 (an INSERT's
/// step path in a debug build with debug info of the `xl` profile
/// reached ~500 KiB, the step future's poll frame alone ~230 KiB): it
/// covers the worst build CI runs, a debug build with debug info
/// under `-C instrument-coverage` (cargo xtask coverage), where
/// tests/depth_v16.rs and tests/triggers_v16.rs pass on their
/// budgeted threads.
#[cfg(all(feature = "query", debug_assertions))]
pub const STACK_BASE: usize = 512 * 1024;
#[cfg(all(feature = "query", not(debug_assertions)))]
pub const STACK_BASE: usize = 64 * 1024;
/// The most stack one symbol of `Config::max_parser_depth` costs
/// (v0.16; measured on x86_64, the worst construct being a nested
/// FROM subquery: its parse, plan and execution).
#[cfg(all(feature = "query", debug_assertions))]
pub const STACK_PER_SYMBOL: usize = 4096;
#[cfg(all(feature = "query", not(debug_assertions)))]
pub const STACK_PER_SYMBOL: usize = 1536;
/// The most stack one level of `Config::max_expr_depth` costs
/// (v0.16; measured on x86_64: the resolver, the evaluator and the
/// tree's Clone / Drop, each recursing once per level).
#[cfg(all(feature = "query", debug_assertions))]
pub const STACK_PER_HEIGHT: usize = 3456;
#[cfg(all(feature = "query", not(debug_assertions)))]
pub const STACK_PER_HEIGHT: usize = 704;

impl Config {
    /// The §4.1 tiny reference configuration: 16 KiB page pool,
    /// statement/txn/catalog maxima of 16/8/16 KiB — 56 KiB of
    /// arena+pool budget inside the 64 KiB engine-RAM gate.
    pub fn tiny() -> Config {
        Config {
            cache_pages: 4,
            create_page_size: 4096,
            stmt_init: 4 * 1024,
            stmt_max: 16 * 1024,
            txn_init: 2 * 1024,
            txn_max: 8 * 1024,
            catalog_init: 4 * 1024,
            catalog_max: 16 * 1024,
            nonce_seed: 0x6869_7070_5eed_0001,
            #[cfg(feature = "query")]
            clock: None,
            #[cfg(feature = "datetime")]
            tz_offset: None,
            #[cfg(feature = "sql")]
            vacuum_into: None,
            #[cfg(feature = "sql")]
            max_nesting: 16,
            #[cfg(feature = "query")]
            max_expr_depth: 64,
            #[cfg(feature = "query")]
            max_parser_depth: 64,
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            max_trigger_depth: 8,
            #[cfg(feature = "vtab")]
            max_vtab_rows: 1 << 16,
            #[cfg(feature = "vm")]
            vm_strict: cfg!(hipp_vm_strict),
            #[cfg(feature = "vm")]
            vm_off: false,
        }
    }

    pub fn cache_pages(mut self, n: usize) -> Config {
        self.cache_pages = n;
        self
    }
    pub fn statement_arena(mut self, init: usize, max: usize) -> Config {
        self.stmt_init = init;
        self.stmt_max = max;
        self
    }
    pub fn txn_arena(mut self, init: usize, max: usize) -> Config {
        self.txn_init = init;
        self.txn_max = max;
        self
    }
    pub fn catalog_arena(mut self, init: usize, max: usize) -> Config {
        self.catalog_init = init;
        self.catalog_max = max;
        self
    }
    pub fn nonce_seed(mut self, seed: u64) -> Config {
        self.nonce_seed = seed;
        self
    }
    /// Set `max_nesting` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    pub fn max_nesting(mut self, levels: usize) -> Config {
        self.max_nesting = levels;
        self
    }
    /// Set `max_trigger_depth` (v0.16, `triggers` / `foreign_keys`).
    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
    pub fn max_trigger_depth(mut self, levels: usize) -> Config {
        self.max_trigger_depth = levels;
        self
    }
    /// Set `max_vtab_rows` (v0.16, `vtab`).
    #[cfg(feature = "vtab")]
    pub fn max_vtab_rows(mut self, rows: usize) -> Config {
        self.max_vtab_rows = rows;
        self
    }
    /// Set `max_expr_depth` and `max_parser_depth` (v0.16).
    #[cfg(feature = "query")]
    pub fn depth_limits(mut self, expr: usize, parser: usize) -> Config {
        self.max_expr_depth = expr;
        self.max_parser_depth = parser;
        self
    }
    /// Set `max_expr_depth` and `max_parser_depth` for a thread of
    /// `bytes` of stack (v0.16): the largest limits, at most the
    /// pin's, whose worst case — `STACK_BASE + max_parser_depth *
    /// STACK_PER_SYMBOL + max_expr_depth * STACK_PER_HEIGHT`, the
    /// costs measured for this build profile — fits. Up to half the
    /// room past the base goes to the expression depth, the rest to
    /// the parser's. A stack below the base leaves both 0: nothing
    /// but the statements without expressions parses then. It
    /// budgets a statement's own text: lower `max_nesting` too when
    /// statements read views or CTEs on a small stack. With
    /// triggers or foreign keys it also lowers `max_trigger_depth`
    /// to the trigger levels a quarter of the room holds
    /// (`STACK_PER_TRIGGER` each; v0.16 review fix), never raising it.
    #[cfg(feature = "query")]
    pub fn stack_budget(self, bytes: usize) -> Config {
        let room = bytes.saturating_sub(STACK_BASE);
        let expr = (room / 2 / STACK_PER_HEIGHT).min(crate::sql::parser::PIN_EXPR_DEPTH);
        let parser = (room.saturating_sub(expr * STACK_PER_HEIGHT) / STACK_PER_SYMBOL)
            .min(crate::sql::parser::PIN_PARSER_DEPTH);
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        let c = {
            let levels = room / 4 / STACK_PER_TRIGGER;
            let d = self.max_trigger_depth.min(levels);
            self.max_trigger_depth(d)
        };
        #[cfg(not(any(feature = "triggers", feature = "foreign_keys")))]
        let c = self;
        c.depth_limits(expr, parser)
    }
    /// The parser's nesting limits under this configuration
    /// (v0.16; the pin's constants without the v0.4 grammar, which
    /// does not nest).
    pub fn limits(&self) -> crate::sql::parser::Limits {
        crate::sql::parser::Limits {
            #[cfg(feature = "query")]
            expr_depth: self.max_expr_depth,
            #[cfg(feature = "query")]
            parser_depth: self.max_parser_depth,
            #[cfg(feature = "temp_triggers")]
            temp_trigger: false,
            #[cfg(feature = "temp_triggers")]
            in_trig: false,
        }
    }
    pub fn page_size(mut self, n: u32) -> Config {
        self.create_page_size = n;
        self
    }
    /// Supply the wall clock (v0.16): `now` returns the current
    /// Unix time in milliseconds (see the `clock` field).
    #[cfg(feature = "query")]
    pub fn clock(mut self, now: fn() -> i64) -> Config {
        self.clock = Some(now);
        self
    }
    /// Remove the wall clock (v0.16): statements that need it fail
    /// with `Error::NoClock` (the `no_std` default).
    #[cfg(feature = "query")]
    pub fn no_clock(mut self) -> Config {
        self.clock = None;
        self
    }
    /// Supply the time zone (v0.16, `datetime`; see the
    /// `tz_offset` field). `None` is UTC.
    #[cfg(feature = "datetime")]
    pub fn tz_offset(mut self, zone: Option<crate::datetime::TzOffset>) -> Config {
        self.tz_offset = zone;
        self
    }
    /// Supply the `VACUUM INTO` writer (v0.16, `sql`; see the
    /// `vacuum_into` field).
    #[cfg(feature = "sql")]
    pub fn vacuum_into(mut self, write: VacuumWriter) -> Config {
        self.vacuum_into = Some(write);
        self
    }
    /// Make a SELECT the VM does not cover an error (ADR 0005
    /// Stage 2, hidden `vm` feature; see the `vm_strict` field).
    #[cfg(feature = "vm")]
    pub fn vm_strict(mut self, on: bool) -> Config {
        self.vm_strict = on;
        self
    }
    /// Run every SELECT on today's executor (ADR 0005 Stage 2, hidden
    /// `vm` feature; see the `vm_off` field).
    #[cfg(feature = "vm")]
    #[doc(hidden)]
    pub fn vm_off(mut self, on: bool) -> Config {
        self.vm_off = on;
        self
    }
}

/// Result of one `Statement::step()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A row is available via `column*`.
    Row,
    /// The statement is finished.
    Done,
}

/// Access path the planner chose for a scan (v0.2 rowid paths;
/// v0.3 adds the secondary-index path). This is the executor seam
/// for general WHERE: richer predicates lower to these same paths
/// in later phases.
#[derive(Debug, Clone)]
enum Access {
    /// No usable predicate: full B-tree scan.
    FullScan,
    /// `WHERE rowid = <v>`: point lookup via `btree::seek_rowid`.
    Rowid(i64),
    /// `WHERE <indexed col> = <v>` (v0.3): secondary-index lookup
    /// on the index's first key column; `probe` is the literal
    /// after the column's affinity has been applied. (v0.16:
    /// `expr_index` builds plan such lookups in the general
    /// planner instead.)
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    Index {
        root: u32,
        desc: AVec<crate::record::KeyOrder>,
        probe: OwnedValue,
    },
    /// A predicate that can never match (e.g. `rowid = NULL`,
    /// `rowid = 'abc'`): the scan yields no rows.
    Empty,
}

/// One index the INSERT executor must maintain (v0.3), resolved
/// from the catalog at plan time.
#[cfg(feature = "indexes")]
#[derive(Debug, Clone)]
struct IndexPlan {
    root: u32,
    unique: bool,
    /// Key columns (canonical form: None = rowid).
    cols: AVec<IdxColPlan>,
    /// Per-key-column direction and collation (v0.16), parallel
    /// to `cols`.
    desc: AVec<crate::record::KeyOrder>,
    /// An expression or partial index's resolved definition
    /// (v0.16, `expr_index`): keys are computed by `ix_key`.
    #[cfg(feature = "expr_index")]
    ext: Option<alloc::rc::Rc<xindex::IdxExt>>,
    /// The index's own `ON CONFLICT` clause (v0.16, `sql`; an
    /// automatic index's constraint's).
    #[cfg(feature = "sql")]
    own: Option<ConflictAction>,
    /// How a conflict on this index resolves under the statement
    /// (v0.16, `sql`; `ConflictAction::over`), set by
    /// `resolve_index_conflicts`.
    #[cfg(feature = "sql")]
    act: ConflictAction,
}

/// Whether an UPDATE may delete REPLACE victims as the pin's
/// `bReplace` (v0.16, `expr_index`): OR REPLACE, or, without an OR
/// clause, an index declared `ON CONFLICT REPLACE` whose key the
/// SET changes (an expression index counts as changed).
#[cfg(feature = "expr_index")]
fn update_replaces_any(stmt: ConflictAction, sets: &[(Target, RExpr)], ixs: &[IndexPlan]) -> bool {
    let set = |c: Option<usize>| {
        sets.iter().any(|(tg, _)| match (tg, c) {
            (Target::Col(i), Some(j)) => *i == j,
            (Target::Rowid, None) => true,
            _ => false,
        })
    };
    stmt == ConflictAction::Replace
        || (stmt == ConflictAction::Unset
            && ixs.iter().any(|ix| {
                ix.own == Some(ConflictAction::Replace)
                    && (ix.ext.is_some() || ix.cols.iter().any(|c| set(c.col)))
            }))
}

/// Resolve each index's conflict action under the statement's
/// (v0.16, `sql`) and order the indexes as the pin checks them:
/// its index list keeps every index whose own clause is REPLACE
/// after the others (`sqlite3CreateIndex`), so a REPLACE deletion
/// happens only once no other constraint can fail or skip the row.
#[cfg(all(feature = "indexes", feature = "sql"))]
fn resolve_index_conflicts(ixs: &mut AVec<IndexPlan>, stmt: ConflictAction) {
    let mut out: AVec<IndexPlan> = AVec::new();
    for last in [false, true] {
        for ix in ixs.iter() {
            if (ix.own == Some(ConflictAction::Replace)) == last {
                let mut ix = ix.clone();
                ix.act = stmt.over(ix.own);
                out.push(ix);
            }
        }
    }
    *ixs = out;
}

#[cfg(feature = "indexes")]
#[derive(Debug, Clone, Copy)]
struct IdxColPlan {
    col: Option<usize>,
    desc: bool,
    /// The key column's collating sequence (v0.16).
    coll: crate::record::Coll,
}

#[cfg(feature = "indexes")]
impl IdxColPlan {
    fn order(&self) -> crate::record::KeyOrder {
        crate::record::KeyOrder {
            desc: self.desc,
            coll: self.coll,
        }
    }
}

/// An UPDATE ... FROM planned as a join (v0.17 review fix,
/// `planner`; `Plan::Update::from_join`).
#[cfg(feature = "planner")]
#[derive(Debug, Clone)]
pub(super) struct FromJoin {
    /// The target table and the FROM sources, in the join's order.
    sources: AVec<SourcePlan>,
    /// The WHERE clause (and the inner joins' ON terms), laid out
    /// for `sources`.
    filter: Option<RExpr>,
    /// The SET expressions, laid out for `sources` (in SET order).
    sets: AVec<RExpr>,
    /// The target's rowid in that layout.
    rowid: RExpr,
}

// Plans are built once per statement and never stored in bulk;
// the variant-size spread depends on the features (`query` alone
// has the widest gap), so boxing would only add an indirection.
#[allow(clippy::large_enum_variant)]
enum Plan {
    CreateTable,
    /// A virtual-table statement (v0.16, `vtab`; `session::vtab`).
    #[cfg(feature = "vtab")]
    Vtab(Box<vtab::VtPlan>),
    /// `CREATE TABLE ... AS SELECT` (v0.16, `sql`): the source
    /// plan, the derived `sqlite_schema` text (the pin's
    /// `createTableStmt` form) and the new columns' affinities.
    /// `select: None` is the IF NOT EXISTS no-op: the name was
    /// taken when the statement was planned, so (as the pin's
    /// `sqlite3StartTable`) the SELECT was never resolved.
    #[cfg(feature = "sql")]
    CreateTableAs {
        select: Option<Box<crate::query::SubPlan>>,
        sql: AVec<u8>,
        affs: AVec<crate::record::Affinity>,
        /// The columns of the pin's FLEXNUM affinity (v0.17 review
        /// fix, `rules::flex_col`): NUMERIC that leaves a REAL alone.
        flex: AVec<bool>,
    },
    /// `CREATE [UNIQUE] INDEX` (v0.3): everything population needs
    /// is resolved at plan time.
    #[cfg(feature = "indexes")]
    CreateIndex {
        table_root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: AVec<OwnedValue>,
        cols: AVec<IdxColPlan>,
        unique: bool,
        /// The table's generated columns (v0.16): an index may
        /// key on a VIRTUAL column, computed per row here.
        #[cfg(feature = "query")]
        gcols: Option<Box<crate::rules::GenCols>>,
        /// An expression or partial index's definition (v0.16,
        /// `expr_index`).
        #[cfg(feature = "expr_index")]
        ext: Option<alloc::rc::Rc<xindex::IdxExt>>,
    },
    /// `DROP INDEX` (v0.3); `root: None` is the IF EXISTS no-op.
    #[cfg(feature = "indexes")]
    DropIndex {
        root: Option<u32>,
    },
    Insert {
        root: u32,
        rowid_alias: Option<usize>,
        /// Per-table-column plan data (affinity + default).
        cols: AVec<InsCol>,
        /// Where each supplied value goes, parallel to one AST
        /// value row (every row of a multi-row VALUES shares it).
        targets: AVec<Target>,
        /// VALUES rows evaluated at plan time (v0.4: expressions
        /// in VALUES are constant-folded here; pre-v0.4 they are
        /// plain literals).
        rows_v: AVec<AVec<OwnedValue>>,
        /// The values of a lone VALUES row that `jsub::unmark` reads:
        /// the pin inserts it from its registers, which keep the JSON
        /// subtype (the rows of any other source do not).
        #[cfg(feature = "json")]
        marked: crate::query::Subs,
        /// VALUES rows that contain subqueries (v0.8), resolved
        /// at plan time and evaluated at step time — all of them
        /// BEFORE the first row is inserted (the oracle evaluates
        /// a multi-row VALUES' subqueries against the
        /// pre-statement table: `VALUES ((SELECT count(*) FROM
        /// t)), ((SELECT count(*) FROM t))` on an empty `t`
        /// inserts 0, 0 — probed on the pin). `rows_v` is empty
        /// when this is `Some`.
        #[cfg(feature = "sql")]
        rows_r: Option<AVec<AVec<RExpr>>>,
        /// `INSERT INTO ... SELECT` source (v0.8): a subquery
        /// plan against the empty enclosing scope; executed and
        /// fully materialised at step time before the first row
        /// is inserted, so a self-insert
        /// (`INSERT INTO t SELECT * FROM t`) terminates with the
        /// pre-statement rows, as in the oracle. Boxed: the
        /// plan is large and the enum's other variants are not
        /// (clippy::large_enum_variant).
        #[cfg(feature = "sql")]
        select: Option<Box<crate::query::SubPlan>>,
        /// The `OR ...` conflict clause (v0.7; the parser only
        /// produces a non-default value under the feature, and
        /// the executor only consults it there). v0.16: `Unset` is
        /// planned as `Abort`; the constraints' own clauses are in
        /// `ipk_act`, `InsCol::nn_act` and `IndexPlan::act`.
        conflict: ConflictAction,
        /// How a rowid conflict resolves (v0.16, `sql`): the
        /// statement's action over the INTEGER PRIMARY KEY's clause.
        #[cfg(feature = "sql")]
        ipk_act: ConflictAction,
        /// The planned upsert clause (v0.7).
        #[cfg(feature = "sql")]
        upsert: Option<alloc::rc::Rc<UpsertPlan>>,
        /// `RETURNING` expressions resolved against the target
        /// table (v0.7); empty when the clause is absent.
        #[cfg(feature = "sql")]
        returning: AVec<RExpr>,
        /// Indexes to maintain, in catalog order (v0.3).
        #[cfg(feature = "indexes")]
        indexes: AVec<IndexPlan>,
        /// The table's CHECK / generated / STRICT rules (v0.16);
        /// `None` when it has none.
        #[cfg(feature = "query")]
        rules: Option<Box<crate::rules::TableRules>>,
        /// The table's name when it is AUTOINCREMENT (v0.16,
        /// `sql`): the `sqlite_sequence` row to keep.
        #[cfg(feature = "sql")]
        autoinc: Option<AVec<u8>>,
    },
    Scan {
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        out: AVec<usize>,
        /// Affinity per output column (read-side forcing, §5.5:
        /// a REAL column may store integral values with an integer
        /// serial type; fetching must yield a real).
        aff: AVec<crate::record::Affinity>,
        defaults: AVec<OwnedValue>,
        access: Access,
    },
    /// `BEGIN` (v0.2): state is validated again at step time.
    Begin,
    /// `BEGIN IMMEDIATE | EXCLUSIVE` (v0.16, `sql`): a `Begin`
    /// that also fixes an empty database's layout.
    #[cfg(feature = "sql")]
    BeginImmediate {
        #[cfg(feature = "locking")]
        exclusive: bool,
    },
    /// `COMMIT` (v0.2).
    Commit,
    /// `ROLLBACK` (v0.2).
    Rollback,
    /// A v0.4 query (joins / aggregates / general expressions /
    /// ORDER BY / LIMIT): planned resolved expressions, executed
    /// by materialisation on first step. Shared, not copied, by each
    /// execution (v0.17 size pass): the executors borrow it, and a
    /// streamed execution holds a reference beside its own state.
    #[cfg(feature = "query")]
    Query(alloc::rc::Rc<QueryPlan>),
    /// `UPDATE` (v0.5): SET expressions and the filter are
    /// resolved at plan time against the single source; rows are
    /// materialised at step time and each assignment evaluates
    /// against the row's original values.
    #[cfg(feature = "write")]
    Update {
        /// The target rows' access path (v0.16, `expr_index`).
        #[cfg(feature = "expr_index")]
        access: Option<Box<crate::xplan::IdxAccess>>,
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: AVec<OwnedValue>,
        affs: AVec<crate::record::Affinity>,
        /// Per-column `NOT NULL` flags (v0.10), parallel to
        /// `defaults` / `affs`.
        not_null: AVec<bool>,
        /// (target, expression) pairs in statement order.
        sets: AVec<(Target, RExpr)>,
        filter: Option<RExpr>,
        /// The `OR ...` conflict clause (v0.7; before it, only
        /// the IGNORE widening existed, as `or_ignore`). v0.16:
        /// `Unset` is planned as `Abort` (see `Plan::Insert`).
        conflict: ConflictAction,
        /// Per column, how a NULL in a NOT NULL column resolves
        /// (v0.16, `sql`), parallel to `not_null`.
        #[cfg(feature = "sql")]
        nn_acts: AVec<ConflictAction>,
        /// How a rowid conflict resolves (v0.16, `sql`).
        #[cfg(feature = "sql")]
        ipk_act: ConflictAction,
        /// `FROM` sources (v0.7), materialised at step time and
        /// nested-loop joined onto each target row; empty when
        /// the clause is absent. The SET/filter expressions were
        /// resolved against target ++ these sources.
        #[cfg(feature = "sql")]
        from_sources: AVec<SourcePlan>,
        /// The target and the FROM sources planned as one join in the
        /// pin's order (v0.17 review fix, `planner`): the row each
        /// target row is updated from is the last combination that
        /// order gives it, as the pin's UPDATE ... FROM keeps.
        #[cfg(feature = "planner")]
        from_join: Option<Box<FromJoin>>,
        /// `from_sources` is the one row of an aggregate UPDATE ...
        /// FROM (`update_agg`).
        #[cfg(feature = "nested_from")]
        agg_from: bool,
        /// `RETURNING` expressions resolved against the target
        /// table only (v0.7); empty when the clause is absent.
        #[cfg(feature = "sql")]
        returning: AVec<RExpr>,
        /// Indexes to maintain, in catalog order.
        #[cfg(feature = "indexes")]
        indexes: AVec<IndexPlan>,
        /// The table's rules (v0.16), as for INSERT.
        rules: Option<Box<crate::rules::TableRules>>,
    },
    /// `DELETE` (v0.5).
    #[cfg(feature = "write")]
    Delete {
        /// The target rows' access path (v0.16, `expr_index`).
        #[cfg(feature = "expr_index")]
        access: Option<Box<crate::xplan::IdxAccess>>,
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: AVec<OwnedValue>,
        affs: AVec<crate::record::Affinity>,
        filter: Option<RExpr>,
        /// `RETURNING` expressions resolved against the target
        /// table (v0.7); they read each row's pre-delete values.
        #[cfg(feature = "sql")]
        returning: AVec<RExpr>,
        /// Indexes to maintain, in catalog order.
        #[cfg(feature = "indexes")]
        indexes: AVec<IndexPlan>,
        /// The table's rules (v0.16): DELETE needs only its
        /// generated columns (VIRTUAL values for the filter,
        /// RETURNING and index keys).
        rules: Option<Box<crate::rules::TableRules>>,
    },
    /// `DROP TABLE` (v0.5); `root: None` is the IF EXISTS no-op.
    #[cfg(feature = "write")]
    DropTable {
        root: Option<u32>,
        /// Roots of the table's indexes (explicit + implicit),
        /// in catalog order; their pages are freed with it.
        index_roots: AVec<u32>,
        /// An AUTOINCREMENT table's `sqlite_sequence` (root, the
        /// table's name): its rows of that name go with it (v0.16
        /// fix, as the pin's `DELETE FROM sqlite_sequence WHERE
        /// name = ...`).
        seq: Option<(u32, AVec<u8>)>,
    },
    /// A statement routed to the TEMP database (v0.16, `sql`;
    /// `session::temp`): its text there and its result width.
    #[cfg(feature = "sql")]
    Temp {
        sql: AVec<u8>,
        width: usize,
        /// The rows a temp write reads from the main database (v0.16:
        /// `INSERT INTO temp.x SELECT ... FROM main.y`, `CREATE TEMP
        /// TABLE x AS SELECT ...`): computed on main when the
        /// statement runs, then inserted by `sql` (an INSERT whose
        /// VALUES row they replace; `temp::TempFeed`).
        feed: Option<Box<temp::TempFeed>>,
        /// Another database's table a CREATE TEMP TRIGGER is on
        /// (v0.17, #96; `TrigState::create_on`).
        #[cfg(feature = "temp_triggers")]
        on: Option<(u32, bool)>,
    },
    /// A statement routed to an attached database (v0.16, `attach`;
    /// `session::attach`).
    #[cfg(feature = "attach")]
    Att(Box<attach::AttPlan>),
    /// `ATTACH` / `DETACH` (v0.16, `attach`).
    #[cfg(feature = "attach")]
    Attach(Box<attach::AttachPlan>),
    /// `ALTER TABLE ... RENAME TO / RENAME COLUMN / DROP COLUMN`
    /// (v0.16, `sql`; `session::alter`).
    #[cfg(feature = "sql")]
    Alter16 {
        table: AVec<u8>,
        op: alter::AlterOp,
    },
    /// `ALTER TABLE ... ADD COLUMN` (v0.4): the rewritten stored
    /// CREATE TABLE text is computed at plan time.
    #[cfg(feature = "query")]
    AlterAdd {
        root: u32,
        table: AVec<u8>,
        new_sql: AVec<u8>,
        /// Existing rows to verify against the new definition
        /// (v0.16; see the planner).
        verify: Option<Box<AlterVerify>>,
        /// The column may be added only while the table has no
        /// rows (v0.16, the pin's `sqlite3ErrorIfNotEmpty`): a
        /// non-constant default, NOT NULL without a default, a
        /// STORED generated column; with `PRAGMA foreign_keys` ON a
        /// REFERENCES column with a non-NULL default. The error the
        /// step raises when the table has rows (the first refusal
        /// the pin emits).
        empty_only: Option<SchemaKind>,
    },
    /// `CREATE VIEW` (v0.4).
    #[cfg(feature = "query")]
    CreateView,
    /// A statement with parameters whose plan for its current
    /// bindings is not made yet (v0.16, `params`): its plan for
    /// the unbound (all-NULL) state failed at prepare with an
    /// error a binding may change. `step` plans it first.
    #[cfg(feature = "params")]
    Deferred,
    /// `DROP VIEW` (v0.4); `exists: false` is the IF EXISTS no-op.
    #[cfg(feature = "query")]
    DropView {
        exists: bool,
    },
    /// `PRAGMA` (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Pragma(alloc::rc::Rc<pragma::PragmaPlan>),
    /// The savepoint and maintenance statements (v0.16, `sql`).
    #[cfg(feature = "sql")]
    Maint(maint::Maint),
    /// `CREATE TRIGGER` (v0.16, `triggers`): the span of the
    /// statement text the stored text keeps (from the bare name to
    /// END), the name and the table; `skip` is the IF NOT EXISTS
    /// no-op; `foreign`: a TEMP trigger on a main table (v0.17, #57).
    #[cfg(feature = "triggers")]
    CreateTrigger {
        span: (usize, usize),
        name: AVec<u8>,
        table: AVec<u8>,
        skip: bool,
        foreign: bool,
    },
    /// `DROP TRIGGER` (v0.16, `triggers`); `None` is the IF EXISTS
    /// no-op.
    #[cfg(feature = "triggers")]
    DropTrigger {
        name: Option<AVec<u8>>,
    },
    /// A write of a view through its INSTEAD OF triggers (v0.16,
    /// `triggers`).
    #[cfg(feature = "triggers")]
    Instead(alloc::rc::Rc<trigger::InsteadPlan>),
    /// `EXPLAIN QUERY PLAN` (v0.16, `explain`; `session::eqp`): the
    /// rows describing the plan of the statement it names, which was
    /// planned and is never run.
    #[cfg(feature = "explain")]
    Explain(eqp::EqpRows),
    /// Plain `EXPLAIN` (unit `vm_rest`, `explain` with the hidden
    /// `vm`; `session::drive`): the listing of the program the
    /// statement it names compiles to, which was planned and is
    /// never run.
    #[cfg(all(feature = "explain", feature = "vm"))]
    Bytecode(AVec<AVec<OwnedValue>>),
}

/// One FROM source in a v0.4 query plan: the subquery
/// planner's `SubSource` (v0.16 merged the two identical
/// structs, so every join executor serves both plan kinds). A
/// derived source (v0.9) carries its subplan in `derived`,
/// executed once against the empty outer row at
/// materialisation time (`root` unused).
#[cfg(feature = "query")]
type SourcePlan = crate::query::SubSource;

/// A v0.4 query plan: everything resolved at prepare time.
#[cfg(feature = "query")]
#[derive(Debug, Clone)]
pub(crate) struct QueryPlan {
    pub(crate) sources: AVec<SourcePlan>,
    pub(crate) items: AVec<RExpr>,
    pub(crate) filter: Option<RExpr>,
    pub(crate) group_by: AVec<RExpr>,
    pub(crate) having: Option<RExpr>,
    pub(crate) order_by: AVec<(RExpr, crate::sql::SortOrder)>,
    pub(crate) distinct: bool,
    /// LIMIT / OFFSET (v0.16: resolved expressions; see
    /// `SubPlan::limit`).
    pub(crate) limit: Option<RExpr>,
    pub(crate) offset: Option<RExpr>,
    pub(crate) has_agg: bool,
    width: usize,
    /// Compound tail (v0.9; see `SubPlan::compound`). When
    /// non-empty, `order_by` is empty, `comp_order` carries
    /// the compound ORDER BY, and `limit` / `offset` apply to
    /// the combined result. Only filled under `sql`.
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    pub(crate) compound: AVec<(crate::sql::CompoundOp, Box<QueryPlan>)>,
    /// A VALUES core's resolved rows (v0.9; see
    /// `SubPlan::values`).
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    pub(crate) values: AVec<AVec<RExpr>>,
    /// Compound ORDER BY (v0.9; see `SubPlan::comp_order`).
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    comp_order: AVec<(usize, crate::sql::SortOrder)>,
    /// See `SubPlan::comp_sub`.
    #[cfg(feature = "sql")]
    comp_sub: bool,
    /// The cores one flattened reader became (`SelectStmt::nest`).
    #[cfg(feature = "planner")]
    #[cfg_attr(not(feature = "explain"), allow(dead_code))]
    nest: AVec<(usize, usize)>,
    /// The pin's select number (v0.16, `explain`; `SubPlan::sel`).
    #[cfg(feature = "explain")]
    sel: u32,
    /// A core of a VALUES chain of one-row selects (v0.17, `explain`;
    /// `SubPlan::vchain`).
    #[cfg(feature = "explain")]
    vchain: bool,
}

#[cfg(feature = "sql")]
impl QueryPlan {
    /// A subquery's plan as a query plan, for `insert_live` and the
    /// bytecode VM's code generator (ADR 0005 Stage 2): the same
    /// sources, expressions and compound tails. What only a subquery
    /// has (its id, correlation, result column, recursion, shared
    /// materialization) stays with the `SubPlan`.
    #[cfg(feature = "vm")]
    pub(crate) fn of_sub(p: &crate::query::SubPlan) -> QueryPlan {
        QueryPlan::from_sub(p.clone())
    }

    /// `of_sub`, of a plan given up.
    pub(crate) fn from_sub(p: crate::query::SubPlan) -> QueryPlan {
        let width = p.width();
        #[cfg_attr(not(feature = "vm"), allow(unused_mut))]
        let mut compound = AVec::new();
        #[cfg(feature = "vm")]
        for (op, t) in p.compound {
            compound.push((op, Box::new(QueryPlan::from_sub(*t))));
        }
        QueryPlan {
            sources: p.sources,
            items: p.items,
            filter: p.filter,
            group_by: p.group_by,
            having: p.having,
            order_by: p.order_by,
            distinct: p.distinct,
            limit: p.limit,
            offset: p.offset,
            has_agg: p.has_agg,
            width,
            compound,
            values: p.values,
            comp_order: p.comp_order,
            comp_sub: p.comp_sub,
            #[cfg(feature = "planner")]
            nest: p.nest.clone(),
            #[cfg(feature = "explain")]
            sel: p.sel,
            #[cfg(feature = "explain")]
            vchain: p.vchain,
        }
    }

    /// The compound ORDER BY (`SubPlan::comp_order`).
    #[cfg(feature = "vm")]
    pub(crate) fn comp_order(&self) -> &[(usize, crate::sql::SortOrder)] {
        self.comp_order.as_slice()
    }
}

/// One compound member core's ORDER BY matching data (v0.16;
/// replaces v0.9's per-item `(qualifier, name)` keys): each
/// item's `AS` name (a VALUES core's `column1`, ...), its
/// resolved expression, and the core's own FROM scope. The
/// pin's `resolveCompoundOrderBy` tries each core left to
/// right: a bare name equal to an `AS` name matches that item;
/// otherwise the term resolves in the core's FROM scope alone
/// (no enclosing scopes, failures skip the core) and matches
/// the first item that is the same expression — so after
/// `a RIGHT JOIN b USING (id)` the term `id` is `b.id`, after a
/// FULL join `coalesce(a.id, b.id)`.
#[cfg(feature = "query")]
#[cfg_attr(not(feature = "sql"), allow(dead_code))]
struct CompKeys {
    names: AVec<Option<AVec<u8>>>,
    items: AVec<RExpr>,
    scope: crate::query::ScopeGroup,
    /// Each result column's collation, if it has one (v0.16;
    /// a VALUES core's first row): the compound's column
    /// collation is the leftmost core's that has one.
    colls: AVec<Option<crate::record::Coll>>,
}

#[cfg(feature = "sql")]
impl CompKeys {
    /// The item the term `e` matches in this core, if any: an `AS`
    /// name, else the item it resolves to.
    fn hit<E>(&self, e: &Expr, arena: &Arena) -> Option<usize> {
        if let Expr::Column {
            table: None, name, ..
        } = e
            && let name = handle_bytes(arena, *name)
            && let Some(i) = self
                .names
                .iter()
                .position(|n| n.as_ref().is_some_and(|n| eq_ci(n.as_slice(), name)))
        {
            return Some(i);
        }
        // (No subquery matches: the pin's NC_NoSelect.)
        let mut none = |_: &SelectStmt,
                        _: &crate::query::ScopeGroup,
                        _: &[crate::query::ScopeGroup]|
         -> Result<crate::query::SubPlan, E> { Err(Error::Unsupported) };
        let r = crate::query::resolve_lazy::<E>(e, arena, &self.scope, &mut none).ok()?;
        self.items.iter().position(|it| group_match(it, &r))
    }
}

/// The common planned body of one SELECT core (v0.16; see
/// `Connection::plan_core`): what `QueryPlan` and `SubPlan`
/// both carry.
#[cfg(feature = "query")]
struct CorePlan {
    sources: AVec<SourcePlan>,
    items: AVec<RExpr>,
    filter: Option<RExpr>,
    group_by: AVec<RExpr>,
    having: Option<RExpr>,
    order_by: AVec<(RExpr, crate::sql::SortOrder)>,
    limit: Option<RExpr>,
    offset: Option<RExpr>,
    has_agg: bool,
    /// Result names / affinities: what a subquery plan records
    /// (top-level queries do not keep them).
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    result_names: AVec<AVec<u8>>,
    /// `SubPlan::gen_slots`.
    #[cfg(feature = "json")]
    gen_slots: crate::jsub::GenSlots,
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    result_affs: AVec<Option<crate::record::Affinity>>,
    #[cfg_attr(not(feature = "sql"), allow(dead_code))]
    result_named: AVec<bool>,
    /// Compound ORDER BY matching data for this core.
    keys: CompKeys,
    /// The result names `result_col_names` gives, recorded before
    /// the flattener merged a subquery in (v0.17, `planner`;
    /// `SubPlan::view_names`).
    #[cfg(feature = "planner")]
    view_names: AVec<AVec<u8>>,
    /// `SubPlan::cols_in`.
    #[cfg(feature = "nested_from")]
    nest: AVec<crate::nested::Nest>,
}

/// Which clause a GROUP BY / HAVING / ORDER BY term belongs to
/// (v0.16): the pin's ordinal and alias rules differ per
/// clause (see `Connection::resolve_term`).
#[cfg(feature = "query")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermClause {
    Order,
    Group,
    Having,
}

/// `a AND b`, or `b` alone when there is no `a` (v0.16: join
/// constraint and hoisted ON-term conjunctions).
#[cfg(feature = "query")]
fn and_expr(a: Option<RExpr>, b: RExpr) -> RExpr {
    match a {
        None => b,
        Some(a) => RExpr::Binary(BinOp::And, Box::new(a), Box::new(b)),
    }
}

/// Resolve every joined source's USING / NATURAL columns
/// (v0.16, the pin's `sqlite3ProcessJoin`). For source `i`:
/// a NATURAL join's columns are its own columns (in its column
/// order) that some source on its left also has; a USING
/// column must exist in source `i` and in some source on its
/// left ("cannot join using column ... not present in both
/// tables" otherwise). Each column contributes `left = right`
/// to the source's join condition, where `left` is the
/// left-most source having the column — or, once the FROM
/// clause has a RIGHT / FULL join, `coalesce(...)` over every
/// left source having it, each of which (after the first) must
/// itself have it as a USING column ("ambiguous reference ...
/// in USING()" otherwise). Records the columns in the scope
/// (`SourceDesc::using`) for star expansion and unqualified
/// name resolution, and returns the per-source conditions.
#[cfg(feature = "query")]
fn plan_using<E>(
    from: &[crate::sql::FromSource],
    arena: &Arena,
    cur: &mut crate::query::ScopeGroup,
) -> Result<AVec<Option<RExpr>>, E> {
    let any_right = from.iter().any(|s| s.kind.pads_left());
    let mut conds = AVec::new();
    for (i, s) in from.iter().enumerate() {
        let mut names: AVec<AVec<u8>> = AVec::new();
        let mut cond: Option<RExpr> = None;
        {
            let (left, right) = cur.sources.as_slice().split_at(i.min(cur.sources.len()));
            let Some(src) = right.first() else {
                break;
            };
            if s.natural {
                for (ci, (c, _)) in src.columns.iter().enumerate() {
                    let on_left = |l: &crate::query::SourceDesc| {
                        l.column_index(c.as_slice())
                            .is_some_and(|k| !l.is_hidden(k))
                    };
                    if !src.is_hidden(ci) && left.iter().any(on_left) {
                        names.push(c.clone());
                    }
                }
            } else {
                for u in s.using.iter() {
                    names.push(copy_vec(handle_bytes(arena, *u)));
                }
            }
            let missing = Error::Schema {
                kind: SchemaKind::UsingColumnMissing,
            };
            for n in names.iter() {
                let n = n.as_slice();
                let Some(rc) = src.column_index(n) else {
                    return Err(
                        says!(@key Schema(SchemaKind::UsingColumnMissing), missing; arena, "cannot join using column {} - column not present in both tables", Nm(n)),
                    );
                };
                let rhs = src.column_ref(cur, i, rc);
                let mut sides = left
                    .iter()
                    .enumerate()
                    .filter_map(|(li, l)| l.column_index(n).map(|ci| (li, l, ci)));
                let Some((li, l, ci)) = sides.next() else {
                    return Err(
                        says!(@key Schema(SchemaKind::UsingColumnMissing), missing; arena, "cannot join using column {} - column not present in both tables", Nm(n)),
                    );
                };
                let mut lhs = l.column_ref(cur, li, ci);
                if any_right {
                    let mut all: AVec<RExpr> = AVec::new();
                    for (li, l, ci) in sides {
                        if !l.uses(n) {
                            return Err(Error::Schema {
                                kind: SchemaKind::AmbiguousColumn,
                            });
                        }
                        if all.is_empty() {
                            all.push(lhs.clone());
                        }
                        all.push(l.column_ref(cur, li, ci));
                    }
                    if !all.is_empty() {
                        lhs = RExpr::Scalar(crate::query::ScalarFn::Coalesce, all);
                    }
                }
                cond = Some(and_expr(
                    cond,
                    RExpr::Binary(BinOp::Eq, Box::new(lhs), Box::new(rhs)),
                ));
            }
        }
        if let Some(src) = cur.sources.as_mut_slice().get_mut(i) {
            src.using = names;
        }
        conds.push(cond);
    }
    Ok(conds)
}

/// ALTER TABLE ADD COLUMN's existing-row verification (v0.16):
/// the new definition's rules and its row layout.
#[cfg(feature = "query")]
#[derive(Debug, Clone)]
struct AlterVerify {
    rules: crate::rules::TableRules,
    defaults: AVec<OwnedValue>,
    affs: AVec<crate::record::Affinity>,
    not_null: AVec<bool>,
    rowid_alias: Option<usize>,
}

struct InsCol {
    affinity: crate::record::Affinity,
    default: OwnedValue,
    /// `NOT NULL` constraint on the column (v0.10).
    not_null: bool,
    /// A DEFAULT that reads connection state (`random()`,
    /// `last_insert_rowid()`, ...; v0.16 review fix, `sql`): its
    /// resolved expression and clock row, evaluated again for
    /// every row inserted — on the pin each row's DEFAULT sees the
    /// rowid the row before it inserted, and draws its own random
    /// value. `default` keeps the prepare-time value (which is
    /// where such a default's errors surface).
    #[cfg(feature = "sql")]
    per_row: Option<(RExpr, RowData)>,
    /// The default has the JSON subtype.
    #[cfg(feature = "json")]
    json: bool,
    /// How a NULL in this NOT NULL column resolves (v0.16, `sql`):
    /// the statement's action over the column's own clause.
    #[cfg(feature = "sql")]
    nn_act: ConflictAction,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Col(usize),
    Rowid,
}

/// A planned subquery compound tail plus its resolved
/// compound ORDER BY (v0.9).
#[cfg(feature = "sql")]
type SubCompoundParts = (
    AVec<(crate::sql::CompoundOp, Box<crate::query::SubPlan>)>,
    AVec<(usize, crate::sql::SortOrder)>,
);

/// A planned top-level compound tail plus its resolved
/// compound ORDER BY (v0.9).
#[cfg(feature = "query")]
type QueryCompoundParts = (
    AVec<(crate::sql::CompoundOp, Box<QueryPlan>)>,
    AVec<(usize, crate::sql::SortOrder)>,
);

/// A planned `ON CONFLICT` upsert clause (v0.7). The SET
/// expressions and the filter are resolved against the combined
/// scope (original row's scope group first, then an `excluded`
/// group holding the proposed row's values under the qualifier
/// `excluded`), so bare column names bind the original row —
/// SQLite's rule — and `excluded.<col>` reaches the proposal.
#[cfg(feature = "sql")]
#[derive(Debug)]
struct UpsertPlan {
    /// Arbitration target as resolved column targets: `None`
    /// arbitrates any uniqueness conflict; `Some(cols)` only a
    /// conflict on the rowid (cols == [Rowid]) or on a unique
    /// index whose key columns are exactly this set.
    target: Option<AVec<Target>>,
    /// Per-target-column explicit collations (v0.16), parallel
    /// to `target`: such a column arbitrates only an index key
    /// column of that collation.
    target_colls: AVec<Option<crate::record::Coll>>,
    /// The expression or partial index the target names (v0.16,
    /// `expr_index`: the pin's `sqlite3UpsertAnalyzeTarget` picks
    /// it in its index-list order): only that index's conflicts
    /// arbitrate. `None` for a rowid or plain-index target.
    #[cfg(feature = "expr_index")]
    target_root: Option<u32>,
    /// `DO UPDATE` when true; `DO NOTHING` when false (then
    /// `sets`/`filter` are empty / None).
    do_update: bool,
    sets: AVec<(Target, RExpr)>,
    filter: Option<RExpr>,
    /// The next clause of a chained upsert (v0.17, #45), in
    /// statement order.
    next: Option<alloc::rc::Rc<UpsertPlan>>,
}

#[cfg(feature = "sql")]
impl UpsertPlan {
    /// This clause and every clause chained after it (v0.17).
    fn chain(&self) -> impl Iterator<Item = &Self> {
        core::iter::successors(Some(self), |u| u.next.as_deref())
    }

    /// Whether this clause targets the rowid (the pin's IPK
    /// conflict target).
    fn targets_rowid(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|t| t.as_slice() == [Target::Rowid])
    }
}

/// Whether a SELECT fits the pre-v0.4 fast paths: one table,
/// `*` (alone) or plain unqualified columns, and no filter or a
/// `WHERE <col> = <literal>` filter.
fn select_is_simple(stmt: &SelectStmt) -> bool {
    if stmt.distinct
        || stmt.from.len() != 1
        || !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || !stmt.order_by.is_empty()
        || stmt.limit.is_some()
        || !stmt.compound.is_empty()
        || !stmt.values.is_empty()
        || stmt.from.as_slice()[0].derived.is_some()
    {
        return false;
    }
    if stmt.from.as_slice()[0].on.is_some() {
        return false;
    }
    // v0.16: `name(args)` is a table-valued function (or the
    // pin's "not a function"), for the general planner. So is an
    // INDEXED BY / NOT INDEXED source (v0.17 fix: this path never
    // looked the index up, so an index of another table, or none,
    // was accepted where the pin says "no such index").
    #[cfg(feature = "sql")]
    if stmt.from.as_slice()[0].args.is_some() || stmt.from.as_slice()[0].indexed.is_some() {
        return false;
    }
    let mut stars = 0usize;
    for it in stmt.items.iter() {
        match it {
            SelectItem::Star(_) => stars += 1,
            SelectItem::Expr(Expr::Column { table: None, .. }, None, _) => {}
            _ => return false,
        }
    }
    if stars > 0 && stmt.items.len() != 1 {
        return false;
    }
    match &stmt.filter {
        None => true,
        Some(Expr::Binary(BinOp::Eq, l, r)) => {
            matches!(l.as_ref(), Expr::Column { table: None, .. })
                && matches!(r.as_ref(), Expr::Literal(_))
        }
        _ => false,
    }
}

pub struct Connection<S: Storage> {
    pager: Pager<S>,
    catalog_arena: Arena,
    catalog: Catalog,
    /// The statistics the planner reads (v0.17, `planner`):
    /// loaded with the schema and by ANALYZE (`join::StatState`).
    #[cfg(feature = "planner")]
    stat: join::StatState,
    /// The next schema read follows this connection's own CREATE /
    /// DROP: the statistics held are kept (`load_stats`).
    #[cfg(feature = "planner")]
    stat_keep: bool,
    cfg: Config,
    /// An explicit `BEGIN` is open (v0.2). The pager transaction
    /// itself opens lazily at the first write, as in SQLite; while
    /// this flag is set, write statements do not autocommit.
    explicit_txn: bool,
    /// Cumulative subquery-plan executions on this connection
    /// (v0.13): one per `exec_subplan` call, including derived
    /// tables and INSERT ... SELECT sources. A diagnostic /
    /// test observable for the hoisting win — an uncorrelated
    /// expression subquery over N outer rows contributes 1,
    /// not N.
    #[cfg(feature = "sql")]
    sub_execs: usize,
    /// The marks of the JSON documents and full-text rows a
    /// streamed query held when it opened (v0.17, `sql`), while it
    /// has not finished: a statement dropped part-way leaves them,
    /// and the next top-level statement drops what they kept.
    #[cfg(feature = "sql")]
    stream_left: Option<(usize, usize)>,
    /// SubPlan node identity source (v0.13): every planned
    /// subquery node takes a unique id, which the executor's
    /// hoisting cache keys on. Ids only need uniqueness within
    /// one connection's statements, so this is a per-connection
    /// counter (a `Cell`, bumped from `&self` planning) rather
    /// than a global atomic: no engine statics, and no atomic
    /// read-modify-write, which targets such as Cortex-M0
    /// (`thumbv6m`) do not have.
    #[cfg(feature = "sql")]
    next_subplan_id: core::cell::Cell<usize>,
    /// The next SELECT core to plan is a member of a compound the
    /// executor merges (v0.16, `expr_index`): its access path is
    /// chosen for the merge key — every result column, ascending —
    /// as the pin plans a `multiSelectOrderBy` member.
    #[cfg(feature = "expr_index")]
    merge_core: core::cell::Cell<Option<MergeSpec>>,
    /// The output row estimate of the core just planned (v0.17,
    /// `planner`; the pin's `sqlite3WhereOutputRowCount`, what a FROM
    /// subquery's `nSelectRow` starts from): set by `plan_join` and
    /// `plan_accesses`, -1 when neither estimated it.
    #[cfg(feature = "planner")]
    plan_out: core::cell::Cell<i32>,
    /// The estimated runs of the loops around the core planned next
    /// (v0.17, `planner`; see `QLoop`).
    #[cfg(feature = "planner")]
    qloop: core::cell::Cell<QLoop>,
    /// The next SELECT core to plan is a FROM subquery the query
    /// flattener merges into its reader (v0.17, `planner`): it is
    /// planned without access paths or join order, which its reader
    /// plans for the merged sources (`session::flatten`).
    #[cfg(feature = "planner")]
    flat_raw: core::cell::Cell<bool>,
    /// The next `plan_from` call is a SELECT core's own (v0.17,
    /// `planner`), whose subqueries marked `FromSource::flat` it
    /// plans for flattening.
    #[cfg(feature = "planner")]
    flat_from: core::cell::Cell<bool>,
    /// Planning a SELECT that ALTER TABLE edits and never codes
    /// (v0.17 review fix, `sql`; `Connection::plan_uncoded`): its FROM
    /// subqueries' column collations are not looked up either.
    #[cfg(feature = "sql")]
    uncoded: core::cell::Cell<bool>,
    /// PRAGMA table_list is finding a view's columns (v0.17 review
    /// fix: a view over `pragma_table_list` listed itself without end).
    #[cfg(feature = "sql")]
    listing: core::cell::Cell<bool>,
    /// A `pragma_*` function's PRAGMA is running inside a statement
    /// (leaf `pragma_tables`): it is part of that statement, as a
    /// trigger program's statements are.
    #[cfg(feature = "pragma_tables")]
    prag_nest: bool,
    /// The recursive CTEs whose recursive SELECTs are being
    /// planned (v0.16, `sql`): each one's id and column shape,
    /// which its recursive reference takes (`plan_rec_ref`). A
    /// `Cell` taken and put back around each use, for `&self`
    /// planning.
    #[cfg(feature = "sql")]
    rec_scope: core::cell::Cell<AVec<cte::RecShape>>,
    /// The connection state the evaluator reads (v0.16): the
    /// pin's last-insert rowid, change counters and random
    /// stream (`query::Env`; empty without `sql`).
    #[cfg(feature = "query")]
    env: crate::query::Env,
    /// The PRAGMA flags (v0.16, `sql`).
    #[cfg(feature = "sql")]
    prag: pragma::PragState,
    /// The reference trace of a running ALTER TABLE (v0.16, `sql`;
    /// `query::AlterTrace`): set while it plans the schema's views.
    #[cfg(feature = "sql")]
    alter_trace: Option<alloc::rc::Rc<core::cell::RefCell<crate::query::AlterTrace>>>,
    /// The connection's TEMP database (v0.16, `sql`; `session::temp`),
    /// created on first use, never written to the file.
    #[cfg(feature = "sql")]
    temp: Option<Box<Connection<crate::storage::MemStorage>>>,
    /// This connection is another's TEMP database (v0.16, `sql`).
    #[cfg(feature = "sql")]
    is_temp: bool,
    /// The running trigger programs (v0.16, `triggers`).
    #[cfg(feature = "triggers")]
    trig: trigger::TrigState,
    /// The foreign-key violation counters and action programs
    /// (v0.16, `foreign_keys`).
    #[cfg(feature = "foreign_keys")]
    fk: fkey::FkState,
    /// `Collations::changes` when the catalog was built: the columns in
    /// it name the application's collations (`functions`).
    #[cfg(feature = "functions")]
    colls_seen: u32,
    /// The attached databases, in attach order (v0.16, `attach`;
    /// `session::attach`).
    #[cfg(feature = "attach")]
    attached: AVec<attach::Attached<S>>,
    /// This connection is an attached database of another, by this
    /// name (v0.16, `attach`).
    #[cfg(feature = "attach")]
    alias: Option<AVec<u8>>,
    /// This database's number among those a TEMP trigger may be on
    /// (v0.17, #96): 0 main (and the TEMP one), an attached one's its
    /// own for good; and the last one given out.
    #[cfg(feature = "temp_triggers")]
    db_id: u32,
    #[cfg(feature = "temp_triggers")]
    last_db_id: u32,
    /// This attached database runs a statement in main's place
    /// (v0.17, #96; `trigger::xdb`).
    #[cfg(feature = "temp_triggers")]
    rot: Option<Box<trigger::xdb::Rot<S>>>,
    /// Where this TEMP database, running a statement, reaches main
    /// (v0.17, #96; `trigger::xdb`).
    #[cfg(feature = "temp_triggers")]
    host: Option<alloc::rc::Rc<trigger::xdb::Mailbox<S>>>,
    /// Where ATTACH gets storage (v0.16, `attach`;
    /// `Connection::set_attach_hook`).
    #[cfg(feature = "attach")]
    attach_hook: Option<attach::AttachHook<S>>,
    /// The tables of other databases the current statement reads
    /// (v0.16, `attach`; `attach::ExtTab`).
    #[cfg(feature = "attach")]
    ext: core::cell::RefCell<AVec<attach::ExtTab>>,
    /// The databases of `ext`'s tables, lent to this attached or TEMP
    /// database for the statement it runs (v0.17, `attach_index`;
    /// `session::far`).
    #[cfg(feature = "attach_index")]
    far: AVec<far::Far>,
    /// The fts5 tables written in the open transaction: their
    /// pending terms and totals (v0.16, `fts5`).
    #[cfg(feature = "fts5")]
    fts: AVec<fts5::FtState>,
    /// Rows counted by fts5 tables' last writes and not yet flushed
    /// (the pin's `nPendingRow` outlives a commit that flushed
    /// nothing, and so counts into the next segment's `nEntry`).
    #[cfg(feature = "fts5")]
    fts_rows: AVec<(AVec<u8>, u64)>,
    /// A statement here opened a statement journal, which flushes the
    /// pending terms of every database's tables (`fts_spread`).
    #[cfg(all(feature = "vtab_db", feature = "fts5"))]
    fts_opened: bool,
    /// `fts5_schema_reset` ran here and not yet on the other databases.
    #[cfg(all(feature = "vtab_db", any(feature = "fts5_delete", feature = "fts4")))]
    fts_reset: bool,
    /// Per fts5 table, the `version` the running statement holds (the
    /// pin's `Fts5Config::iVersion`, loaded when the statement starts:
    /// a `delete-all` writes 4 under it; v0.17, `fts5_delete`).
    #[cfg(feature = "fts5_delete")]
    fts_ver: AVec<(AVec<u8>, i64)>,
    /// Per fts5 table, the `secure-delete` setting the connection last
    /// held (`bSecureDelete` has no default a config reload restores:
    /// with no `secure-delete` row, a rolled-back setting stays).
    #[cfg(feature = "fts5_delete")]
    fts_sd: AVec<(AVec<u8>, bool)>,
    /// Per fts3 / fts4 table, its `automerge` setting once read
    /// (`Fts3Table::nAutoincrmerge`).
    #[cfg(feature = "fts4")]
    ft3_auto: AVec<(AVec<u8>, i64)>,
    /// The last dropped statement's arena, when it stayed in its
    /// first chunk: the next `prepare` takes it instead of allocating
    /// (and zeroing) a new chunk (`HomedArena`).
    spare_arena: crate::arena::ArenaSlot,
}

impl<S: Storage> Connection<S> {
    /// The parser limits of this connection's statements: the TEMP
    /// database's triggers may write schema-qualified tables (v0.17,
    /// #57; `Limits::temp_trigger`).
    #[inline]
    pub(super) fn lim(&self) -> crate::sql::parser::Limits {
        #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
        let mut l = self.cfg.limits();
        #[cfg(feature = "temp_triggers")]
        {
            l.temp_trigger = self.is_temp || self.trig.scratch.is_some();
            l.in_trig = self.in_trigger();
        }
        l
    }

    /// Open (creating if empty) a database on `storage`, recovering
    /// any hot journal, and build the schema catalog.
    pub async fn open(storage: S, cfg: Config) -> Result<Connection<S>, S::Error> {
        let txn_arena = Arena::new(Scope::Transaction, cfg.txn_init, cfg.txn_max);
        let (pager, _is_new) = Pager::open(
            storage,
            cfg.cache_pages,
            cfg.create_page_size,
            cfg.nonce_seed,
            txn_arena,
        )
        .await?;
        let catalog_arena = Arena::new(Scope::Catalog, cfg.catalog_init, cfg.catalog_max);
        #[cfg(feature = "query")]
        let seed = cfg.nonce_seed;
        let mut conn = Connection {
            pager,
            catalog_arena,
            catalog: Catalog::empty(u32::MAX),
            #[cfg(feature = "planner")]
            stat: join::StatState::default(),
            #[cfg(feature = "planner")]
            stat_keep: false,
            cfg,
            explicit_txn: false,
            #[cfg(feature = "sql")]
            sub_execs: 0,
            #[cfg(feature = "sql")]
            stream_left: None,
            #[cfg(feature = "sql")]
            next_subplan_id: core::cell::Cell::new(1),
            #[cfg(feature = "expr_index")]
            merge_core: core::cell::Cell::new(None),
            #[cfg(feature = "planner")]
            plan_out: core::cell::Cell::new(-1),
            #[cfg(feature = "planner")]
            qloop: core::cell::Cell::new(QLoop::NONE),
            #[cfg(feature = "planner")]
            flat_raw: core::cell::Cell::new(false),
            #[cfg(feature = "planner")]
            flat_from: core::cell::Cell::new(false),
            #[cfg(feature = "sql")]
            uncoded: core::cell::Cell::new(false),
            #[cfg(feature = "sql")]
            listing: core::cell::Cell::new(false),
            #[cfg(feature = "pragma_tables")]
            prag_nest: false,
            #[cfg(feature = "sql")]
            rec_scope: core::cell::Cell::new(AVec::new()),
            #[cfg(feature = "query")]
            env: crate::query::Env::new(seed),
            #[cfg(feature = "sql")]
            prag: pragma::PragState::new(),
            #[cfg(feature = "sql")]
            alter_trace: None,
            #[cfg(feature = "sql")]
            temp: None,
            #[cfg(feature = "sql")]
            is_temp: false,
            #[cfg(feature = "triggers")]
            trig: trigger::TrigState::default(),
            #[cfg(feature = "foreign_keys")]
            fk: fkey::FkState::default(),
            #[cfg(feature = "functions")]
            colls_seen: 0,
            #[cfg(feature = "attach")]
            attached: AVec::new(),
            #[cfg(feature = "attach")]
            alias: None,
            #[cfg(feature = "temp_triggers")]
            db_id: 0,
            #[cfg(feature = "temp_triggers")]
            last_db_id: 0,
            #[cfg(feature = "temp_triggers")]
            rot: None,
            #[cfg(feature = "temp_triggers")]
            host: None,
            #[cfg(feature = "attach")]
            attach_hook: None,
            #[cfg(feature = "attach")]
            ext: core::cell::RefCell::new(AVec::new()),
            #[cfg(feature = "attach_index")]
            far: AVec::new(),
            #[cfg(feature = "fts5")]
            fts: AVec::new(),
            #[cfg(feature = "fts5")]
            fts_rows: AVec::new(),
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            fts_opened: false,
            #[cfg(all(feature = "vtab_db", any(feature = "fts5_delete", feature = "fts4")))]
            fts_reset: false,
            #[cfg(feature = "fts5_delete")]
            fts_ver: AVec::new(),
            #[cfg(feature = "fts5_delete")]
            fts_sd: AVec::new(),
            #[cfg(feature = "fts4")]
            ft3_auto: AVec::new(),
            spare_arena: crate::arena::ArenaSlot::default(),
        };
        #[cfg(feature = "utf16")]
        conn.set_text_enc(conn.pager.text_enc());
        #[cfg(feature = "datetime")]
        {
            conn.env.clock = conn.cfg.clock;
            conn.env.tz = conn.cfg.tz_offset;
        }
        // (A locked file opens too: its schema is read by the first
        // statement that gets in.)
        #[cfg(feature = "locking")]
        if conn.pager.shared() {
            return match crate::pager::share::boxed(conn.look()).await {
                Ok(()) | Err(Error::DatabaseBusy) => Ok(conn),
                Err(e) => Err(e),
            };
        }
        conn.rebuild_catalog().await?;
        Ok(conn)
    }

    /// Set the connection's text encoding (v0.16, `utf16`): the
    /// pager's (what records are stored as) and the evaluator's.
    #[cfg(feature = "utf16")]
    pub(crate) fn set_text_enc(&mut self, enc: crate::record::TextEnc) {
        self.pager.set_text_enc(enc);
        self.env.enc.set(enc);
    }

    async fn rebuild_catalog(&mut self) -> Result<(), S::Error> {
        self.catalog_arena.reset();
        // With `sql` a statement may rebuild mid-way and then roll
        // the file back to the cookie the old catalog was built
        // from: a failed build must not leave that catalog (its
        // arena is gone) looking current, so it is replaced by an
        // empty one the next prepare rebuilds.
        #[cfg(feature = "sql")]
        {
            self.catalog = Catalog::empty(self.pager.schema_cookie().wrapping_add(1));
        }
        let lim = self.lim();
        #[cfg(feature = "functions")]
        let changes = self.env.notes.collations.changes();
        self.catalog = build_catalog(
            &mut self.pager,
            &self.catalog_arena,
            lim,
            #[cfg(feature = "functions")]
            &self.env.notes,
        )
        .await?;
        #[cfg(feature = "functions")]
        {
            self.colls_seen = changes;
        }
        // The TEMP database's triggers that reach other databases
        // (v0.17, #57 / #96).
        #[cfg(feature = "temp_triggers")]
        if self.is_temp {
            self.mark_foreign();
        }
        #[cfg(feature = "without_rowid")]
        {
            let (t, i) = crate::wr::layouts(&self.catalog, &self.catalog_arena);
            self.pager.wr.set_layout(t, i);
        }
        // (Boxed: its cursor stays off the stack of every statement
        // that reloads the schema.)
        #[cfg(feature = "planner")]
        {
            let keep = core::mem::take(&mut self.stat_keep);
            alloc::boxed::Box::pin(self.load_stats(keep)).await?;
        }
        Ok(())
    }

    /// The pin's `sqlite3_errmsg()` (v0.17, #54, `sql`): the full
    /// message of the error the last [`prepare`](Self::prepare) or
    /// [`Statement::step`] on this connection returned, with the
    /// object it names where the pin's does (`no such table: t`,
    /// `UNIQUE constraint failed: t.a`, `table t already exists`), or
    /// `not an error` when that call succeeded. Where hipp does not
    /// know the name it is the error's own message
    /// ([`Error::message_in`] over the statement's text).
    #[cfg(feature = "sql")]
    pub fn error_message(&self) -> alloc::string::String {
        let m = self.env.notes.message();
        // (The text of the default limit: `set_depth_limits` moves it.)
        match m.strip_suffix("(maximum depth 1000)") {
            Some(head) if head == "Expression tree is too large " => {
                alloc::format!("{head}(maximum depth {})", self.cfg.max_expr_depth)
            }
            _ => m,
        }
    }

    /// The byte offset in the prepared SQL that the pin's
    /// `sqlite3_error_offset()` reports for the last call's error,
    /// where hipp knows it (v0.17, #54, `sql`): a parse error's token,
    /// or the name of a function or column `prepare` could not resolve
    /// (`no such function: f`, `no such column: t.b`, `ambiguous
    /// column name: a`, `wrong number of arguments to function f()`).
    /// `None` otherwise. For a parse error,
    /// [`Error::error_offset`] gives the same offset from the error.
    #[cfg(feature = "sql")]
    #[must_use]
    pub fn error_offset(&self) -> Option<usize> {
        self.env.notes.offset()
    }

    /// Prepare one statement (§5.6 grammar). A stale schema
    /// cookie forces a catalog rebuild first (§5.5); a commit left
    /// mid-flight by a dropped future must be resumed or rolled
    /// back before anything new is prepared (§5.1.1).
    ///
    /// With feature `params` the SQL may hold parameters (`?`,
    /// `?NNN`, `:name`, `@name`, `$name`), NULL until bound with
    /// `Statement::bind_*`. Such a statement is planned for its
    /// unbound state here; an error a binding could change (a
    /// value error of a constant row, say) is deferred to the
    /// first `step`, which plans with the values bound by then.
    pub async fn prepare(&mut self, sql: &str) -> Result<Statement<'_, S>, S::Error> {
        // The connection keeps what this call fails with (v0.17, #54):
        // `kept!` records an error on its way out. (Inline rather than
        // a wrapper future, which costs the profiles without `sql`.)
        #[cfg(feature = "sql")]
        let notes = self.env.notes.clone();
        #[cfg(feature = "sql")]
        notes.begin();
        #[cfg(feature = "sql")]
        macro_rules! kept {
            ($r:expr) => {{
                let r = $r;
                if let Err(e) = &r {
                    notes.fail(e, sql.as_bytes());
                }
                r
            }};
        }
        #[cfg(not(feature = "sql"))]
        macro_rules! kept {
            ($r:expr) => {
                $r
            };
        }
        if self.pager.in_commit() {
            return kept!(Err(Error::OperationInFlight));
        }
        // Plain `EXPLAIN <statement>` (unit `vm_rest`): the program's
        // listing.
        #[cfg(all(feature = "explain", feature = "vm"))]
        if let Err(Error::Parse {
            offset,
            kind: crate::error::ParseKind::ExplainBytecode,
        }) = eqp::query_plan_prefix::<S::Error>(sql.as_bytes())
        {
            let p: Prep<'_, '_, S> = Box::pin(self.prepare_bytecode(sql, offset.saturating_add(7)));
            return kept!(p.await);
        }
        // `EXPLAIN QUERY PLAN <statement>` (v0.16, `explain`).
        #[cfg(feature = "explain")]
        if let Some(at) = kept!(eqp::query_plan_prefix::<S::Error>(sql.as_bytes()))? {
            let eqp: Prep<'_, '_, S> = Box::pin(self.prepare_eqp(sql, at));
            return kept!(eqp.await);
        }
        // A new statement reads the clock afresh (v0.16, `datetime`).
        // (v0.17, #57: a TEMP trigger program's statement, prepared
        // while the statement that fired it runs, shares its clock,
        // its rows' handles and the other databases' tables it read.)
        #[cfg(feature = "temp_triggers")]
        let nested = self.in_trigger();
        #[cfg(not(feature = "temp_triggers"))]
        #[allow(unused_variables)]
        let nested = false;
        #[cfg(feature = "pragma_tables")]
        let nested = nested || self.prag_nest;
        #[cfg(feature = "datetime")]
        let clock_id = if nested {
            self.env.now_owner.get()
        } else {
            self.env.claim_clock()
        };
        // What other connections did to the schema meanwhile.
        #[cfg(feature = "locking")]
        let blind = self.any_shared() && {
            let blind = self.needs_no_look(sql.as_bytes());
            if !blind {
                kept!(crate::pager::share::boxed(self.look()).await)?;
            }
            blind
        };
        #[cfg(not(feature = "locking"))]
        let blind = false;
        if !blind && self.pager.schema_cookie() != self.catalog.cookie {
            kept!(self.rebuild_catalog().await)?;
        }
        #[cfg(feature = "functions")]
        if !blind && self.env.notes.collations.changes() != 0 {
            kept!(self.refresh_collations().await)?;
        }
        // A new statement's rows take new handles (v0.16).
        #[cfg(feature = "without_rowid")]
        if !nested {
            self.pager.wr.clear_handles();
            if let Some(t) = self.temp.as_mut() {
                t.pager.wr.clear_handles();
            }
            // (v0.17: main's statements bind handles in an attached
            // database's pager too, reading its WITHOUT ROWID tables.)
            #[cfg(feature = "attach")]
            for a in self.attached.as_mut_slice() {
                a.conn.pager.wr.clear_handles();
            }
        }
        #[cfg_attr(not(feature = "sql"), allow(unused_mut))]
        let mut arena = crate::arena::HomedArena::take_or_new(
            &self.spare_arena,
            Scope::Statement,
            self.cfg.stmt_init,
            self.cfg.stmt_max,
            sql.len(),
        );
        #[cfg(feature = "sql")]
        arena.set_notes(&self.env.notes);
        // The original statement text, retained for CREATE TABLE:
        // it is what lands in `sqlite_schema.sql` (§5.5).
        let sql_text = kept!(arena.alloc_copy_handle(sql.as_bytes()).map_err(Error::from))?;
        // Names are handles into that copy: an error placed at one
        // gets its offset (v0.17, #54; `Connection::error_offset`).
        #[cfg(feature = "sql")]
        notes.set_base(handle_bytes(&arena, sql_text));
        #[cfg(feature = "functions")]
        {
            notes.set_temp(self.is_temp);
            notes.set_own(&[]);
        }
        // Every lexer reads that copy, so a name or string literal is a
        // handle into it, not a copy of its own (v0.17 review fix,
        // `Arena::handle_or_copy`).
        #[cfg(feature = "query")]
        let text = arena
            .slice_at(sql_text.pos as usize, sql_text.len as usize)
            .unwrap_or(sql.as_bytes());
        #[cfg(not(feature = "query"))]
        let text = sql.as_bytes();
        // The statement is lexed once: the routers read its tokens
        // and, when it stays on main as written, the parse takes them.
        // Lexed before `mark`, so the rewinds below keep them.
        #[cfg(all(feature = "sql", feature = "params"))]
        let mut lexed = Some(crate::sql::parser::lex_statement::<S::Error>(text, &arena));
        #[cfg(all(feature = "sql", feature = "params"))]
        let pre_toks = lexed
            .as_ref()
            .and_then(|l| l.as_ref().ok())
            .map(|l| l.toks.as_slice());
        #[cfg(all(feature = "sql", not(feature = "params")))]
        let pre = crate::sql::parser::tokens::<S::Error>(text, &arena);
        #[cfg(all(feature = "sql", not(feature = "params")))]
        let pre_toks = pre.as_ref().ok().map(|t| t.as_slice());
        #[cfg(feature = "temp_triggers")]
        self.note_returning(pre_toks, &arena);
        // (A statement routed to another database runs there as a text
        // of its own; `text` places its names.)
        #[cfg(feature = "error_text")]
        macro_rules! routed {
            ($r:expr) => {{
                notes.set_outer(Some(text));
                let r = $r;
                notes.set_outer(None);
                r
            }};
        }
        #[cfg(all(feature = "sql", not(feature = "error_text")))]
        macro_rules! routed {
            ($r:expr) => {
                $r
            };
        }
        // The routers' token copies are dead once a statement stays on
        // main (v0.17: the parse below copies its names again, so a
        // long VALUES list paid for each name three times).
        #[cfg(feature = "sql")]
        let mark = arena.checkpoint();
        // v0.16: a statement on the TEMP database runs there.
        #[cfg(feature = "sql")]
        // (A statement reading TEMP views over main tables runs on
        // main as the text `MainAs` gives.)
        let mut main_as = None;
        // v0.16 (`attach`): a statement naming an attached database
        // is routed first (`session::attach`); the tables of other
        // databases the last one read are forgotten.
        #[cfg(feature = "attach")]
        if self.alias.is_none() && !self.is_temp && !nested {
            self.ext.borrow_mut().clear();
            // (A routed statement dropped part-way leaves its own.)
            #[cfg(feature = "attach_index")]
            if let Some(c) = self.temp.as_deref_mut() {
                far::give_back(c);
            }
            #[cfg(feature = "attach_index")]
            for a in self.attached.as_mut_slice().iter_mut() {
                far::give_back(&mut a.conn);
            }
        }
        #[cfg(feature = "attach")]
        let (att_plan, temp_route) = match kept!(self.route_attach(text, pre_toks, &arena))? {
            None => {
                arena.rewind(mark);
                (None, kept!(self.route_lexed(text, pre_toks, &arena))?)
            }
            Some(attach::AttRoute::Main) => (None, temp::Route::Main),
            Some(attach::AttRoute::Temp(r)) => (None, r),
            Some(attach::AttRoute::On(on)) => (
                Some(kept!(routed!(self.prepare_att(*on).await))?),
                temp::Route::Main,
            ),
            Some(attach::AttRoute::Nothing) => {
                (Some(Plan::Maint(maint::Maint::Nothing)), temp::Route::Main)
            }
        };
        #[cfg(all(feature = "sql", not(feature = "attach")))]
        let temp_route = kept!(self.route_lexed(text, pre_toks, &arena))?;
        #[cfg(feature = "sql")]
        let routed = match temp_route {
            #[cfg(feature = "attach")]
            temp::Route::Main if att_plan.is_some() => att_plan,
            temp::Route::Main => None,
            temp::Route::MainAs(text) => {
                main_as = Some(text);
                None
            }
            temp::Route::Temp(sub) => Some(kept!(routed!(self.prepare_temp(sub, &arena).await))?),
            temp::Route::TempFed(f) => Some(kept!(self.prepare_temp_fed(*f, &arena).await)?),
        };
        #[cfg(feature = "sql")]
        if routed.is_none() {
            arena.rewind(mark);
        }
        #[cfg(feature = "sql")]
        let main_text = match &main_as {
            None => text,
            // (In the arena, so that its names are handles into it.)
            #[cfg(feature = "functions")]
            Some(t) => {
                let h = kept!(arena.alloc_copy_handle(t.as_slice()).map_err(Error::from))?;
                let t = handle_bytes(&arena, h);
                notes.set_own(t);
                t
            }
            #[cfg(not(feature = "functions"))]
            Some(t) => t.as_slice(),
        };
        #[cfg(not(feature = "sql"))]
        let main_text = text;
        #[cfg(not(feature = "sql"))]
        let routed: Option<()> = None;
        #[cfg(not(feature = "params"))]
        let (ast, plan) = match routed {
            #[cfg(feature = "sql")]
            Some(p) => (Ast::Begin, p),
            _ => {
                #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
                let mut ast = kept!(crate::sql::parse::<S::Error>(main_text, &arena, self.lim()))?;
                #[cfg(feature = "temp_triggers")]
                kept!(self.bind_nested(&mut ast, &arena))?;
                let plan = kept!(self.plan(&arena, &ast))?;
                (ast, plan)
            }
        };
        #[cfg(feature = "params")]
        let (ast, plan, binds) = match routed {
            #[cfg(feature = "sql")]
            Some(p) => {
                let t = match &p {
                    Plan::Temp { sql: t, .. } => t.as_slice(),
                    #[cfg(feature = "attach")]
                    Plan::Att(a) => a.sql.as_slice(),
                    #[cfg(feature = "attach")]
                    Plan::Maint(_) => &b"SELECT 1"[..],
                    _ => return kept!(Err(Error::Unsupported)),
                };
                // (The other database's statement: a TEMP trigger's
                // body may write qualified tables, v0.17, #57.)
                #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
                let mut lim = self.lim();
                #[cfg(feature = "temp_triggers")]
                {
                    lim.temp_trigger = true;
                }
                let (_, table) = kept!(crate::sql::parse_params::<S::Error>(t, &arena, lim))?;
                let mut values = AVec::new();
                for _ in 0..table.count {
                    values.push(OwnedValue::Null);
                }
                let binds = Binds {
                    values,
                    table,
                    src: None,
                    plan_ckpt: arena.checkpoint(),
                    stale: false,
                    started: false,
                };
                (Ast::Begin, p, binds)
            }
            _ => {
                // The tokens lexed above, when they are `main_text`'s.
                #[cfg(feature = "sql")]
                let lexed = if main_as.is_none() {
                    lexed.take()
                } else {
                    None
                };
                #[cfg(not(feature = "sql"))]
                let lexed = None;
                kept!(self.prepare_params(main_text, lexed, &arena))?
            }
        };
        // The programs across databases a write may run resolve when
        // it is prepared, as on the pin (v0.17, #57).
        #[cfg(feature = "temp_triggers")]
        if !nested && self.main_db() {
            #[cfg(feature = "pragma_tables")]
            let place = self.env.notes.place();
            let v: core::pin::Pin<
                Box<dyn core::future::Future<Output = Result<(), S::Error>> + '_>,
            > = Box::pin(self.validate_nest(&ast, &plan, &arena));
            kept!(v.await)?;
            // (This statement's text is the one its names are in.)
            #[cfg(feature = "pragma_tables")]
            self.env.notes.set_place(place);
        }
        let row_ckpt = arena.checkpoint();
        Ok(Statement {
            #[cfg(feature = "datetime")]
            clock_id,
            #[cfg(feature = "params")]
            binds,
            conn: self,
            arena,
            sql_text,
            #[cfg(feature = "sql")]
            col_meta: core::cell::OnceCell::new(),
            ast,
            plan,
            phase: Phase::Fresh,
            cursor: None,
            row_buf: AVec::new(),
            current: AVec::new(),
            current_rowid: None,
            row_ckpt,
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_rowids: AVec::new(),
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_pos: 0,
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_loaded: false,
            #[cfg(feature = "query")]
            query_rows: AVec::new(),
            #[cfg(feature = "query")]
            query_rowids: AVec::new(),
            #[cfg(feature = "query")]
            query_pos: 0,
            #[cfg(feature = "query")]
            query_loaded: false,
            #[cfg(feature = "sql")]
            stream: None,
            #[cfg(feature = "sql")]
            query_err: None,
            #[cfg(feature = "sql")]
            hoist: AVec::new(),
            #[cfg(feature = "sql")]
            dest: 0,
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            ret_hoist: AVec::new(),
            #[cfg(feature = "sql")]
            ret_rows: AVec::new(),
            #[cfg(feature = "sql")]
            ret_rowids: AVec::new(),
            #[cfg(feature = "sql")]
            subs: crate::query::Subs::default(),
            #[cfg(feature = "sql")]
            ret_pos: 0,
            #[cfg(feature = "sql")]
            ret_loaded: false,
            #[cfg(feature = "pragma_settings")]
            count: (0, false),
            #[cfg(feature = "sql")]
            deferred: None,
            #[cfg(feature = "sql")]
            rec_rows: AVec::new(),
            #[cfg(feature = "sql")]
            mats: AVec::new(),
            #[cfg(feature = "sql")]
            stmt_sp: None,
            #[cfg(feature = "sql")]
            upsert_failed: false,
            #[cfg(feature = "fts5")]
            fts_kept: false,
            #[cfg(feature = "sql")]
            fail_act: core::cell::Cell::new(None),
            #[cfg(feature = "temp_triggers")]
            ahead: core::cell::Cell::new(None),
            #[cfg(feature = "sql")]
            autoinc: None,
            #[cfg(feature = "sql")]
            kept: AVec::new(),
            #[cfg(feature = "triggers")]
            trig: None,
            #[cfg(feature = "foreign_keys")]
            fk: None,
            #[cfg(feature = "foreign_keys")]
            fk_del: None,
            #[cfg(feature = "foreign_keys")]
            fk_skip: [None; 2],
            #[cfg(feature = "vm")]
            vm: None,
            #[cfg(feature = "locking")]
            guards: AVec::new(),
        })
    }

    /// Prepare `EXPLAIN QUERY PLAN <statement>` (v0.16, `explain`):
    /// the statement from byte `at` of `sql` is prepared, described
    /// (`session::eqp`) and never run. Its errors are this
    /// statement's, at their offsets in `sql`.
    #[cfg(feature = "explain")]
    async fn prepare_eqp(&mut self, sql: &str, at: usize) -> Result<Statement<'_, S>, S::Error> {
        let rest = sql.get(at..).unwrap_or("");
        if eqp::query_plan_prefix::<S::Error>(rest.as_bytes())?.is_some() {
            return Err(Error::Parse {
                offset: at,
                kind: crate::error::ParseKind::UnexpectedToken,
            });
        }
        let prep: Prep<'_, '_, S> = Box::pin(self.prepare(rest));
        let mut st = prep.await.map_err(|e| match e {
            Error::Parse { offset, kind } => Error::Parse {
                offset: offset.saturating_add(at),
                kind,
            },
            e => e,
        })?;
        // Of an empty statement, a syntax error (v0.17).
        if matches!(st.ast, Ast::Empty) {
            return Err(Error::Parse {
                offset: sql.len(),
                kind: crate::error::ParseKind::UnexpectedEof,
            });
        }
        #[allow(unused_mut)]
        let mut rows = st.eqp_rows().await?;
        #[cfg(feature = "attach")]
        let temp_att = matches!(&st.plan, Plan::Att(p) if p.db == attach::TEMP_DB);
        #[cfg(not(feature = "attach"))]
        let temp_att = false;
        if matches!(st.plan, Plan::Temp { feed: None, .. }) || temp_att {
            eqp::requalify::<S::Error>(&mut rows, rest.as_bytes(), b"temp", true, &st.arena);
        }
        #[cfg(feature = "attach")]
        if let Plan::Att(p) = &st.plan
            && let Some(a) = st.conn.attached.as_slice().get(p.db)
        {
            eqp::requalify::<S::Error>(
                &mut rows,
                rest.as_bytes(),
                a.name.as_slice(),
                false,
                &st.arena,
            );
        }
        // (A routed statement's own kind, for `step_explain`.)
        let routed = matches!(st.plan, Plan::Temp { .. });
        #[cfg(feature = "attach")]
        let routed = routed || matches!(st.plan, Plan::Att(_));
        if routed {
            #[cfg(feature = "params")]
            let ast =
                crate::sql::parse_params::<S::Error>(rest.as_bytes(), &st.arena, st.conn.lim())
                    .map(|a| a.0);
            #[cfg(not(feature = "params"))]
            let ast = crate::sql::parse::<S::Error>(rest.as_bytes(), &st.arena, st.conn.lim());
            if let Ok(ast) = ast {
                st.ast = ast;
            }
        }
        st.plan = Plan::Explain(rows);
        #[cfg(feature = "params")]
        {
            st.binds.stale = false;
        }
        Ok(st)
    }

    /// Prepare a statement routed to the TEMP database (v0.16,
    /// `sql`): prepared there once now, so its errors are prepare
    /// errors as on the pin, and again when it runs.
    #[cfg(feature = "sql")]
    async fn prepare_temp(&mut self, text: AVec<u8>, _arena: &Arena) -> Result<Plan, S::Error> {
        let Ok(t) = core::str::from_utf8(text.as_slice()) else {
            return Err(Error::Unsupported);
        };
        // A TEMP trigger's statement is prepared as one there too
        // (v0.17, #57).
        #[cfg(feature = "temp_triggers")]
        let (nest, on) = (self.xdb_nest(), self.trig.create_on.take());
        let c = self.temp_conn().await?;
        #[cfg(feature = "temp_triggers")]
        c.trig.create_on.set(on);
        #[cfg(feature = "temp_triggers")]
        if self.temp_main_fn(text.as_slice()) {
            // (Beside main, which computes its table-valued functions.)
            let own = alloc::string::String::from(t);
            let link = far::Link::default();
            let f: core::pin::Pin<Box<dyn core::future::Future<Output = _> + '_>> =
                Box::pin(trigger::xdb::on_temp(self, link, |c| {
                    Box::pin(async move { temp::width_of(c, &own, nest).await })
                }));
            let (width, lost) = f.await?;
            let width = width.map_err(|e| lost.unwrap_or(temp::mem_err(e)))?;
            return Ok(Plan::Temp {
                sql: text,
                width,
                on,
                feed: None,
            });
        }
        #[cfg(feature = "temp_triggers")]
        let c = self.temp_conn().await?;
        #[cfg(feature = "temp_triggers")]
        let e = nest.map(|n| trigger::xdb::xdb_enter(c, n, None));
        let prep: core::pin::Pin<
            Box<
                dyn core::future::Future<
                        Output = Result<
                            Statement<'_, crate::storage::MemStorage>,
                            crate::storage::MemError,
                        >,
                    > + '_,
            >,
        > = Box::pin(c.prepare(t));
        let width = prep.await.map(|st| st.column_count());
        #[cfg(feature = "temp_triggers")]
        if let Some(e) = e {
            trigger::xdb::xdb_leave(c, e);
        }
        let width = width.map_err(temp::mem_err)?;
        Ok(Plan::Temp {
            sql: text,
            width,
            #[cfg(feature = "temp_triggers")]
            on,
            feed: None,
        })
    }

    /// Parse and plan a statement that may hold parameters (v0.16,
    /// `params`). Without parameters this is `parse` + `plan`.
    /// With them, the plan is made for the all-NULL bindings (the
    /// unbound state); a failure that a binding could change (a
    /// value error such as a NOT NULL or MustBeInt failure of a
    /// constant row) is not reported here but deferred to the
    /// first `step`, which plans again with the actual bindings —
    /// as the pin reports such errors only when it runs the
    /// statement. Every other error (grammar, name resolution, a
    /// table that already exists, storage) is reported here, as
    /// the pin's prepare reports it (`binding_dependent`).
    #[cfg(feature = "params")]
    #[inline(never)]
    fn prepare_params(
        &self,
        sql: &[u8],
        lexed: Option<Result<crate::sql::parser::Lexed, S::Error>>,
        arena: &Arena,
    ) -> Result<(Ast, Plan, Binds), S::Error> {
        #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
        let (mut ast, table) = match lexed {
            Some(l) => {
                crate::sql::parser::parse_params_lexed::<S::Error>(sql, l, arena, self.lim())?
            }
            None => crate::sql::parse_params::<S::Error>(sql, arena, self.lim())?,
        };
        #[cfg(feature = "temp_triggers")]
        self.bind_nested(&mut ast, arena)?;
        let plan_ckpt = arena.checkpoint();
        let mut binds = Binds {
            values: AVec::new(),
            table,
            src: None,
            plan_ckpt,
            stale: false,
            started: false,
        };
        if binds.table.count == 0 {
            let plan = self.plan(arena, &ast)?;
            return Ok((ast, plan, binds));
        }
        for _ in 0..binds.table.count {
            binds.values.push(OwnedValue::Null);
        }
        let bound = crate::sql::bind::bind_ast::<S::Error>(&ast, binds.values.as_slice(), arena)?;
        binds.src = Some(ast);
        match self.plan(arena, &bound) {
            Ok(plan) => Ok((bound, plan, binds)),
            Err(e) if !binding_dependent(&e) => Err(e),
            Err(_) => {
                binds.stale = true;
                Ok((bound, Plan::Deferred, binds))
            }
        }
    }

    #[cfg_attr(not(feature = "triggers"), inline(always))]
    fn plan(&self, arena: &Arena, ast: &Ast) -> Result<Plan, S::Error> {
        // v0.16 (`triggers`): the triggers a write may fire resolve
        // when it is prepared, as on the pin.
        #[cfg(feature = "triggers")]
        {
            use crate::sql::ast::TrigEvent;
            let passes = trigger::handed_on(ast);
            let body = match ast {
                Ast::With { body, .. } => body.as_ref(),
                a => a,
            };
            let names = |a: &AVec<(crate::arena::ABytes, Expr)>| {
                let mut out = AVec::new();
                for (n, _) in a.iter() {
                    out.push(copy_vec(handle_bytes(arena, *n)));
                }
                out
            };
            // A REPLACE's deletions fire the DELETE triggers under
            // `recursive_triggers`: the pin compiles them too.
            // (v0.16: or, without an OR clause, a constraint's own
            // ON CONFLICT REPLACE.)
            let replace = |c: &ConflictAction, t: &crate::arena::ABytes| {
                let sets = match body {
                    Ast::Update { assignments, .. } => Some(names(assignments)),
                    _ => None,
                };
                let sets = sets.as_ref().map(|s| s.as_slice());
                self.prag.recursive_triggers
                    && self.table_replaces(handle_bytes(arena, *t), *c, sets)
            };
            match body {
                Ast::Insert {
                    conflict, table, ..
                }
                | Ast::Update {
                    conflict, table, ..
                } if replace(conflict, table) => {
                    let (Ast::Insert { table, .. } | Ast::Update { table, .. }) = body else {
                        return Err(Error::Unsupported);
                    };
                    self.validate_triggers(
                        handle_bytes(arena, *table),
                        TrigEvent::Delete,
                        None,
                        Some(ConflictAction::Replace),
                        arena,
                    )?;
                }
                _ => {}
            }
            match body {
                Ast::Insert {
                    table,
                    upsert,
                    columns,
                    ..
                } => {
                    let t = handle_bytes(arena, *table);
                    self.validate_triggers(t, TrigEvent::Insert, None, passes, arena)?;
                    for u in upsert.iter().flat_map(|u| u.chain()) {
                        if let crate::sql::UpsertAction::Update { assignments, .. } = &u.action
                            && self.upsert_runs(t, copy_names(columns, arena).as_ref())
                        {
                            let n = names(assignments);
                            self.validate_triggers(
                                t,
                                TrigEvent::Update,
                                Some(n.as_slice()),
                                Some(ConflictAction::Abort),
                                arena,
                            )?;
                        }
                    }
                }
                Ast::Update {
                    table, assignments, ..
                } => {
                    let n = names(assignments);
                    let t = handle_bytes(arena, *table);
                    self.validate_triggers(
                        t,
                        TrigEvent::Update,
                        Some(n.as_slice()),
                        passes,
                        arena,
                    )?;
                }
                Ast::Delete { table, .. } => {
                    let t = handle_bytes(arena, *table);
                    self.validate_triggers(t, TrigEvent::Delete, None, None, arena)?;
                }
                _ => {}
            }
        }
        let plan = self.plan_inner(arena, ast)?;
        // v0.16 (`foreign_keys`): the keys a write uses resolve when
        // it is prepared, as on the pin.
        #[cfg(feature = "foreign_keys")]
        self.fk_validate(ast, &plan, arena)?;
        Ok(plan)
    }

    #[inline(never)]
    fn plan_inner(&self, arena: &Arena, ast: &Ast) -> Result<Plan, S::Error> {
        // v0.16 (`triggers`): a write of a view with INSTEAD OF
        // triggers for it (its sources are expanded there).
        #[cfg(feature = "triggers")]
        if let Some(p) = self.plan_instead(arena, ast)? {
            return Ok(p);
        }
        // v0.16: views and CTEs are read as derived tables — every
        // reference is expanded before anything else is planned.
        #[cfg(feature = "sql")]
        let expanded = self.expand_ast(arena, ast)?;
        #[cfg(feature = "sql")]
        let ast = expanded.as_ref().unwrap_or(ast);
        // v0.16 (`vtab`): statements on virtual and shadow tables.
        #[cfg(feature = "vtab")]
        if let Some(p) = self.plan_vtab_stmt(arena, ast)? {
            return Ok(p);
        }
        // The pin reserves every `sqlite_*` name (any case) for
        // itself (v0.16 fix, ungated: hipp created such tables,
        // indexes and views). Files that already hold one still
        // load: the catalog parses stored SQL without planning.
        let created = match ast {
            Ast::CreateTable { name, .. } => Some(*name),
            #[cfg(feature = "indexes")]
            Ast::CreateIndex { name, .. } => Some(*name),
            #[cfg(feature = "query")]
            Ast::CreateView { name, .. } => Some(*name),
            _ => None,
        };
        // A column name used twice (v0.17 fix, ungated: hipp stored
        // a table the pin refuses to load), the pin's "duplicate
        // column name: a".
        if let Ast::CreateTable { columns, .. } = ast {
            let cols = columns.as_slice();
            for (i, c) in cols.iter().enumerate() {
                let n = handle_bytes(arena, c.name);
                if cols[..i]
                    .iter()
                    .any(|d| eq_ci(handle_bytes(arena, d.name), n))
                {
                    return Err(crate::error::named_err!(
                        arena,
                        DuplicateColumn,
                        b"duplicate column name: ",
                        n
                    ));
                }
            }
        }
        if let Some(n) = created {
            reserved_name::<S::Error>(arena, handle_bytes(arena, n))?;
            #[cfg(feature = "vtab")]
            self.shadow_name_free(arena, handle_bytes(arena, n))?;
            #[cfg(feature = "error_text")]
            self.name_taken(arena, ast, handle_bytes(arena, n))?;
        }
        // The pin's system tables (`sqlite_*`, v0.16 fix, ungated):
        // none may be indexed or altered, and only `sqlite_stat*`
        // (and `sqlite_parameters`) may be dropped — hipp indexed,
        // altered and dropped `sqlite_sequence`, breaking
        // AUTOINCREMENT for the pin.
        #[cfg(any(feature = "indexes", feature = "query"))]
        {
            let sys = |h: crate::arena::ABytes| {
                let n = handle_bytes(arena, h);
                n.get(..7).is_some_and(|p| eq_ci(p, b"sqlite_"))
                    && self.catalog.find(&self.catalog_arena, n).is_some()
            };
            let refused = match ast {
                #[cfg(feature = "indexes")]
                Ast::CreateIndex { table, .. } => sys(*table),
                #[cfg(feature = "query")]
                Ast::AlterAddColumn { table, .. } => sys(*table),
                #[cfg(feature = "write")]
                Ast::DropTable { name, .. } => {
                    let n = handle_bytes(arena, *name);
                    sys(*name)
                        && !n.get(7..11).is_some_and(|p| eq_ci(p, b"stat"))
                        && !n.get(7..).is_some_and(|p| eq_ci(p, b"parameters"))
                }
                _ => false,
            };
            if refused {
                return Err(says!(
                    arena,
                    SystemTable,
                    "table {} may not be {}",
                    Nm(target_verb(ast).1.map_or(b"", |h| handle_bytes(arena, h))),
                    target_verb(ast).0
                ));
            }
        }
        // v0.16: `sqlite_schema` is readable, never writable; and
        // with `PRAGMA foreign_keys = ON` a table in a foreign key
        // is not writable either unless `foreign_keys` enforces
        // them.
        #[cfg(feature = "sql")]
        {
            let target = match ast {
                Ast::Insert { table, .. } | Ast::CreateIndex { table, .. } => Some(*table),
                Ast::AlterAddColumn { table, .. } => Some(*table),
                Ast::Update { table, .. } | Ast::Delete { table, .. } => Some(*table),
                Ast::DropTable { name, .. } => Some(*name),
                _ => None,
            };
            if let Some(h) = target {
                let n = handle_bytes(arena, h);
                // A `.dump`'s virtual-table row under `PRAGMA
                // writable_schema` (v0.16 review fix, `vtab`).
                #[cfg(feature = "vtab")]
                if let Some(p) = self.plan_schema_insert(arena, ast)? {
                    return Ok(p);
                }
                if crate::schema::Catalog::is_schema_name(n) {
                    return Err(says!(
                        arena,
                        SchemaTableReadOnly,
                        "table {} may not be {}",
                        Nm(self.schema_name()),
                        target_verb(ast).0
                    ));
                }
                // Without `foreign_keys` a table in a foreign key is
                // not writable while the pragma is ON (never skipped
                // silently); with it the keys are enforced.
                #[cfg(not(feature = "foreign_keys"))]
                if !matches!(ast, Ast::CreateIndex { .. }) {
                    self.fk_guard(n)?;
                }
            }
        }
        match ast {
            // Unwrapped by `expand_ast` above.
            #[cfg(feature = "sql")]
            Ast::With { .. } => Err(Error::Unsupported),
            // Planned by `plan_vtab_stmt` above (v0.16, `vtab`); a
            // TEMP database has no virtual tables.
            #[cfg(feature = "vtab")]
            Ast::CreateVirtual { .. } => Err(Error::Unsupported),
            #[cfg(feature = "triggers")]
            Ast::CreateTrigger(t) => self.plan_create_trigger(arena, t),
            #[cfg(feature = "triggers")]
            Ast::DropTrigger { name, if_exists } => {
                self.plan_drop_trigger(arena, *name, *if_exists)
            }
            #[cfg(feature = "sql")]
            Ast::Pragma {
                schema,
                name,
                value,
                numeric,
            } => self.plan_pragma(arena, *schema, *name, *value, *numeric),
            // ATTACH / DETACH run on the connection that owns the
            // attached databases only (v0.16, `attach`).
            #[cfg(feature = "attach")]
            Ast::Attach { .. } | Ast::Detach { .. } if self.alias.is_some() || self.is_temp => {
                Err(Error::Unsupported)
            }
            #[cfg(feature = "attach")]
            Ast::Attach { .. } | Ast::Detach { .. } => self.plan_attach(arena, ast),
            #[cfg(feature = "sql")]
            Ast::AlterRename { .. }
            | Ast::AlterRenameColumn { .. }
            | Ast::AlterDropColumn { .. } => self.plan_alter16(arena, ast),
            #[cfg(feature = "alter_constraints")]
            Ast::AlterConstraint { table, op } => self.plan_constraint(arena, *table, op),
            #[cfg(feature = "sql")]
            Ast::Empty => Ok(Plan::Maint(maint::Maint::Nothing)),
            #[cfg(feature = "sql")]
            Ast::Savepoint { .. }
            | Ast::Release { .. }
            | Ast::RollbackTo { .. }
            | Ast::Vacuum { .. }
            | Ast::Reindex { .. }
            | Ast::Analyze { .. } => self.plan_maint(arena, ast),
            #[cfg(not(feature = "query"))]
            Ast::CreateTable { .. } => Ok(Plan::CreateTable),
            #[cfg(feature = "query")]
            Ast::CreateTable {
                name,
                columns,
                pk_columns,
                checks,
                #[cfg(feature = "sql")]
                strict,
                #[cfg(feature = "sql")]
                as_select,
                #[cfg(feature = "sql")]
                if_not_exists,
                ..
            } => {
                #[cfg(feature = "sql")]
                if let Some(sel) = as_select {
                    // The pin's `sqlite3StartTable` refuses a taken
                    // name (or makes IF NOT EXISTS a no-op) before
                    // the SELECT is resolved, at prepare.
                    let tname = handle_bytes(arena, *name);
                    let (ca, cat) = (&self.catalog_arena, &self.catalog);
                    if cat.find(ca, tname).is_some()
                        || cat.find_view(ca, tname).is_some()
                        || cat.find_index(ca, tname).is_some()
                    {
                        if *if_not_exists {
                            return Ok(Plan::CreateTableAs {
                                select: None,
                                sql: AVec::new(),
                                affs: AVec::new(),
                                flex: AVec::new(),
                            });
                        }
                        return Err(says!(
                            @at tname;
                            arena,
                            DuplicateTable,
                            "{} {} already exists",
                            if cat.find_view(ca, tname).is_some() { "view" } else { "table" },
                            Nm(as_written(arena, WHOLE, *name))
                        ));
                    }
                    return self.plan_create_as(arena, tname, sel);
                }
                #[cfg(feature = "sql")]
                let strict = *strict;
                #[cfg(not(feature = "sql"))]
                let strict = false;
                #[cfg(feature = "without_rowid")]
                let wr_def = create_without_rowid(ast);
                #[cfg(not(feature = "without_rowid"))]
                let wr_def = false;
                // v0.16: refuse what the pin refuses at definition
                // time (DEFAULT / PK on a generated column, a
                // non-constant DEFAULT, a generated-column loop,
                // an unresolvable CHECK, a STRICT column type).
                // A too-big hex literal in a CHECK is the pin's
                // error only once a statement codes the check
                // (v0.16 review fix): the INSERT / UPDATE that
                // plans the rules reports it, so such a CHECK is
                // left out here. (One in a generated column the
                // pin refuses at once.)
                let mut kept = AVec::new();
                for h in checks.iter() {
                    #[cfg(feature = "pragma_settings")]
                    self.trust_text(arena, handle_bytes(arena, *h))?;
                    if !crate::rules::has_big_hex::<S::Error>(
                        handle_bytes(arena, *h),
                        arena,
                        self.lim(),
                    )? {
                        kept.push(*h);
                    }
                }
                crate::rules::validate_def::<S::Error>(
                    arena,
                    self.lim(),
                    handle_bytes(arena, *name),
                    columns.as_slice(),
                    pk_columns.as_slice(),
                    kept.as_slice(),
                    strict,
                    !wr_def,
                    true,
                )?;
                #[cfg(feature = "sql")]
                if self.prag.like_redefined
                    && crate::rules::gen_uses_like::<S::Error>(
                        arena,
                        self.lim(),
                        columns.as_slice(),
                    )?
                {
                    return Err(Error::Schema {
                        kind: SchemaKind::NonDeterministic,
                    });
                }
                Ok(Plan::CreateTable)
            }
            #[cfg(feature = "indexes")]
            Ast::CreateIndex {
                table,
                columns,
                unique,
                #[cfg(feature = "expr_index")]
                filter,
                ..
            } => {
                let tname = handle_bytes(arena, *table);
                let t = self
                    .catalog
                    .find(&self.catalog_arena, tname)
                    .ok_or_else(|| {
                        if cfg!(feature = "error_text")
                            && self.catalog.find_view(&self.catalog_arena, tname).is_some()
                        {
                            return says!(arena, UnknownTable, "views may not be indexed");
                        }
                        #[cfg(feature = "error_text")]
                        return says!(arena, UnknownTable, "no such table: {}", self.qn_in(tname));
                        #[cfg(not(feature = "error_text"))]
                        crate::error::named_err!(
                            arena,
                            UnknownTable,
                            b"no such table: main.",
                            tname
                        )
                    })?
                    .usable()?;
                let mut cols = AVec::new();
                // v0.16 (`expr_index`): expression items and the
                // WHERE resolve against the table with the pin's
                // definition rules (`xindex`).
                #[cfg(feature = "expr_index")]
                let mut texts: AVec<Option<&[u8]>> = AVec::new();
                for cd in columns.iter() {
                    #[cfg(feature = "expr_index")]
                    {
                        let expr = cd.is_expr(&self.catalog_arena, t, arena);
                        let text = cd.expr.filter(|_| expr);
                        texts.push(text.map(|h| handle_bytes(arena, h)));
                        if expr {
                            cols.push(IdxColPlan {
                                col: None,
                                desc: cd.desc,
                                coll: cd.coll.unwrap_or_default(),
                            });
                            continue;
                        }
                    }
                    let nb = handle_bytes(arena, cd.name);
                    let col = match self.resolve_target(arena, t, nb, true)? {
                        // `rowid` / `oid` / `_rowid_` name no column
                        // an index can hold (v0.16 fix, ungated: hipp
                        // built the index the pin refuses with "no
                        // such column"); an INTEGER PRIMARY KEY
                        // column by its own name is the rowid.
                        Target::Rowid => {
                            return Err(
                                says!(@at nb; arena, UnknownColumn, "no such column: {}", Nm(nb)),
                            );
                        }
                        Target::Col(i) => {
                            if Some(i) == t.rowid_alias {
                                None
                            } else {
                                Some(i)
                            }
                        }
                    };
                    // v0.16: the key collation — explicit, else
                    // the column's (BINARY for the rowid).
                    let coll = cd.coll.unwrap_or_else(|| {
                        col.and_then(|i| t.columns.as_slice().get(i))
                            .map(|c| c.coll)
                            .unwrap_or_default()
                    });
                    #[cfg(feature = "functions")]
                    if coll.refused() {
                        return Err(Error::Schema {
                            kind: SchemaKind::UnknownCollation,
                        });
                    }
                    cols.push(IdxColPlan {
                        col,
                        desc: cd.desc,
                        coll,
                    });
                }
                let mut defaults = AVec::new();
                for c in t.columns.iter() {
                    defaults.push(read_default(&self.catalog_arena, c));
                }
                #[cfg(feature = "expr_index")]
                let ext = if filter.is_some() || texts.iter().any(|x| x.is_some()) {
                    Some(alloc::rc::Rc::new(self.compile_ext(
                        arena,
                        t,
                        texts.as_slice(),
                        filter.map(|h| handle_bytes(arena, h)),
                    )?))
                } else {
                    None
                };
                Ok(Plan::CreateIndex {
                    #[cfg(feature = "expr_index")]
                    ext,
                    table_root: t.root,
                    rowid_alias: t.rowid_alias,
                    ncols: t.columns.len(),
                    defaults,
                    cols,
                    unique: *unique,
                    #[cfg(feature = "query")]
                    gcols: if t.has_generated() {
                        self.table_rules(arena, t)?
                            .and_then(|r| r.gcols)
                            .map(Box::new)
                    } else {
                        None
                    },
                })
            }
            #[cfg(feature = "indexes")]
            Ast::DropIndex { name, if_exists } => {
                let nb = handle_bytes(arena, *name);
                match self.catalog.find_index(&self.catalog_arena, nb) {
                    None => {
                        if *if_exists {
                            Ok(Plan::DropIndex { root: None })
                        } else {
                            Err(crate::error::named_q!(
                                arena,
                                UnknownIndex,
                                "no such index: ",
                                self,
                                *name,
                                nb
                            ))
                        }
                    }
                    Some(ix) => {
                        if ix.origin == IndexOrigin::Auto {
                            return Err(Error::Schema {
                                kind: SchemaKind::DropAutoIndex,
                            });
                        }
                        Ok(Plan::DropIndex {
                            root: Some(ix.root),
                        })
                    }
                }
            }
            #[cfg(not(feature = "indexes"))]
            Ast::CreateIndex { .. } | Ast::DropIndex { .. } => Err(Error::Unsupported),
            Ast::Insert {
                table,
                columns,
                rows,
                select,
                conflict,
                upsert,
                returning,
            } => {
                let tname = handle_bytes(arena, *table);
                let t = self
                    .catalog
                    .find(&self.catalog_arena, tname)
                    .ok_or_else(|| {
                        crate::error::named_q!(
                            arena,
                            UnknownTable,
                            "no such table: ",
                            self,
                            *table,
                            tname
                        )
                    })?
                    .usable()?;
                // v0.16, every profile: a table whose triggers this
                // build cannot run is not written (never skipping
                // them silently).
                #[cfg(not(feature = "triggers"))]
                let blocked = t.triggered;
                #[cfg(feature = "triggers")]
                let blocked = self.catalog.trigger_blocked(&self.catalog_arena, tname);
                if blocked {
                    return Err(Error::Schema {
                        kind: SchemaKind::TableHasTriggers,
                    });
                }
                // An AUTOINCREMENT table (in a file the pin made) is
                // read-only without `sql`: those builds keep no
                // `sqlite_sequence` (v0.16 fix: hipp inserted rows
                // and left the sequence behind, so the pin's next
                // INSERT reused a rowid AUTOINCREMENT had handed out).
                #[cfg(not(feature = "sql"))]
                crate::sql::parser::schema_text_start::<S::Error>(
                    handle_bytes(&self.catalog_arena, t.sql),
                    arena,
                )?;
                #[cfg(not(feature = "sql"))]
                let _ = select;
                #[cfg(not(feature = "sql"))]
                let _ = (upsert, returning);
                // v0.16: a generated column takes no value — an
                // INSERT without a column list supplies the other
                // columns, in order, and naming one is an error.
                #[cfg(feature = "query")]
                let is_gen = |i: usize| t.columns.as_slice()[i].gen_expr.is_some();
                #[cfg(not(feature = "query"))]
                let is_gen = |_: usize| false;
                let mut targets = AVec::new();
                match columns {
                    None => {
                        for i in 0..t.columns.len() {
                            if !is_gen(i) {
                                targets.push(Target::Col(i));
                            }
                        }
                    }
                    Some(names) => {
                        for n in names.iter() {
                            let nb = handle_bytes(arena, *n);
                            let tg = self.resolve_target(arena, t, nb, false);
                            // (The pin's "table t has no column named b",
                            // v0.17, #54.)
                            #[cfg(feature = "sql")]
                            let tg = tg.map_err(|e| match e {
                                Error::Schema {
                                    kind: SchemaKind::UnknownColumn,
                                } => crate::error::named(
                                    arena,
                                    SchemaKind::UnknownColumn,
                                    &[b"table ", tname, b" has no column named ", nb],
                                ),
                                e => e,
                            });
                            let tg = tg?;
                            if matches!(tg, Target::Col(i) if is_gen(i)) {
                                return Err(says!(
                                    arena,
                                    GeneratedColumnWrite,
                                    "cannot INSERT into generated column \"{}\"",
                                    Nm(nb)
                                ));
                            }
                            targets.push(tg);
                        }
                    }
                }
                // Every row of a multi-row VALUES must match the
                // expected width (SQLite: "all VALUES must have
                // the same number of terms").
                let width = targets.len();
                for r in rows.iter() {
                    if r.len() != width {
                        return Err(width_err!(
                            arena,
                            columns.is_some(),
                            self.qn(arena, *table),
                            width,
                            r.len(),
                            rows.as_slice(),
                        ));
                    }
                }
                let mut cols = AVec::new();
                // v0.16 (`sql`): each constraint's action under the
                // statement's; the statement action itself is ABORT
                // when it has no OR clause.
                #[cfg(feature = "sql")]
                let stmt = *conflict;
                #[cfg(feature = "sql")]
                let conflict = &stmt.over(None);
                // One clock read for the whole statement.
                #[cfg(feature = "query")]
                let mut clock = crate::rules::Clock::new(self.cfg.clock);
                for (i, c) in t.columns.iter().enumerate() {
                    #[cfg(feature = "sql")]
                    let nn_act = c.not_null_action(stmt);
                    #[cfg(all(feature = "query", not(feature = "sql")))]
                    let nn_act = *conflict;
                    // v0.16: an expression DEFAULT the catalog
                    // could not fold is evaluated only when a row
                    // can need it — the column is not supplied,
                    // or OR REPLACE may substitute it for a NULL
                    // in a NOT NULL column — so its clock read or
                    // unknown function errors exactly when the
                    // pin's would.
                    #[cfg(feature = "sql")]
                    let mut per_row = None;
                    #[cfg(feature = "json")]
                    let mut json = c.default_json;
                    #[cfg(feature = "query")]
                    let default = if c.default_expr.is_some()
                        && (!targets.iter().any(|tg| *tg == Target::Col(i))
                            || (c.not_null && nn_act == ConflictAction::Replace))
                    {
                        #[cfg(feature = "sql")]
                        {
                            let (v, pr) = self.column_default_per_row(arena, c, &mut clock)?;
                            per_row = pr;
                            #[cfg(feature = "json")]
                            {
                                json = v.1;
                            }
                            v.0
                        }
                        #[cfg(not(feature = "sql"))]
                        self.column_default(arena, c, &mut clock)?
                    } else {
                        literal_owned(&self.catalog_arena, c.default)
                    };
                    #[cfg(not(feature = "query"))]
                    let default = {
                        let _ = i;
                        literal_owned(&self.catalog_arena, c.default)
                    };
                    cols.push(InsCol {
                        affinity: c.affinity,
                        default,
                        not_null: c.not_null,
                        #[cfg(feature = "sql")]
                        per_row,
                        #[cfg(feature = "json")]
                        json,
                        #[cfg(feature = "sql")]
                        nn_act,
                    });
                }
                #[cfg(feature = "indexes")]
                #[allow(unused_mut)]
                let mut indexes = self.write_index_plans(
                    arena,
                    tname,
                    #[cfg(feature = "functions")]
                    None,
                )?;
                #[cfg(all(feature = "indexes", feature = "sql"))]
                resolve_index_conflicts(&mut indexes, stmt);
                // v0.8: an INSERT ... SELECT source is planned
                // as a subquery against the empty enclosing
                // scope. Its result width must match the target
                // width, and an upsert clause after it is only
                // accepted when the SELECT's FROM clause is
                // terminated by a WHERE, ORDER BY or LIMIT (or
                // there is no FROM at all) — the pinned oracle's
                // parser rejects `... FROM t ON CONFLICT ...`
                // outright (probed: the bare-FROM upsert is a
                // syntax error there, the terminated and
                // FROM-less forms parse), so hipp refuses the
                // same shape rather than accepting a superset.
                #[cfg(feature = "sql")]
                let select_plan = match select {
                    Some(sel) => {
                        // A compound source (v0.9) terminates
                        // the SELECT before ON CONFLICT on the
                        // pin too, so the quirk refusal applies
                        // only to a bare single core. v0.16: so
                        // do GROUP BY / HAVING and a last join's
                        // ON / USING constraint — only an `ON`
                        // that could still start the last
                        // source's join constraint is the quirk
                        // (review regression: those shapes were
                        // refused; the pin accepts them).
                        if upsert.is_some()
                            && sel.compound.is_empty()
                            && sel
                                .from
                                .as_slice()
                                .last()
                                .is_some_and(|s| s.using.is_empty() && s.on.is_none())
                            && sel.filter.is_none()
                            && sel.group_by.is_empty()
                            && sel.having.is_none()
                            && sel.order_by.is_empty()
                            && sel.limit.is_none()
                        {
                            return Err(Error::Unsupported);
                        }
                        let p = self.plan_subquery(sel, arena, &[])?;
                        if p.width() != width {
                            return Err(width_err!(
                                arena,
                                columns.is_some(),
                                self.qn(arena, *table),
                                width,
                                p.width(),
                                &[] as &[AVec<Expr>],
                            ));
                        }
                        Some(Box::new(p))
                    }
                    None => None,
                };
                #[cfg(feature = "json")]
                let mut marked = crate::query::Subs::default();
                #[cfg(feature = "sql")]
                let (rows_v, rows_r) = if select_plan.is_some() {
                    (AVec::new(), None)
                } else {
                    // Resolve the VALUES expressions against the
                    // empty scope with the real subquery planner.
                    // Rows without subqueries fold to constants
                    // here, exactly as `eval_value_expr` did; a
                    // row set containing subqueries is kept
                    // resolved for step-time evaluation (all rows
                    // evaluated before any insert — see the
                    // `rows_r` plan field).
                    let cur = crate::query::ScopeGroup::new(AVec::new(), AVec::new(), 0);
                    let mut planner = self.sub_planner(arena);
                    let mut resolved: AVec<AVec<RExpr>> = AVec::new();
                    let mut any_sub = false;
                    for r in rows.iter() {
                        let mut rr = AVec::new();
                        for e in r.iter() {
                            #[cfg_attr(not(feature = "json"), allow(unused_mut))]
                            let mut re = crate::query::resolve_scoped::<S::Error>(
                                e,
                                arena,
                                &cur,
                                &[],
                                &mut planner,
                            )?;
                            crate::query::no_agg(arena, e, &re, rows.len() > 1)?;
                            #[cfg(feature = "json")]
                            if rows.len() == 1 && crate::jsub::mark_value(&mut re, &AVec::new()) {
                                marked.set(rr.len(), true);
                            }
                            if crate::query::has_sub(&re) {
                                any_sub = true;
                            }
                            // v0.16: a row reading last_insert_rowid()
                            // evaluates at step time, just before its
                            // own insert (see `exec_insert`).
                            if reads_last_rowid(&re) {
                                any_sub = true;
                            }
                            rr.push(re);
                        }
                        resolved.push(rr);
                    }
                    if any_sub {
                        (AVec::new(), Some(resolved))
                    } else {
                        let empty = RowData::empty();
                        let mut folded = AVec::new();
                        let mut fold_err = None;
                        'rows: for rr in resolved.iter() {
                            let mut rv = AVec::new();
                            for re in rr.iter() {
                                match crate::query::eval::<S::Error>(
                                    re,
                                    &Ctx::of(&empty).with(&self.env),
                                ) {
                                    Ok(v) => rv.push(v),
                                    Err(e) => {
                                        fold_err = Some(e);
                                        break 'rows;
                                    }
                                }
                            }
                            folded.push(rv);
                        }
                        match fold_err {
                            None => (folded, None),
                            // v0.16 review fix: a row that fails to
                            // evaluate is evaluated again at step
                            // time, one row at a time (`exec_insert`'s
                            // per-row path): the rows before it are
                            // inserted first, as on the pin, so a
                            // failed statement leaves
                            // last_insert_rowid() at the last of them.
                            Some(Error::Schema { .. }) => (AVec::new(), Some(resolved)),
                            Some(e) => return Err(e),
                        }
                    }
                };
                #[cfg(not(feature = "sql"))]
                let rows_v = {
                    let mut rows_v = AVec::new();
                    for r in rows.iter() {
                        let mut rv = AVec::new();
                        for e in r.iter() {
                            rv.push(self.eval_value_expr(arena, e)?);
                        }
                        rows_v.push(rv);
                    }
                    rows_v
                };
                #[cfg(feature = "sql")]
                let upsert_plan = match upsert {
                    Some(u) => {
                        // v0.17 (#45): every clause of a chained
                        // upsert, linked in statement order.
                        let mut plans = AVec::new();
                        for c in u.chain() {
                            // (One of several clauses is numbered.)
                            plans.push(crate::error::on_err!(
                                self.plan_upsert(arena, t, tname, c),
                                e @ Error::Unsupported => if u.next.is_some() {
                                    let nth = crate::error::Nth(plans.len() + 1);
                                    self.env.notes.within(e, format_args!("{nth} "));
                                }
                            )?);
                        }
                        let mut head: Option<alloc::rc::Rc<UpsertPlan>> = None;
                        while let Some(mut p) = plans.pop() {
                            p.next = head;
                            head = Some(alloc::rc::Rc::new(p));
                        }
                        head
                    }
                    None => None,
                };
                #[cfg(feature = "sql")]
                let returning_r = self.plan_returning(arena, t, tname, returning)?;
                Ok(Plan::Insert {
                    root: t.root,
                    rowid_alias: t.rowid_alias,
                    cols,
                    targets,
                    rows_v,
                    #[cfg(feature = "json")]
                    marked,
                    #[cfg(feature = "sql")]
                    rows_r,
                    #[cfg(feature = "sql")]
                    select: select_plan,
                    conflict: *conflict,
                    #[cfg(feature = "sql")]
                    ipk_act: stmt.over(t.ipk_conflict),
                    #[cfg(feature = "sql")]
                    upsert: upsert_plan,
                    #[cfg(feature = "sql")]
                    returning: returning_r,
                    #[cfg(feature = "indexes")]
                    indexes,
                    #[cfg(feature = "query")]
                    rules: {
                        let r = self.table_rules(arena, t)?;
                        #[cfg(feature = "sql")]
                        if let Some(r) = r.as_deref() {
                            r.coded::<S::Error>(None)?;
                        }
                        r
                    },
                    #[cfg(feature = "sql")]
                    autoinc: if t.autoinc {
                        Some(copy_vec(handle_bytes(&self.catalog_arena, t.name)))
                    } else {
                        None
                    },
                })
            }
            // (A nested BEGIN fails when stepped, as the pin's
            // OP_AutoCommit: v0.17, a step error in the CLI.)
            Ast::Begin => Ok(Plan::Begin),
            #[cfg(feature = "sql")]
            Ast::BeginImmediate {
                #[cfg(feature = "locking")]
                exclusive,
            } => Ok(Plan::BeginImmediate {
                #[cfg(feature = "locking")]
                exclusive: *exclusive,
            }),
            Ast::Commit => Ok(Plan::Commit),
            Ast::Rollback => Ok(Plan::Rollback),
            Ast::Select(stmt) => self.plan_select(stmt, arena),
            #[cfg(feature = "query")]
            Ast::AlterAddColumn {
                table,
                column,
                text,
                checks: new_checks,
            } => {
                let tname = handle_bytes(arena, *table);
                let t = match self.catalog.find(&self.catalog_arena, tname) {
                    Some(t) => t.usable()?,
                    None => {
                        if self.catalog.find_view(&self.catalog_arena, tname).is_some() {
                            return Err(
                                says!(@key Unsupported, Error::Unsupported; arena, "Cannot add a column to a view"),
                            );
                        }
                        return Err(crate::error::named_q!(
                            arena,
                            UnknownTable,
                            "no such table: ",
                            self,
                            *table,
                            tname
                        ));
                    }
                };
                // The pin's "too many columns on t" (v0.16 fix,
                // ungated: the 2001st column made a schema it
                // cannot load).
                if t.columns.len() >= crate::sql::parser::MAX_COLUMN {
                    return Err(Error::Schema {
                        kind: SchemaKind::TooManyColumns,
                    });
                }
                let cname = handle_bytes(arena, column.name);
                if t.columns
                    .iter()
                    .any(|c| eq_ci(handle_bytes(&self.catalog_arena, c.name), cname))
                {
                    return Err(crate::error::named_err!(
                        arena,
                        DuplicateColumn,
                        b"duplicate column name: ",
                        cname
                    ));
                }
                // v0.16: a VIRTUAL generated column may be added
                // (it occupies no record field); a STORED one may
                // not ("cannot add a STORED column").
                if column.primary_key || column.pk_desc || column.unique {
                    return Err(says!(
                        arena,
                        CannotAddColumn,
                        "Cannot add a {} column",
                        if column.unique {
                            "UNIQUE"
                        } else {
                            "PRIMARY KEY"
                        }
                    ));
                }
                let mut empty_only = None;
                // v0.16 fix (ungated): with `PRAGMA foreign_keys` ON a
                // REFERENCES column takes no non-NULL default while
                // the table has rows (the pin's "Cannot add a
                // REFERENCES column with non-NULL default value",
                // through `sqlite3ErrorIfNotEmpty` and emitted before
                // its other such refusals; v0.16 review fix: an empty
                // table takes the column).
                #[cfg(feature = "sql")]
                if self.prag.foreign_keys
                    && (column.default_expr.is_some()
                        || !matches!(literal_owned(arena, column.default), OwnedValue::Null))
                    && def_references::<S::Error>(handle_bytes(arena, *text), arena)
                {
                    empty_only = Some(SchemaKind::ReferencesDefault);
                }
                // The pin's other refusals fire only when the table
                // has rows (`sqlite3ErrorIfNotEmpty`, checked at
                // step time): a STORED generated column, a DEFAULT
                // outside the `sqlite3ValueFromExpr` shape — a
                // (signed / CAST) literal: `-'3'` and `-x'01'` add
                // anywhere, `(1+2)` and CURRENT_TIMESTAMP only to an
                // empty table (v0.16: they were always refused) —
                // and NOT NULL with no default or a literal NULL.
                let mut refuse = column.generated && column.stored;
                // The new column's value in every existing row.
                let new_default = match column.default_expr {
                    Some(h) if !column.generated => {
                        let dt = handle_bytes(arena, h);
                        let v = crate::rules::old_row_default::<S::Error>(dt, arena, self.lim())?;
                        refuse |= v.is_none();
                        v.unwrap_or(OwnedValue::Null)
                    }
                    _ => literal_owned(arena, column.default),
                };
                if column.not_null
                    && !column.generated
                    && column.default_expr.is_none()
                    && matches!(new_default, OwnedValue::Null)
                {
                    refuse = true;
                }
                if refuse && empty_only.is_none() {
                    empty_only = Some(SchemaKind::CannotAddColumn);
                }
                let base = handle_bytes(&self.catalog_arena, t.sql);
                let pos = add_column_offset::<S::Error>(base, arena)?;
                let mut new_sql = AVec::new();
                new_sql.extend_from_slice(&base[..pos]);
                new_sql.extend_from_slice(b", ");
                new_sql.extend_from_slice(handle_bytes(arena, *text));
                new_sql.extend_from_slice(&base[pos..]);
                // v0.16: the rewritten definition must stand as a
                // CREATE TABLE of its own (a generated column's
                // expression, a new CHECK), and — like the pin's
                // post-ADD `quick_check` — when it has CHECK
                // constraints, a generated NOT NULL column or is
                // STRICT, every existing row is verified against
                // it at step time (the new column reading its
                // default, or computed).
                let Ast::CreateTable {
                    columns: ncols_def,
                    pk_columns,
                    checks,
                    #[cfg(feature = "sql")]
                    strict,
                    ..
                } = crate::sql::parse::<S::Error>(new_sql.as_slice(), arena, self.lim())?
                else {
                    return Err(Error::Unsupported);
                };
                #[cfg(feature = "sql")]
                let strict_def = strict;
                #[cfg(not(feature = "sql"))]
                let strict_def = false;
                let rules = crate::rules::validate_def::<S::Error>(
                    arena,
                    self.lim(),
                    tname,
                    ncols_def.as_slice(),
                    pk_columns.as_slice(),
                    checks.as_slice(),
                    strict_def,
                    t.has_rowid(),
                    // (The pin's quick_check after ADD COLUMN codes every
                    // CHECK when the new column has one, is a NOT NULL
                    // generated column or the table is STRICT.)
                    new_checks.is_empty() && !(column.generated && column.not_null) && !strict_def,
                );
                // (A misplaced DEFAULT is the statement's own error;
                // these the pin finds in the table it then reads.)
                #[cfg(feature = "error_text")]
                if let Err(e) = &rules
                    && !(column.generated
                        && (column.default.is_some() || column.default_expr.is_some()))
                    && !matches!(
                        e,
                        Error::Schema {
                            kind: SchemaKind::NotConstantDefault | SchemaKind::UnknownCollation
                        }
                    )
                {
                    let t = Nm(tname);
                    self.env
                        .notes
                        .within(e, format_args!("error in table {t} after add column: "));
                }
                #[allow(unused_mut)]
                let mut rules = rules?;
                // The pin re-checks the whole rewritten definition.
                #[cfg(feature = "sql")]
                if self.prag.like_redefined
                    && crate::rules::gen_uses_like::<S::Error>(
                        arena,
                        self.lim(),
                        ncols_def.as_slice(),
                    )?
                {
                    return Err(Error::Schema {
                        kind: SchemaKind::NonDeterministic,
                    });
                }
                // `PRAGMA ignore_check_constraints` (v0.16).
                #[cfg(feature = "sql")]
                if self.prag.ignore_checks {
                    rules.checks = AVec::new();
                }
                let verify = if !rules.checks.is_empty()
                    || (column.generated && column.not_null)
                    || strict_def
                {
                    let mut defaults = AVec::new();
                    let mut not_null = AVec::new();
                    for c in t.columns.iter() {
                        defaults.push(read_default(&self.catalog_arena, c));
                        not_null.push(c.not_null);
                    }
                    not_null.push(column.not_null);
                    let mut affs = AVec::new();
                    for c in ncols_def.iter() {
                        let d = handle_bytes(arena, c.decl);
                        affs.push(
                            if strict_def && eq_ci(crate::record::decl_token(d), b"ANY") {
                                crate::record::Affinity::Blob
                            } else {
                                crate::record::affinity_of(d)
                            },
                        );
                    }
                    let aff = affs
                        .as_slice()
                        .last()
                        .copied()
                        .unwrap_or(crate::record::Affinity::Blob);
                    defaults.push(apply_affinity(new_default, aff));
                    Some(Box::new(AlterVerify {
                        rules,
                        defaults,
                        affs,
                        not_null,
                        rowid_alias: t.rowid_alias,
                    }))
                } else {
                    None
                };
                Ok(Plan::AlterAdd {
                    root: t.root,
                    table: copy_vec(tname),
                    new_sql,
                    verify,
                    empty_only,
                })
            }
            // v0.16: the pin stores a view without resolving it; a
            // missing table, a column-count mismatch or a cycle is
            // reported when the view is read.
            #[cfg(feature = "sql")]
            Ast::CreateView { .. } => Ok(Plan::CreateView),
            #[cfg(all(feature = "query", not(feature = "sql")))]
            Ast::CreateView {
                columns, select, ..
            } => {
                let width = self.view_select_width(select, arena)?;
                if let Some(cols) = columns
                    && cols.len() != width
                {
                    return Err(Error::Schema {
                        kind: SchemaKind::ColumnCountMismatch,
                    });
                }
                Ok(Plan::CreateView)
            }
            #[cfg(feature = "query")]
            Ast::DropView { name, if_exists } => {
                let nb = handle_bytes(arena, *name);
                match self.catalog.find_view(&self.catalog_arena, nb) {
                    None => {
                        // The oracle refuses DROP VIEW on a table
                        // even under IF EXISTS (v0.5 probe).
                        if self.catalog.find(&self.catalog_arena, nb).is_some() {
                            return Err(says!(
                                arena,
                                IsTable,
                                "use DROP TABLE to delete table {}",
                                Nm(nb)
                            ));
                        }
                        if *if_exists {
                            Ok(Plan::DropView { exists: false })
                        } else {
                            Err(crate::error::named_q!(
                                arena,
                                UnknownView,
                                "no such view: ",
                                self,
                                *name,
                                nb
                            ))
                        }
                    }
                    Some(_) => Ok(Plan::DropView { exists: true }),
                }
            }
            #[cfg(not(feature = "query"))]
            Ast::AlterAddColumn { .. } | Ast::CreateView { .. } | Ast::DropView { .. } => {
                Err(Error::Unsupported)
            }
            #[cfg(feature = "write")]
            Ast::Update {
                table,
                alias,
                conflict,
                assignments,
                from,
                filter,
                returning,
                #[cfg(feature = "sql")]
                indexed,
            } => self.plan_update(
                arena,
                table,
                alias,
                *conflict,
                assignments,
                from,
                filter,
                returning,
                #[cfg(feature = "sql")]
                *indexed,
            ),
            #[cfg(feature = "write")]
            Ast::Delete {
                table,
                #[cfg(feature = "sql")]
                alias,
                filter,
                returning,
                #[cfg(feature = "sql")]
                indexed,
            } => self.plan_delete(
                arena,
                table,
                #[cfg(feature = "sql")]
                *alias,
                filter,
                returning,
                #[cfg(feature = "sql")]
                *indexed,
            ),
            #[cfg(feature = "write")]
            Ast::DropTable { name, if_exists } => {
                let nb = handle_bytes(arena, *name);
                match self.catalog.find(&self.catalog_arena, nb) {
                    None => {
                        // The oracle refuses DROP TABLE on a view
                        // even under IF EXISTS (v0.5 probe).
                        if self.catalog.find_view(&self.catalog_arena, nb).is_some() {
                            return Err(says!(
                                arena,
                                IsView,
                                "use DROP VIEW to delete view {}",
                                Nm(nb)
                            ));
                        }
                        if *if_exists {
                            Ok(Plan::DropTable {
                                root: None,
                                index_roots: AVec::new(),
                                seq: None,
                            })
                        } else {
                            Err(crate::error::named_q!(
                                arena,
                                UnknownTable,
                                "no such table: ",
                                self,
                                *name,
                                nb
                            ))
                        }
                    }
                    Some(t) => {
                        let mut index_roots = AVec::new();
                        for ix in self.catalog.indexes_for(&self.catalog_arena, nb) {
                            index_roots.push(ix.root);
                        }
                        let seq = match self.catalog.find(&self.catalog_arena, b"sqlite_sequence") {
                            Some(sq)
                                if table_autoinc::<S::Error>(t, &self.catalog_arena, arena) =>
                            {
                                Some((sq.root, copy_vec(handle_bytes(&self.catalog_arena, t.name))))
                            }
                            _ => None,
                        };
                        Ok(Plan::DropTable {
                            root: Some(t.root),
                            index_roots,
                            seq,
                        })
                    }
                }
            }
            #[cfg(not(feature = "write"))]
            Ast::Update { .. } | Ast::Delete { .. } | Ast::DropTable { .. } => {
                Err(Error::Unsupported)
            }
        }
    }

    /// Name `h` as a message gives it: with the database the statement
    /// wrote before it, or, on the TEMP or an attached connection (which
    /// runs the text with that cut), this one's.
    #[inline(always)]
    pub(crate) fn qn<'a>(&'a self, arena: &'a Arena, h: crate::arena::ABytes) -> Qn<'a> {
        #[cfg(feature = "error_text")]
        let db = {
            #[cfg(feature = "attach")]
            let own = self.alias.as_ref().map(AVec::as_slice);
            #[cfg(not(feature = "attach"))]
            let own: Option<&[u8]> = None;
            let own = own.or(self.is_temp.then_some(&b"temp"[..]));
            // (A trigger program's names are its database's.)
            #[cfg(feature = "triggers")]
            let prog = self.trig.fix_main.get();
            #[cfg(not(feature = "triggers"))]
            let prog = false;
            let prog = prog && !self.text_only();
            match own {
                Some(o) if prog || arena.cut_before(h).unwrap_or(!self.is_temp) => Some(o),
                None if prog => Some(&b"main"[..]),
                _ => arena.qualifier(h),
            }
        };
        #[cfg(not(feature = "error_text"))]
        let db = None;
        Qn(db, handle_bytes(arena, h))
    }

    /// The pin finds the name a CREATE TABLE / INDEX / VIEW takes in
    /// use when it prepares the statement (the step looks again: a
    /// statement may wait while its name is taken).
    #[cfg(feature = "error_text")]
    fn name_taken(&self, arena: &Arena, ast: &Ast, n: &[u8]) -> Result<(), S::Error> {
        let ca = &self.catalog_arena;
        let (index, name, soft) = match ast {
            Ast::CreateTable {
                name,
                if_not_exists,
                ..
            }
            | Ast::CreateView {
                name,
                if_not_exists,
                ..
            } => (false, *name, *if_not_exists),
            // (Its table comes first: `no such table`.)
            Ast::CreateIndex {
                name,
                table,
                if_not_exists,
                ..
            } if self.catalog.find(ca, handle_bytes(arena, *table)).is_some() => {
                (true, *name, *if_not_exists)
            }
            _ => return Ok(()),
        };
        match self.catalog.taken(ca, n) {
            None => Ok(()),
            Some(i) if i == index && soft => Ok(()),
            Some(true) if index => Err(says!(
                arena,
                DuplicateIndex,
                "index {} already exists",
                Nm(n)
            )),
            Some(true) => Err(says!(
                arena,
                DuplicateIndex,
                "there is already an index named {}",
                Nm(n)
            )),
            Some(false) if index => Err(says!(
                arena,
                DuplicateTable,
                "there is already a table named {}",
                Nm(n)
            )),
            Some(false) => Err(says!(
                @at n;
                arena,
                DuplicateTable,
                "{} {} already exists",
                if self.catalog.find_view(ca, n).is_some() {
                    "view"
                } else {
                    "table"
                },
                Nm(arena.written(name))
            )),
        }
    }

    /// The schema table of this database, as the pin's messages name it.
    #[cfg(feature = "sql")]
    const fn schema_name(&self) -> &'static [u8] {
        if cfg!(feature = "error_text") && self.is_temp {
            b"sqlite_temp_master"
        } else {
            b"sqlite_master"
        }
    }

    /// `n`, an object of this database.
    #[cfg(feature = "error_text")]
    fn qn_in<'a>(&'a self, n: &'a [u8]) -> Qn<'a> {
        #[cfg(feature = "attach")]
        if let Some(own) = &self.alias {
            return Qn(Some(own.as_slice()), n);
        }
        Qn(Some(if self.is_temp { b"temp" } else { b"main" }), n)
    }

    /// Whether this is the connection ALTER TABLE resolves the TEMP
    /// database's texts on, whose names are the text's as written.
    #[cfg(feature = "error_text")]
    const fn text_only(&self) -> bool {
        #[cfg(feature = "temp_triggers")]
        return self.trig.scratch.is_some();
        #[cfg(not(feature = "temp_triggers"))]
        false
    }

    /// Whether this is an attached database's connection.
    #[cfg(feature = "error_text")]
    const fn is_other(&self) -> bool {
        #[cfg(feature = "attach")]
        return self.alias.is_some();
        #[cfg(not(feature = "attach"))]
        false
    }

    /// `no_such_source`, with this database's name when the router cut
    /// it.
    #[cfg(feature = "sql")]
    #[inline(always)]
    fn no_such_from(&self, arena: &Arena, s: &crate::sql::FromSource) -> Error<S::Error> {
        #[cfg(feature = "error_text")]
        if !s.in_temp && (!s.qualified || self.is_other()) {
            let q = if s.qualified {
                self.qn_in(handle_bytes(arena, s.table))
            } else {
                self.qn(arena, s.table)
            };
            if q.0.is_some() {
                return says!(arena, UnknownTable, "no such table: {q}");
            }
        }
        no_such_source(arena, s)
    }

    /// The view `n` names, spelled as it was created.
    #[cfg(feature = "write")]
    fn view_name<'a>(&'a self, arena: &'a Arena, n: &'a [u8]) -> &'a [u8] {
        let _ = arena;
        self.catalog
            .find_view(&self.catalog_arena, n)
            .map_or(n, |v| handle_bytes(&self.catalog_arena, v.name))
    }

    /// The table an UPDATE/DELETE writes to: a view is refused
    /// with `IsView` (the oracle: "cannot modify ... because it
    /// is a view"), a missing name with `UnknownTable`.
    #[cfg(feature = "write")]
    fn write_table(
        &self,
        arena: &Arena,
        table: &crate::arena::ABytes,
    ) -> Result<&crate::schema::TableDef, S::Error> {
        let tname = handle_bytes(arena, *table);
        // v0.16, every profile: as for INSERT.
        if self.catalog.trigger_blocked(&self.catalog_arena, tname) {
            return Err(Error::Schema {
                kind: SchemaKind::TableHasTriggers,
            });
        }
        match self.catalog.find(&self.catalog_arena, tname) {
            Some(t) => t.usable(),
            None => {
                if self.catalog.find_view(&self.catalog_arena, tname).is_some() {
                    return Err(says!(
                        arena,
                        IsView,
                        "cannot modify {} because it is a view",
                        Nm(self.view_name(arena, tname))
                    ));
                }
                Err(crate::error::named_q!(
                    arena,
                    UnknownTable,
                    "no such table: ",
                    self,
                    *table,
                    tname
                ))
            }
        }
    }

    /// Plan `CREATE TABLE name AS SELECT ...` (v0.16, `sql`):
    /// the SELECT plans as a subquery against the empty scope;
    /// the new table's columns take the pin's names (alias, else
    /// the column's own name — `rowid` for a rowid reference, or
    /// the rowid-alias column's name — else the expression text;
    /// duplicates suffixed `:1`, `:2`, ...) and the affinity of
    /// each result item (`sqlite3ExprAffinity`, with the pin's
    /// demotion across compound cores), which also gives the
    /// declared type in the derived schema text.
    #[cfg(feature = "sql")]
    fn plan_create_as(
        &self,
        arena: &Arena,
        tname: &[u8],
        sel: &SelectStmt,
    ) -> Result<Plan, S::Error> {
        use crate::record::Affinity;
        let plan = self.plan_subquery(sel, arena, &[])?;
        crate::query::lead_colls::<S::Error>(&plan)?;
        let w = plan.width();
        let mut names = self.result_col_names(&plan, (0, 0))?;
        let mut affs: AVec<Affinity> = AVec::new();
        let mut flex = AVec::new();
        for i in 0..w {
            flex.push(crate::rules::flex_col(&plan, i));
            let item = plan.items.as_slice().get(i);
            // Demoted across compound cores; a numeric CAST is the
            // pin's FLEXNUM, declared ` NUM`.
            let aff = crate::rules::compound_affinity(
                item.and_then(crate::query::item_result_affinity),
                &plan,
                plan.compound.as_slice(),
                i,
            )
            .unwrap_or(Affinity::Blob);
            affs.push(aff);
        }
        crate::rules::unique_names::<S::Error>(names.as_mut_slice())?;
        let mut cols = AVec::new();
        for (n, a) in names.iter().zip(affs.iter()) {
            cols.push((n.clone(), *a));
        }
        Ok(Plan::CreateTableAs {
            select: Some(Box::new(plan)),
            sql: crate::rules::ctas_sql(tname, cols.as_slice()),
            affs,
            flex,
        })
    }

    /// A planned SELECT's result column names the pin's way
    /// (`sqlite3ColumnsFromExprList`; v0.16): an alias, else for an
    /// unaliased column reference (COLLATE skipped) its source's own
    /// column name — `A` and `s.A` name the column `a` —, for a
    /// rowid reference `rowid` or the rowid-alias column's name, else
    /// the result name (the expression's text). CREATE TABLE ... AS,
    /// derived tables, views and CTEs name their columns by it.
    /// Not made unique. `base` is the plan's enclosing scopes'
    /// `(width, source count)`, where its own slots begin.
    #[cfg(feature = "sql")]
    fn result_col_names(
        &self,
        plan: &crate::query::SubPlan,
        base: (usize, usize),
    ) -> Result<AVec<AVec<u8>>, S::Error> {
        // A core the flattener merged a subquery into named its
        // columns before the merge, as the pin does (v0.17,
        // `planner`).
        #[cfg(feature = "planner")]
        if !plan.view_names.is_empty() {
            return Ok(plan.view_names.clone());
        }
        self.col_names_of(
            plan.items.as_slice(),
            plan.sources.as_slice(),
            plan.result_names.as_slice(),
            plan.result_named.as_slice(),
            plan.width(),
            base,
        )
    }

    /// `result_col_names` over a core's parts (v0.17: also what the
    /// flattener records before it merges, `SubPlan::view_names`).
    #[cfg(feature = "sql")]
    #[allow(clippy::too_many_arguments)]
    fn col_names_of(
        &self,
        items: &[RExpr],
        sources: &[crate::query::SubSource],
        result_names: &[AVec<u8>],
        result_named: &[bool],
        width: usize,
        base: (usize, usize),
    ) -> Result<AVec<AVec<u8>>, S::Error> {
        let mut names: AVec<AVec<u8>> = AVec::new();
        for i in 0..width {
            let mut name = result_names.get(i).cloned().unwrap_or_default();
            let item = items.get(i);
            // The pin's `sqlite3ColumnsFromExprList` over the
            // resolved list: an unaliased column reference (COLLATE
            // and likely() skipped; parentheses are no node, unary `+`
            // is) takes
            // its table's own column name — `A` and `s.A` name the
            // column `a` —, a rowid reference `rowid` or the
            // rowid-alias column's name.
            let mut bare = item;
            loop {
                bare = match bare {
                    Some(RExpr::Collate(x, ..)) => Some(&**x),
                    Some(RExpr::Scalar(crate::query::ScalarFn::Likely, l)) => l.as_slice().first(),
                    _ => break,
                };
            }
            if !result_named.get(i).copied().unwrap_or(true) {
                match bare {
                    Some(RExpr::Rowid(src)) => {
                        name = copy_vec(b"rowid");
                        if let Some(sp) = src.checked_sub(base.1).and_then(|k| sources.get(k))
                            && let Some(a) = sp.rowid_alias
                            && let Some(n) = self.source_col_name(sp, a)?
                        {
                            name = n;
                        }
                    }
                    Some(RExpr::Column(slot, ..)) => {
                        let mut at = base.0;
                        for sp in sources.iter() {
                            if let Some(k) = slot.checked_sub(at).filter(|k| *k < sp.ncols) {
                                if let Some(n) = self.source_col_name(sp, k)? {
                                    name = n;
                                }
                                break;
                            }
                            at = at.saturating_add(sp.ncols);
                        }
                    }
                    // A name in double quotes that was a string
                    // (v0.17): the item as written.
                    Some(RExpr::Literal(OwnedValue::Text(t)))
                        if t.as_slice() == name.as_slice() =>
                    {
                        name = alter::quoted(t.as_slice());
                    }
                    _ => {}
                }
            }
            names.push(name);
        }
        Ok(names)
    }

    /// The name of column `k` of one planned FROM source (v0.16,
    /// CREATE TABLE ... AS SELECT naming): the table's column, or
    /// a derived table's (deduplicated) result column.
    #[cfg(feature = "sql")]
    fn source_col_name(
        &self,
        sp: &crate::query::SubSource,
        k: usize,
    ) -> Result<Option<AVec<u8>>, S::Error> {
        if let Some(d) = &sp.derived {
            let mut names = d.result_names.clone();
            crate::rules::unique_names::<S::Error>(names.as_mut_slice())?;
            return Ok(names.as_slice().get(k).cloned());
        }
        #[cfg(feature = "attach")]
        if sp.ext != 0 {
            return Ok(self.ext_col(sp.ext, k).map(|c| c.0));
        }
        #[cfg(feature = "sql")]
        if sp.temp
            && let Some(tc) = self.temp.as_deref()
        {
            return Ok(tc
                .catalog
                .tables
                .iter()
                .find(|t| t.root == sp.root)
                .and_then(|t| t.columns.as_slice().get(k))
                .map(|c| copy_vec(handle_bytes(&tc.catalog_arena, c.name))));
        }
        Ok(self
            .catalog
            .tables
            .iter()
            .find(|t| t.root == sp.root)
            .and_then(|t| t.columns.as_slice().get(k))
            .map(|c| copy_vec(handle_bytes(&self.catalog_arena, c.name))))
    }

    /// A table's CHECK / generated / STRICT rules resolved for
    /// one statement (v0.16); `None` for a table with none.
    #[cfg(feature = "query")]
    fn table_rules(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
    ) -> Result<Option<Box<crate::rules::TableRules>>, S::Error> {
        if !t.has_rules() {
            return Ok(None);
        }
        let ca = &self.catalog_arena;
        let mut specs = AVec::new();
        for c in t.columns.iter() {
            specs.push(crate::rules::ColSpec {
                name: handle_bytes(ca, c.name),
                affinity: c.affinity,
                decl: handle_bytes(ca, c.decl),
                gen_text: c.gen_expr.map(|h| handle_bytes(ca, h)),
                stored: c.stored,
                coll: c.coll,
            });
        }
        let mut checks: AVec<&[u8]> = AVec::new();
        for h in t.checks.iter() {
            checks.push(handle_bytes(ca, *h));
        }
        // `PRAGMA ignore_check_constraints` (v0.16).
        #[cfg(feature = "sql")]
        if self.prag.ignore_checks {
            checks.clear();
        }
        #[cfg(feature = "pragma_settings")]
        for c in checks.iter() {
            self.trust_text(arena, c)?;
        }
        #[cfg(feature = "sql")]
        let strict = t.strict;
        #[cfg(not(feature = "sql"))]
        let strict = false;
        #[allow(unused_mut)]
        let mut rules = crate::rules::plan_rules::<S::Error>(
            arena,
            self.lim(),
            handle_bytes(ca, t.name),
            specs.as_slice(),
            t.rowid_alias,
            checks.as_slice(),
            strict,
            t.has_rowid(),
        )
        .map_err(|e| crate::error::stored(arena, e))?;
        #[cfg(feature = "sql")]
        if let Some(g) = rules.gcols.as_mut() {
            g.case_like = self.env.case_like.get();
            #[cfg(feature = "functions")]
            {
                g.calls = Some(self.env.notes.clone());
            }
        }
        // What a failed CHECK's message names (v0.17, #54).
        #[cfg(feature = "sql")]
        if !rules.checks.is_empty() {
            rules.labels = errname::check_labels::<S::Error>(handle_bytes(ca, t.sql), arena);
        }
        Ok(Some(Box::new(rules)))
    }

    /// One column's DEFAULT value for a statement (v0.16): the
    /// catalog literal, or — for an expression the catalog could
    /// not fold — its evaluation now (reading the clock if it
    /// names one; an unknown function errors here, as on the
    /// pin, only because the default is needed).
    #[cfg(feature = "query")]
    fn column_default(
        &self,
        arena: &Arena,
        c: &crate::schema::Column,
        clock: &mut crate::rules::Clock,
    ) -> Result<OwnedValue, S::Error> {
        match c.default_expr {
            Some(h) => crate::rules::eval_default::<S::Error>(
                handle_bytes(&self.catalog_arena, h),
                arena,
                self.lim(),
                clock,
                Some(&self.env),
            )
            .map(|v| v.0),
            None => Ok(literal_owned(&self.catalog_arena, c.default)),
        }
    }

    /// `column_default` for an INSERT (v0.16 review fix, `sql`):
    /// also the prepared expression when the default reads
    /// connection state, for `InsCol::per_row`; and whether the value
    /// has the JSON subtype.
    #[cfg(feature = "sql")]
    #[allow(clippy::type_complexity)]
    fn column_default_per_row(
        &self,
        arena: &Arena,
        c: &crate::schema::Column,
        clock: &mut crate::rules::Clock,
    ) -> Result<((OwnedValue, crate::rules::IsJson), Option<(RExpr, RowData)>), S::Error> {
        let Some(h) = c.default_expr else {
            let v = literal_owned(&self.catalog_arena, c.default);
            return Ok(((v, Default::default()), None));
        };
        #[cfg(feature = "pragma_settings")]
        self.trust_text(arena, handle_bytes(&self.catalog_arena, h))?;
        let (r, row) = crate::rules::prepare_default::<S::Error>(
            handle_bytes(&self.catalog_arena, h),
            arena,
            self.lim(),
            clock,
        )?;
        let v = crate::rules::eval_prepared_default::<S::Error>(&r, &row, Some(&self.env))?;
        let per_row = crate::query::any_scalar(&r, &crate::query::ScalarFn::nondeterministic)
            .then_some((r, row));
        Ok((v, per_row))
    }

    /// One FROM source description for resolving an UPDATE/DELETE
    /// statement's expressions (qualifier = alias if given, else
    /// the table name — SQLite's rule, as in plan_query).
    #[cfg(feature = "write")]
    fn single_source(
        &self,
        t: &crate::schema::TableDef,
        qualifier: &[u8],
    ) -> (AVec<crate::query::SourceDesc>, AVec<usize>) {
        let mut cols = AVec::new();
        for c in t.columns.iter() {
            cols.push((
                copy_vec(handle_bytes(&self.catalog_arena, c.name)),
                c.affinity,
            ));
        }
        let mut sources = AVec::new();
        let mut src =
            crate::query::SourceDesc::new(copy_vec(qualifier), cols, t.rowid_alias, t.has_rowid());
        src.colls = table_colls(t);
        #[cfg(feature = "sql")]
        {
            src.db = self.db_no();
        }
        #[cfg(feature = "attach")]
        {
            src.dbname = self.own_dbname();
        }
        sources.push(src);
        let mut offsets = AVec::new();
        offsets.push(0);
        (sources, offsets)
    }

    /// Index plans for a write on `tname` (v0.3 INSERT, v0.5
    /// UPDATE / DELETE): an index hipp cannot maintain refuses the
    /// write rather than let it silently desynchronise (schema.rs);
    /// an expression or partial index (v0.16, `expr_index`) is
    /// resolved here, so one hipp cannot compute refuses it too.
    /// Most recently created first, as the pin walks its
    /// (prepended) index list (v0.16 review fix: which REPLACE
    /// victim goes first shows in its DELETE triggers).
    #[cfg(feature = "indexes")]
    /// With `functions`, an index ordered by a collation that is not
    /// defined is an error, but for an UPDATE that leaves its key alone
    /// (`assigned`: the columns it sets, and whether the rowid).
    fn write_index_plans(
        &self,
        arena: &Arena,
        tname: &[u8],
        #[cfg(feature = "functions")] assigned: Option<(AVec<bool>, bool)>,
    ) -> Result<AVec<IndexPlan>, S::Error> {
        let _ = arena;
        let mut out: AVec<IndexPlan> = AVec::new();
        for ix in self.catalog.indexes_for(&self.catalog_arena, tname) {
            #[cfg(feature = "functions")]
            if ix.coll_missing()
                && ix.ext.is_none()
                && let Some((m, false)) = &assigned
                && !ix
                    .columns
                    .iter()
                    .any(|c| c.col.is_none_or(|c| m.as_slice().get(c) != Some(&false)))
            {
                continue;
            }
            if ix.opaque {
                return Err(ix.unusable());
            }
            #[cfg(feature = "expr_index")]
            let ext = match self.catalog.find(&self.catalog_arena, tname) {
                Some(t) => self.index_ext(arena, t, ix)?,
                None => None,
            };
            let mut cols = AVec::new();
            let mut desc = AVec::new();
            for c in ix.columns.iter() {
                let p = IdxColPlan {
                    col: c.col,
                    desc: c.desc,
                    coll: c.coll,
                };
                desc.push(p.order());
                cols.push(p);
            }
            out.push(IndexPlan {
                root: ix.root,
                unique: ix.unique,
                cols,
                desc,
                #[cfg(feature = "expr_index")]
                ext,
                #[cfg(feature = "sql")]
                own: ix.conflict,
                #[cfg(feature = "sql")]
                act: ConflictAction::Abort,
            });
        }
        out.as_mut_slice().reverse();
        Ok(out)
    }

    /// The subquery planner handed to `resolve_scoped` (v0.6):
    /// stacks the containing query's scope group onto the
    /// enclosing groups and plans the subquery against the
    /// combined scope. Without the `sql` feature the planner
    /// always fails — the parser never produces subquery nodes
    /// there, so it is never actually called.
    #[cfg(feature = "query")]
    fn sub_planner<'a>(
        &'a self,
        arena: &'a Arena,
    ) -> impl FnMut(
        &SelectStmt,
        &crate::query::ScopeGroup,
        &[crate::query::ScopeGroup],
    ) -> Result<crate::query::SubPlan, S::Error>
    + 'a {
        #[cfg(feature = "sql")]
        {
            move |stmt: &SelectStmt,
                  cur: &crate::query::ScopeGroup,
                  enclosing: &[crate::query::ScopeGroup]| {
                let mut full: AVec<crate::query::ScopeGroup> = AVec::new();
                full.push(cur.clone());
                for g in enclosing {
                    full.push(g.clone());
                }
                self.plan_subquery(stmt, arena, full.as_slice())
            }
        }
        #[cfg(not(feature = "sql"))]
        {
            let _ = arena;
            move |_: &SelectStmt, _: &crate::query::ScopeGroup, _: &[crate::query::ScopeGroup]| {
                Err(Error::Unsupported)
            }
        }
    }

    /// Resolve one GROUP BY / HAVING / ORDER BY term (v0.4,
    /// scoped in v0.6, per-clause rules v0.16 — the pin's
    /// `resolveOrderGroupBy`):
    ///
    /// - ORDER BY / GROUP BY: an integer literal that fits the
    ///   pin's 32-bit "is integer" test is an output ordinal —
    ///   outside 1..=items it is an error (it used to sort by a
    ///   constant silently). HAVING has no ordinals: `HAVING 1`
    ///   is the constant 1 (it used to read item 1).
    /// - A bare name equal to an item alias: ORDER BY takes the
    ///   alias first; GROUP BY and HAVING only when no source
    ///   of the current scope has a column so named (a real
    ///   column shadows the alias there — the pin groups
    ///   `SELECT a+1 AS b ... GROUP BY b` by the column `b`).
    /// - Anything else resolves as an ordinary expression
    ///   (under `sql` the scope's aliases are visible inside it).
    #[cfg(feature = "query")]
    #[allow(clippy::too_many_arguments)]
    fn resolve_term(
        &self,
        e: &Expr,
        clause: TermClause,
        arena: &Arena,
        items: &[RExpr],
        aliases: &[Option<AVec<u8>>],
        cur: &crate::query::ScopeGroup,
        enclosing: &[crate::query::ScopeGroup],
        planner: crate::query::SubPlanner<'_, S::Error>,
    ) -> Result<RExpr, S::Error> {
        // `<term> COLLATE name` (v0.16, `sql`): the term's own
        // ordinal / alias rules apply to the operand and the
        // collation stays on top (the pin's `resolveAlias`
        // keeps it), so `ORDER BY 1 COLLATE NOCASE` sorts item 1
        // by NOCASE.
        #[cfg(feature = "sql")]
        if let Expr::Collate(inner, c, i) = e {
            let r = self.resolve_term(
                inner, clause, arena, items, aliases, cur, enclosing, planner,
            )?;
            return Ok(RExpr::Collate(Box::new(r), *c, *i));
        }
        if clause != TermClause::Having
            && let Expr::Literal(Literal::Integer(n)) = e
            && (-0x7fff_ffff..=0x7fff_ffff).contains(n)
        {
            // An ALTER TABLE reading a stored statement's names does not
            // look at the item (the pin's `IN_RENAME_OBJECT`).
            #[cfg(feature = "sql")]
            if self.uncoded.get() {
                return Ok(RExpr::Literal(OwnedValue::Null));
            }
            return usize::try_from(*n)
                .ok()
                .and_then(|k| k.checked_sub(1))
                .and_then(|k| items.get(k))
                .cloned()
                .ok_or(Error::Schema {
                    kind: SchemaKind::TermOutOfRange,
                });
        }
        if let Expr::Column {
            table: None, name, ..
        } = e
        {
            let nb = handle_bytes(arena, *name);
            if let Some(item) = aliases
                .iter()
                .position(|a| a.as_ref().is_some_and(|x| eq_ci(x.as_slice(), nb)))
                .and_then(|idx| items.get(idx))
                && (clause == TermClause::Order
                    || crate::query::resolve_column_in_group::<S::Error>(cur, None, nb).is_none())
            {
                return Ok(item.clone());
            }
        }
        crate::query::resolve_scoped::<S::Error>(e, arena, cur, enclosing, planner)
    }

    /// Stamp a freshly planned subquery with its node id and
    /// its uncorrelated verdict (v0.13): `base_width` /
    /// `base_src` are the enclosing scopes' combined width and
    /// source count — the absolute threshold below which a
    /// reference is bound to an enclosing scope.
    #[cfg(feature = "sql")]
    fn stamp_subplan(&self, plan: &mut crate::query::SubPlan, base_width: usize, base_src: usize) {
        let id = self.next_subplan_id.get();
        // Wrapping past usize::MAX would take 2^64 plans; skip 0,
        // which marks an unstamped plan.
        self.next_subplan_id.set(id.wrapping_add(1).max(1));
        plan.id = id;
        plan.uncorrelated = crate::query::plan_is_uncorrelated(plan, base_width, base_src);
    }

    /// Plan one subquery (v0.6) against the combined scope:
    /// `enclosing` holds the scope groups of every textually
    /// enclosing query, nearest first, with absolute slot/source
    /// numbering into the combined evaluation row. The
    /// subquery's own sources are numbered after all enclosing
    /// sources. Mirrors `plan_query`, including term resolution
    /// and the aggregate-argument subquery rule.
    #[cfg(feature = "sql")]
    fn plan_subquery(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Result<crate::query::SubPlan, S::Error> {
        self.plan_subquery_keyed(stmt, arena, enclosing)
            .map(|(p, _)| p)
    }

    /// `plan_subquery`, also returning the head core's compound
    /// ORDER BY matching data (v0.16; a compound tail core is
    /// planned through this to supply its own).
    #[cfg(feature = "sql")]
    fn plan_subquery_keyed(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Result<(crate::query::SubPlan, CompKeys), S::Error> {
        use crate::query::SubPlan;
        #[cfg(feature = "planner")]
        if let Some(s) = self.unfold(stmt, arena, enclosing) {
            return match self.plan_subquery_keyed(&s, arena, enclosing) {
                Err(_) => self.plan_subquery_keyed(&unfold::unmarked(stmt), arena, enclosing),
                r => r,
            };
        }
        #[cfg(feature = "planner")]
        let numbered = self.numbered(stmt, arena);
        #[cfg(feature = "planner")]
        let stmt = numbered.as_deref().unwrap_or(stmt);
        let (base_width, base_src) = crate::query::ScopeGroup::stack_end(enclosing);
        // A VALUES core (v0.9): no sources of its own; the rows
        // resolve against the enclosing scopes alone.
        #[cfg(feature = "sql")]
        if !stmt.values.is_empty() {
            let (values, keys) = self.plan_values(stmt, arena, base_src, enclosing)?;
            let width = keys.names.len();
            let (compound, comp_order) = if stmt.compound.is_empty() {
                (AVec::new(), AVec::new())
            } else {
                self.plan_sub_compound(
                    stmt,
                    arena,
                    enclosing,
                    &keys,
                    width,
                    #[cfg(feature = "expr_index")]
                    core_colls(&[], values.as_slice()),
                )?
            };
            let mut result_names: AVec<AVec<u8>> = AVec::new();
            let mut result_affs: AVec<Option<crate::record::Affinity>> = AVec::new();
            let mut result_named = AVec::new();
            for n in keys.names.iter() {
                result_names.push(n.clone().unwrap_or_default());
                result_affs.push(None);
                result_named.push(false);
            }
            let mut plan = SubPlan {
                sources: AVec::new(),
                items: AVec::new(),
                filter: None,
                group_by: AVec::new(),
                having: None,
                order_by: AVec::new(),
                distinct: false,
                limit: self.plan_limit(stmt.limit.as_deref(), arena)?,
                offset: self.plan_limit(stmt.offset.as_deref(), arena)?,
                has_agg: false,
                compound,
                values,
                comp_order,
                #[cfg(feature = "sql")]
                comp_sub: comp_sub(stmt),
                #[cfg(feature = "planner")]
                nest: stmt.nest.clone(),
                #[cfg(feature = "planner")]
                written: None,
                #[cfg(feature = "planner")]
                backwards: false,
                result_names,
                #[cfg(feature = "json")]
                gen_slots: AVec::new(),
                result_affs,
                result_named,
                id: 0,
                uncorrelated: false,
                scalar_col: 0,
                rec: None,
                mat: 0,
                real_cols: AVec::new(),
                ob_refs: AVec::new(),
                vchain: stmt.vchain,
                #[cfg(feature = "explain")]
                sel: stmt.sel,
                #[cfg(feature = "planner")]
                view_names: AVec::new(),
                #[cfg(feature = "nested_from")]
                cols_in: AVec::new(),
                #[cfg(feature = "planner")]
                is_cte: false,
                #[cfg(feature = "planner")]
                lazy: false,
                #[cfg(feature = "planner")]
                grp: 0,
                #[cfg(feature = "planner")]
                in_loop: false,
                #[cfg(feature = "planner")]
                nrow: -1,
            };
            self.stamp_subplan(&mut plan, base_width, base_src);
            return Ok((plan, keys));
        }
        #[cfg(feature = "expr_index")]
        if !stmt.compound.is_empty() {
            self.merge_core.set(merge_member(stmt, 0));
        }
        let core = self.plan_core(stmt, arena, enclosing)?;
        #[cfg(feature = "planner")]
        let nrow = self.plan_out.get();
        #[cfg(feature = "sql")]
        let (compound, comp_order) = if stmt.compound.is_empty() {
            (AVec::new(), AVec::new())
        } else {
            self.plan_sub_compound(
                stmt,
                arena,
                enclosing,
                &core.keys,
                core.items.len(),
                #[cfg(feature = "expr_index")]
                core_colls(core.items.as_slice(), &[]),
            )?
        };
        #[cfg(not(feature = "sql"))]
        let (compound, comp_order): SubCompoundParts = (AVec::new(), AVec::new());
        #[cfg(feature = "sql")]
        let ob_refs = written_refs(
            stmt,
            arena,
            core.result_names.as_slice(),
            core.result_named.as_slice(),
        );
        let mut plan = SubPlan {
            sources: core.sources,
            items: core.items,
            filter: core.filter,
            group_by: core.group_by,
            having: core.having,
            order_by: core.order_by,
            distinct: stmt.distinct,
            limit: core.limit,
            offset: core.offset,
            has_agg: core.has_agg,
            compound,
            values: AVec::new(),
            comp_order,
            #[cfg(feature = "sql")]
            comp_sub: comp_sub(stmt),
            #[cfg(feature = "planner")]
            nest: stmt.nest.clone(),
            #[cfg(feature = "planner")]
            written: None,
            #[cfg(feature = "planner")]
            backwards: false,
            result_names: core.result_names,
            #[cfg(feature = "json")]
            gen_slots: core.gen_slots,
            result_affs: core.result_affs,
            result_named: core.result_named,
            id: 0,
            uncorrelated: false,
            scalar_col: 0,
            #[cfg(feature = "sql")]
            rec: None,
            #[cfg(feature = "sql")]
            mat: 0,
            #[cfg(feature = "sql")]
            real_cols: AVec::new(),
            #[cfg(feature = "sql")]
            ob_refs,
            #[cfg(feature = "sql")]
            vchain: false,
            #[cfg(feature = "explain")]
            sel: stmt.sel,
            #[cfg(feature = "planner")]
            view_names: core.view_names,
            #[cfg(feature = "nested_from")]
            cols_in: core.nest,
            #[cfg(feature = "planner")]
            is_cte: false,
            #[cfg(feature = "planner")]
            lazy: false,
            #[cfg(feature = "planner")]
            grp: 0,
            #[cfg(feature = "planner")]
            in_loop: false,
            #[cfg(feature = "planner")]
            nrow,
        };
        // A compound's cores sort by its ORDER BY (and, under
        // UNION / INTERSECT / EXCEPT, every column) on the pin,
        // which copies their window columns (v0.16 review fix,
        // `window`; see `window::compound_sorts`).
        #[cfg(feature = "window")]
        if !plan.compound.is_empty() {
            let mut ops = AVec::new();
            for (op, _) in plan.compound.iter() {
                ops.push(*op);
            }
            let mut cols = AVec::new();
            for (j, _) in plan.comp_order.iter() {
                cols.push(*j);
            }
            let sorts =
                crate::window::compound_sorts(ops.as_slice(), cols.as_slice(), plan.items.len());
            let mut it = sorts.iter();
            if let Some(c) = it.next() {
                crate::window::compound_copies(
                    plan.items.as_mut_slice(),
                    &mut plan.order_by,
                    c.as_slice(),
                    plan.distinct,
                );
            }
            for ((_, t), c) in plan.compound.as_mut_slice().iter_mut().zip(it) {
                crate::window::compound_copies(
                    t.items.as_mut_slice(),
                    &mut t.order_by,
                    c.as_slice(),
                    t.distinct,
                );
            }
        }
        self.stamp_subplan(&mut plan, base_width, base_src);
        Ok((plan, core.keys))
    }

    /// Resolve a VALUES core's rows (v0.9; shared by top-level
    /// and subquery planning since v0.16) against `enclosing`,
    /// with its compound ORDER BY keys: the `column1`, ...
    /// names, no FROM scope.
    #[cfg(feature = "sql")]
    fn plan_values(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        base_src: usize,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Result<(AVec<AVec<RExpr>>, CompKeys), S::Error> {
        use crate::query::{ScopeGroup, no_agg, resolve_scoped};
        let cur = ScopeGroup::new(AVec::new(), AVec::new(), base_src);
        let mut planner = self.sub_planner(arena);
        let mut rows_r: AVec<AVec<RExpr>> = AVec::new();
        let mut width: Option<usize> = None;
        for r in stmt.values.iter() {
            match width {
                None => width = Some(r.len()),
                Some(w) if w != r.len() => {
                    return Err(says!(
                        arena,
                        ColumnCountMismatch,
                        "all VALUES must have the same number of terms"
                    ));
                }
                _ => {}
            }
            let mut rr = AVec::new();
            // Each VALUES row is a SELECT core of its own on the pin:
            // its window calls (v0.16, `window`) run over that one
            // row.
            #[cfg(feature = "window")]
            {
                cur.win.ok.set(true);
                cur.win.next.set(0);
            }
            for e in r.iter() {
                let re = resolve_scoped::<S::Error>(e, arena, &cur, enclosing, &mut planner)?;
                // (The pin runs a lone row that aggregates.)
                no_agg(arena, e, &re, true)?;
                rr.push(re);
            }
            #[cfg(feature = "window")]
            {
                cur.win.ok.set(false);
                crate::window::classify(rr.as_mut_slice(), &mut []);
            }
            rows_r.push(rr);
        }
        // `columnN`, but a column reference in the first row (an
        // enclosing query's, a trigger's `new.k`) names its column, as
        // the pin's `sqlite3ColumnsFromExprList` names a select's
        // (v0.17: `(VALUES (t.r), (2))` has a column `r`).
        let mut names = AVec::new();
        for i in 0..width.unwrap_or(0) {
            let mut e = rows_r.as_slice().first().and_then(|r| r.as_slice().get(i));
            while let Some(RExpr::Collate(x, ..)) = e {
                e = Some(&**x);
            }
            // As written.
            let mut x = stmt
                .values
                .as_slice()
                .first()
                .and_then(|r| r.as_slice().get(i));
            while let Some(Expr::Collate(y, ..)) = x {
                x = Some(&**y);
            }
            let outer = match e {
                Some(RExpr::Column(slot, ..)) => enclosing.iter().find_map(|g| {
                    g.sources.iter().zip(g.offsets.iter()).find_map(|(s, o)| {
                        s.columns
                            .as_slice()
                            .get(slot.checked_sub(*o)?)
                            .map(|(n, _)| n.clone())
                    })
                }),
                // (`rowid` as written, else the rowid alias's name.)
                Some(RExpr::Rowid(src)) => Some(
                    enclosing
                        .iter()
                        .find_map(|g| {
                            let s = g.sources.as_slice().get(src.checked_sub(g.first_src)?)?;
                            s.columns
                                .as_slice()
                                .get(s.rowid_alias?)
                                .map(|(n, _)| n.clone())
                        })
                        .filter(|_| {
                            matches!(x, Some(Expr::Column { name, .. })
                                if !crate::query::is_rowid_name(handle_bytes(arena, *name)))
                        })
                        .unwrap_or_else(|| copy_vec(b"rowid")),
                ),
                #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
                _ => match x {
                    Some(Expr::TrigValue(.., Some(n), _)) => {
                        Some(copy_vec(handle_bytes(arena, **n)))
                    }
                    _ => None,
                },
                #[cfg(not(any(feature = "triggers", feature = "foreign_keys")))]
                _ => None,
            };
            names.push(Some(outer.unwrap_or_else(|| values_col_name(i))));
        }
        // A co-routine is read through a FROM subquery on the pin,
        // whose column types look its first row's collations up
        // (v0.17; a chain's rows are cores of their own).
        #[cfg(feature = "sql")]
        if rows_r.len() > 1 && !stmt.vchain {
            crate::query::lead_row::<S::Error>(
                rows_r.as_slice().first().map_or(&[], |r| r.as_slice()),
            )?;
        }
        let colls = core_colls(&[], rows_r.as_slice());
        Ok((
            rows_r,
            CompKeys {
                names,
                items: AVec::new(),
                scope: cur,
                colls,
            },
        ))
    }

    /// Plan one subquery statement's compound tail (v0.9):
    /// each tail core plans against the same enclosing scopes;
    /// all cores must match the head's width (the pin: "SELECTs
    /// to the left and right of UNION do not have the same
    /// number of result columns"). The statement's ORDER BY
    /// resolves to output-column indices over every core's
    /// `CompKeys`, head first.
    #[cfg(feature = "sql")]
    fn plan_sub_compound(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
        head: &CompKeys,
        width: usize,
        #[cfg(feature = "expr_index")] mut seen: AVec<Option<crate::record::Coll>>,
    ) -> Result<SubCompoundParts, S::Error> {
        let mut tails: AVec<(crate::sql::CompoundOp, Box<crate::query::SubPlan>)> = AVec::new();
        let mut keys: AVec<CompKeys> = AVec::new();
        for (i, (op, core)) in stmt.compound.iter().enumerate() {
            #[cfg(feature = "expr_index")]
            if core.values.is_empty() {
                self.merge_core
                    .set(merge_member(stmt, i + 1).map(|(t, r, _)| (t, r, seen.clone())));
            }
            let _ = i;
            let (p, k) = self.plan_subquery_keyed(core, arena, enclosing)?;
            #[cfg(feature = "expr_index")]
            seen_colls(&mut seen, p.items.as_slice(), p.values.as_slice());
            if p.width() != width {
                return Err(compound_width(arena, *op, !core.values.is_empty()));
            }
            tails.push((*op, Box::new(p)));
            keys.push(k);
        }
        let comp_order = resolve_compound_order::<S::Error>(
            stmt.order_by.as_slice(),
            arena,
            head,
            keys.as_slice(),
            width,
            enclosing,
            stmt,
        )?;
        Ok((tails, comp_order))
    }

    /// Plan one top-level statement's compound tail (v0.9):
    /// the `plan_sub_compound` mirror for `QueryPlan`.
    #[cfg(feature = "sql")]
    fn plan_query_compound(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        head: &CompKeys,
        width: usize,
        #[cfg(feature = "expr_index")] mut seen: AVec<Option<crate::record::Coll>>,
    ) -> Result<QueryCompoundParts, S::Error> {
        let mut tails: AVec<(crate::sql::CompoundOp, Box<QueryPlan>)> = AVec::new();
        let mut keys: AVec<CompKeys> = AVec::new();
        for (i, (op, core)) in stmt.compound.iter().enumerate() {
            #[cfg(feature = "expr_index")]
            if core.values.is_empty() {
                self.merge_core
                    .set(merge_member(stmt, i + 1).map(|(t, r, _)| (t, r, seen.clone())));
            }
            let _ = i;
            let (p, k) = self.plan_query_keyed(core, arena)?;
            #[cfg(feature = "expr_index")]
            seen_colls(&mut seen, p.items.as_slice(), p.values.as_slice());
            if p.width != width {
                return Err(compound_width(arena, *op, !core.values.is_empty()));
            }
            tails.push((*op, Box::new(p)));
            keys.push(k);
        }
        let comp_order = resolve_compound_order::<S::Error>(
            stmt.order_by.as_slice(),
            arena,
            head,
            keys.as_slice(),
            width,
            &[],
            stmt,
        )?;
        Ok((tails, comp_order))
    }

    /// Resolve a `RETURNING` item list (v0.7) against one table:
    /// `*` expands to the table's columns, expressions resolve
    /// in the table's single-source scope (subqueries plan
    /// against it as their enclosing scope), and aggregates are
    /// refused — the oracle calls them a misuse in RETURNING.
    #[cfg(feature = "sql")]
    fn plan_returning(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        qualifier: &[u8],
        items: &AVec<SelectItem>,
    ) -> Result<AVec<RExpr>, S::Error> {
        let (sources, offsets) = self.single_source(t, qualifier);
        self.plan_returning_in(arena, sources, offsets, items)
    }

    /// `plan_returning` over the given source (v0.16: also a view's
    /// columns, for a write through INSTEAD OF triggers).
    #[cfg(feature = "sql")]
    pub(super) fn plan_returning_in(
        &self,
        arena: &Arena,
        sources: AVec<crate::query::SourceDesc>,
        offsets: AVec<usize>,
        items: &AVec<SelectItem>,
    ) -> Result<AVec<RExpr>, S::Error> {
        use crate::query::resolve_plain;
        let mut cur = crate::query::ScopeGroup::new(sources, offsets, 0);
        cur.agg_owner = false;
        // The pin's RETURNING row is no schema object: `main.t.col`
        // is "no such column" there (v0.16).
        #[cfg(feature = "sql")]
        for s in cur.sources.as_mut_slice() {
            s.db = 0;
        }
        let mut planner = self.sub_planner(arena);
        let mut out = AVec::new();
        for it in items.iter() {
            match it {
                SelectItem::Star(_) => {
                    let src = &cur.sources.as_slice()[0];
                    // A virtual table's hidden columns are not in `*`.
                    #[cfg(feature = "vtab")]
                    let n = match src.vt_visible {
                        0 => src.columns.len(),
                        v => v,
                    };
                    #[cfg(not(feature = "vtab"))]
                    let n = src.columns.len();
                    for ci in 0..n {
                        out.push(src.column_ref(&cur, 0, ci));
                    }
                }
                // The pin refuses `t.*` in RETURNING (v0.16 review
                // fix: hipp used to expand it).
                #[cfg(feature = "nested_from")]
                SelectItem::Nested => {}
                SelectItem::TableStar(_) => {
                    return Err(Error::Schema {
                        kind: SchemaKind::ReturningTableStar,
                    });
                }
                SelectItem::Expr(e, _, _) => {
                    let r = resolve_plain::<S::Error>(e, arena, &cur, &[], &mut planner)?;
                    out.push(r);
                }
            }
        }
        // The pin's "too many columns in result set" (v0.16 review
        // fix, ungated): a RETURNING list is a result set, counted
        // once `*` is expanded and checked before any row changes.
        if out.len() > crate::sql::parser::MAX_COLUMN {
            return Err(Error::Schema {
                kind: SchemaKind::TooManyColumns,
            });
        }
        #[cfg(feature = "json")]
        for e in out.as_mut_slice() {
            if crate::query::has_sub(e) {
                crate::jsub::place_in(e, &row_gens(cur.width(), 0), false);
            }
        }
        Ok(out)
    }

    /// Plan an upsert clause (v0.7): resolve and validate the
    /// conflict target, then resolve the DO UPDATE assignments
    /// and filter against (original row, excluded row) scopes.
    #[cfg(feature = "sql")]
    fn plan_upsert(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        tname: &[u8],
        upsert: &crate::sql::Upsert,
    ) -> Result<UpsertPlan, S::Error> {
        use crate::query::{ScopeGroup, SourceDesc, resolve_plain};
        #[cfg_attr(not(feature = "expr_index"), allow(unused_variables))]
        let target_pred = match &upsert.target_filter {
            // Oracle behaviour, probed in v0.7 (pinned 3.54.1):
            // the conflict-target WHERE is name-resolved (an
            // unknown column errors) but never evaluated — for a
            // non-partial index WHERE 0 arbitrates exactly like
            // WHERE 1; a partial index (v0.16, `expr_index`) is a
            // target only when it is the same expression as the
            // index's WHERE.
            Some(tf) => {
                let (sources, offsets) = self.single_source(t, tname);
                let cur = ScopeGroup::new(sources, offsets, 0);
                let mut planner = self.sub_planner(arena);
                let r = resolve_plain::<S::Error>(tf, arena, &cur, &[], &mut planner)?;
                Some(r)
            }
            None => None,
        };
        // v0.16 (`expr_index`): the index an expression target (or
        // a target with a WHERE) names, in the pin's order.
        #[cfg(feature = "expr_index")]
        let target_root = if upsert.target.is_empty() {
            None
        } else {
            self.upsert_ext_target(arena, t, tname, upsert, target_pred.as_ref())?
        };
        // Canonical target set: the rowid-alias column and the
        // rowid names all canonicalise to Target::Rowid.
        let canon = |this: &Self, name: &[u8]| -> Result<Target, S::Error> {
            match this.resolve_target(arena, t, name, false)? {
                Target::Col(i) if Some(i) == t.rowid_alias => Ok(Target::Rowid),
                other => Ok(other),
            }
        };
        let target = if upsert.target.is_empty() {
            None
        } else {
            let mut cols = AVec::new();
            #[cfg(feature = "expr_index")]
            let exprs = upsert.target_exprs.iter().any(|x| match x {
                None => false,
                // A name in double quotes that is a column's.
                Some(Expr::Column {
                    table: None, name, ..
                }) => self.target_of(t, handle_bytes(arena, *name)).is_none(),
                Some(_) => true,
            });
            #[cfg(not(feature = "expr_index"))]
            let exprs = false;
            for n in upsert.target.iter() {
                if !exprs {
                    cols.push(canon(self, handle_bytes(arena, *n))?);
                }
            }
            // The target must name the rowid / primary key or
            // exactly the key columns of one unique index (the
            // oracle: "ON CONFLICT clause does not match any
            // PRIMARY KEY or index" otherwise).
            let is_rowid = cols.len() == 1 && cols.as_slice()[0] == Target::Rowid;
            let mut matches_index = false;
            if !is_rowid {
                for ix in self.catalog.indexes_for(&self.catalog_arena, tname) {
                    if !ix.unique || !ix.plain() {
                        continue;
                    }
                    let mut keyset = AVec::new();
                    for c in ix.columns.iter() {
                        keyset.push((
                            match c.col {
                                None => Target::Rowid,
                                Some(i) if Some(i) == t.rowid_alias => Target::Rowid,
                                Some(i) => Target::Col(i),
                            },
                            c.coll,
                        ));
                    }
                    if keyset_matches(
                        cols.as_slice(),
                        upsert.target_colls.as_slice(),
                        keyset.as_slice(),
                    ) {
                        matches_index = true;
                        break;
                    }
                }
            }
            #[cfg(feature = "expr_index")]
            let matches_index = matches_index || target_root.is_some();
            if !is_rowid && !matches_index {
                return Err(
                    says!(@key Unsupported, Error::Unsupported; arena, "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"),
                );
            }
            Some(cols)
        };
        let (do_update, sets, filter) = match &upsert.action {
            crate::sql::UpsertAction::Nothing => (false, AVec::new(), None),
            crate::sql::UpsertAction::Update {
                assignments,
                filter: ufilter,
            } => {
                // Scope: the original row's group is current (so
                // bare names bind it); the proposed row sits in an
                // enclosing group under the qualifier `excluded`,
                // reached by qualified references only.
                let (sources, offsets) = self.single_source(t, tname);
                let cur = ScopeGroup::new(sources, offsets, 0);
                // The pin reads `excluded.<col>` as a register
                // reference: no column affinity and no column
                // collation (BINARY) in comparisons, whatever the
                // target column declares.
                let mut ex_cols = AVec::new();
                for c in t.columns.iter() {
                    ex_cols.push((
                        copy_vec(handle_bytes(&self.catalog_arena, c.name)),
                        crate::record::Affinity::Blob,
                    ));
                }
                let mut ex_sources = AVec::new();
                let mut ex =
                    SourceDesc::new(copy_vec(b"excluded"), ex_cols, t.rowid_alias, t.has_rowid());
                ex.registers = true;
                ex_sources.push(ex);
                let mut ex_offsets = AVec::new();
                ex_offsets.push(t.columns.len());
                let mut ex_group = ScopeGroup::new(ex_sources, ex_offsets, 1);
                ex_group.agg_owner = false;
                let enclosing = [ex_group];
                let mut planner = self.sub_planner(arena);
                let mut sets = AVec::new();
                for (colname, e) in assignments.iter() {
                    let target = canon(self, handle_bytes(arena, *colname))?;
                    if matches!(target, Target::Col(i) if t.columns.as_slice()[i].gen_expr.is_some())
                    {
                        return Err(says!(
                            arena,
                            GeneratedColumnWrite,
                            "cannot UPDATE generated column \"{}\"",
                            Nm(handle_bytes(arena, *colname))
                        ));
                    }
                    let r = resolve_plain::<S::Error>(
                        e,
                        arena,
                        &cur,
                        enclosing.as_slice(),
                        &mut planner,
                    )?;
                    sets.push((target, r));
                }
                let filter = match ufilter {
                    None => None,
                    Some(e) => {
                        let r = resolve_plain::<S::Error>(
                            e,
                            arena,
                            &cur,
                            enclosing.as_slice(),
                            &mut planner,
                        )?;
                        Some(r)
                    }
                };
                (true, sets, filter)
            }
        };
        #[cfg(feature = "json")]
        let (sets, filter) = {
            let (mut sets, mut filter) = (sets, filter);
            let rules = self.table_rules(arena, t)?;
            let mut cols = write_gens(rules.as_deref());
            let n = t.columns.len();
            for c in row_gens(n, n) {
                cols.push(c);
            }
            for e in filter
                .iter_mut()
                .chain(sets.as_mut_slice().iter_mut().map(|(_, e)| e))
            {
                crate::jsub::place_in(e, &cols, false);
            }
            mark_sets(&mut sets, t, &cols);
            (sets, filter)
        };
        Ok(UpsertPlan {
            target,
            target_colls: upsert.target_colls.clone(),
            #[cfg(feature = "expr_index")]
            target_root,
            do_update,
            sets,
            filter,
            next: None,
        })
    }

    /// Plan an UPDATE (v0.5; FROM and RETURNING are v0.7):
    /// resolve the SET expressions and the filter once, at
    /// prepare time, against target ++ FROM sources; aggregates
    /// are not legal in either (SQLite agrees). RETURNING
    /// resolves against the target table only.
    #[cfg(feature = "write")]
    #[allow(clippy::too_many_arguments)]
    fn plan_update(
        &self,
        arena: &Arena,
        table: &crate::arena::ABytes,
        alias: &Option<crate::arena::ABytes>,
        conflict: ConflictAction,
        assignments: &AVec<(crate::arena::ABytes, Expr)>,
        from: &AVec<crate::sql::FromSource>,
        filter: &Option<Expr>,
        returning: &AVec<SelectItem>,
        #[cfg(feature = "sql")] indexed: Option<crate::sql::IndexHint>,
    ) -> Result<Plan, S::Error> {
        use crate::query::resolve_plain;
        #[cfg(not(feature = "sql"))]
        let _ = returning;
        let tname = handle_bytes(arena, *table);
        let t = self.write_table(arena, table)?;
        #[cfg(feature = "sql")]
        let hint = self.index_hint(arena, t, indexed)?;
        let qualifier: &[u8] = match alias {
            Some(a) => handle_bytes(arena, *a),
            None => tname,
        };
        // Combined scope: target first, then the FROM sources
        // (empty without the `sql` parser, which never fills
        // `from`); SourcePlans are kept for the executor. The
        // FROM clause is its own join (v0.16, as on the pin,
        // which plans it like a subquery): its USING / NATURAL
        // columns and ON clauses see only the FROM sources —
        // `... FROM a JOIN b ON t.id = b.y` is "no such column"
        // there — and a RIGHT / FULL join's unmatched rows
        // NULL-pad the FROM sources only, never the target.
        let (mut sources, mut offsets) = self.single_source(t, qualifier);
        let mut from_plans: AVec<SourcePlan> = AVec::new();
        let mut fdescs = AVec::new();
        let mut foffsets = AVec::new();
        self.plan_from(
            from.as_slice(),
            arena,
            &[],
            t.columns.len(),
            &mut fdescs,
            &mut foffsets,
            &mut from_plans,
        )?;
        // The pin refuses a FROM item that repeats the target
        // item: the same table under the same alias, or both
        // unaliased (`UPDATE t ... FROM t`, `UPDATE t AS x ...
        // FROM t AS x`; `FROM t AS t` and `FROM t AS t2` are
        // accepted). Review finding: hipp ran it as a self-join.
        let alias_b = alias.map(|a| handle_bytes(arena, a));
        // Another database's table of the name is no repeat (v0.17,
        // `attach`).
        #[cfg(feature = "attach")]
        let foreign = |s: &crate::sql::FromSource| self.foreign_from(s, arena);
        #[cfg(not(feature = "attach"))]
        let foreign = |_: &crate::sql::FromSource| false;
        if from.iter().any(|s| {
            s.derived.is_none()
                && eq_ci(handle_bytes(arena, s.table), tname)
                && !foreign(s)
                && match (s.alias.map(|a| handle_bytes(arena, a)), alias_b) {
                    (None, None) => true,
                    (Some(x), Some(y)) => eq_ci(x, y),
                    _ => false,
                }
        }) {
            return Err(says!(
                arena,
                UpdateTargetInFrom,
                "target object/alias may not appear in FROM clause: {}",
                Nm(alias_b.unwrap_or(tname))
            ));
        }
        let mut fscope = crate::query::ScopeGroup::new(fdescs, foffsets, 1);
        let using = plan_using::<S::Error>(from.as_slice(), arena, &mut fscope)?;
        let mut planner = self.sub_planner(arena);
        let hoisted = self.plan_on(
            from.as_slice(),
            arena,
            &fscope,
            &[],
            from_plans.as_mut_slice(),
            using,
            &mut planner,
        )?;
        for (d, o) in fscope.sources.iter().zip(fscope.offsets.iter()) {
            sources.push(d.clone());
            offsets.push(*o);
        }
        let cur = crate::query::ScopeGroup::new(sources, offsets, 0);
        let mut sets = AVec::new();
        for (colname, e) in assignments.iter() {
            let target = self.resolve_target(arena, t, handle_bytes(arena, *colname), false)?;
            // v0.16: a generated column is never assigned.
            if matches!(target, Target::Col(i) if t.columns.as_slice()[i].gen_expr.is_some()) {
                return Err(says!(
                    arena,
                    GeneratedColumnWrite,
                    "cannot UPDATE generated column \"{}\"",
                    Nm(handle_bytes(arena, *colname))
                ));
            }
            let r = resolve_plain::<S::Error>(e, arena, &cur, &[], &mut planner);
            // A FROM clause's rows may aggregate, or be a window's
            // (`update_agg`).
            #[cfg(feature = "nested_from")]
            let of_rows = match &r {
                Err(Error::Schema {
                    kind: SchemaKind::MisusedAggregate,
                }) => true,
                #[cfg(feature = "window")]
                Err(Error::Schema {
                    kind: SchemaKind::MisusedWindow,
                }) => true,
                _ => false,
            };
            #[cfg(feature = "nested_from")]
            if of_rows && !from.is_empty() {
                let u = update_agg::Parts {
                    table,
                    alias,
                    conflict,
                    assignments,
                    from,
                    filter,
                    returning,
                    indexed,
                };
                return self.plan_update_agg(arena, t, &u);
            }
            let r = r?;
            sets.push((target, r));
        }
        #[cfg_attr(not(feature = "sql"), allow(unused_mut))]
        let mut filter = match filter {
            None => hoisted,
            Some(e) => {
                let r = crate::query::resolve_where::<S::Error>(
                    e,
                    arena,
                    &cur,
                    &[],
                    false,
                    &mut planner,
                )?;
                crate::query::no_agg(arena, e, &r, false)?;
                Some(and_expr(hoisted, r))
            }
        };
        #[cfg(feature = "json")]
        // (The pin's FROM clause of several sources is a subquery,
        // which hides the columns: not told apart here.)
        json_tvf::plan_json_cons(from_plans.as_mut_slice(), &fscope, (0, 0), &mut filter)?;
        // (A row-value IN on the target's index: the pin's vector IN
        // loop, `mark_in_loops`.)
        #[cfg(feature = "planner")]
        self.mark_target_loops(&mut filter, t);
        #[cfg(feature = "sql")]
        crate::query::fix_constants::<S::Error>(
            filter.as_mut(),
            from_plans.as_mut_slice(),
            &cur,
            &[],
            false,
            &self.env,
        );
        // v0.17 review fix (`planner`): the FROM subqueries' columns
        // nothing reads are not computed, as in a SELECT.
        #[cfg(feature = "planner")]
        {
            let mut reads: AVec<RExpr> = AVec::new();
            for (_, e) in sets.iter() {
                reads.push(e.clone());
            }
            if let Some(f) = &filter {
                reads.push(f.clone());
            }
            flatten::prune_sources(
                from_plans.as_mut_slice(),
                fscope.offsets.as_slice(),
                false,
                &mut |mark: &dyn Fn(usize, bool) -> usize| {
                    for e in reads.as_mut_slice() {
                        crate::query::remap_expr(e, mark);
                    }
                },
            );
        }
        #[cfg(feature = "planner")]
        let from_join = if from_plans.is_empty() || !t.has_rowid() {
            None
        } else {
            self.plan_update_join(
                arena,
                table,
                alias,
                indexed,
                from.as_slice(),
                from_plans.as_slice(),
                &cur,
                filter.as_ref(),
                sets.as_slice(),
            )?
        };
        let mut defaults = AVec::new();
        let mut affs = AVec::new();
        let mut not_null = AVec::new();
        // v0.16 (`sql`): each constraint's action under the
        // statement's (`ConflictAction::over`); the statement action
        // itself is ABORT when it has no OR clause.
        #[cfg(feature = "sql")]
        let stmt = conflict;
        #[cfg(feature = "sql")]
        let conflict = stmt.over(None);
        #[cfg(feature = "sql")]
        let mut nn_acts = AVec::new();
        let mut clock = crate::rules::Clock::new(self.cfg.clock);
        for c in t.columns.iter() {
            #[cfg(feature = "sql")]
            let nn_act = c.not_null_action(stmt);
            #[cfg(not(feature = "sql"))]
            let nn_act = conflict;
            // v0.16: an unfolded expression DEFAULT matters to an
            // UPDATE only as a REPLACE's NOT NULL substitute.
            defaults.push(
                if c.default_expr.is_some() && c.not_null && nn_act == ConflictAction::Replace {
                    self.column_default(arena, c, &mut clock)?
                } else {
                    read_default(&self.catalog_arena, c)
                },
            );
            affs.push(c.affinity);
            not_null.push(c.not_null);
            #[cfg(feature = "sql")]
            nn_acts.push(nn_act);
        }
        #[cfg(feature = "indexes")]
        #[allow(unused_mut)]
        let mut indexes = self.write_index_plans(
            arena,
            tname,
            #[cfg(feature = "functions")]
            (!t.has_generated()
                && !self.table_replaces(
                    tname,
                    stmt,
                    Some(assigned_names(&self.catalog_arena, sets.as_slice(), t).as_slice()),
                ))
            .then(|| assigned_columns(sets.as_slice(), t.columns.len(), t.rowid_alias)),
        )?;
        #[cfg(all(feature = "indexes", feature = "sql"))]
        resolve_index_conflicts(&mut indexes, stmt);
        // (Its rows are the table's, whatever the target is called.)
        #[cfg(feature = "sql")]
        let returning_r = self.plan_returning(arena, t, tname, returning)?;
        #[cfg(feature = "expr_index")]
        let access = self.plan_write_access(
            arena,
            t,
            filter.as_ref(),
            Some(xindex::UpdateInfo {
                sets: sets.as_slice(),
                returning: !returning_r.is_empty(),
                from: !from_plans.is_empty(),
                replaces: update_replaces_any(stmt, sets.as_slice(), indexes.as_slice()),
            }),
            hint,
        )?;
        #[cfg(all(feature = "sql", not(feature = "expr_index")))]
        let _ = hint;
        let rules = self.table_rules(arena, t)?;
        #[cfg(feature = "sql")]
        if let Some(r) = rules.as_deref() {
            let (m, rowid) = assigned_columns(sets.as_slice(), t.columns.len(), t.rowid_alias);
            r.coded::<S::Error>(Some((m.as_slice(), rowid)))?;
        }
        #[cfg(feature = "json")]
        let filter = {
            let mut filter = filter;
            let mut cols = write_gens(rules.as_deref());
            source_gens(&from_plans, (t.columns.len(), 1), &|_, _| false, &mut cols);
            for e in filter
                .iter_mut()
                .chain(sets.as_mut_slice().iter_mut().map(|(_, e)| e))
            {
                crate::jsub::place_in(e, &cols, false);
            }
            for s in from_plans.as_mut_slice() {
                crate::jsub::place_source(s, &cols);
            }
            // (The rows of UPDATE ... FROM were stored.)
            if from_plans.is_empty() {
                mark_sets(&mut sets, t, &cols);
            }
            filter
        };
        Ok(Plan::Update {
            #[cfg(feature = "expr_index")]
            access,
            root: t.root,
            rowid_alias: t.rowid_alias,
            ncols: t.columns.len(),
            defaults,
            affs,
            not_null,
            sets,
            filter,
            conflict,
            #[cfg(feature = "sql")]
            nn_acts,
            #[cfg(feature = "sql")]
            ipk_act: stmt.over(t.ipk_conflict),
            #[cfg(feature = "sql")]
            from_sources: from_plans,
            #[cfg(feature = "planner")]
            from_join,
            #[cfg(feature = "nested_from")]
            agg_from: false,
            #[cfg(feature = "sql")]
            returning: returning_r,
            #[cfg(feature = "indexes")]
            indexes,
            rules,
        })
    }

    /// UPDATE ... FROM as the pin plans it (v0.17 review fix,
    /// `planner`): the target and the FROM sources as one join,
    /// ordered by the join planner (`plan_join`), with the WHERE
    /// clause, the SET expressions and the target's rowid laid out
    /// for that order, FROM subqueries flattened first
    /// (`flatten_update`). `None` when the planner does not take the
    /// join: the FROM sources are then joined onto each target row in
    /// FROM order. So is a FROM clause with a RIGHT / FULL JOIN: it is a
    /// subquery of its own on the pin, whose unmatched rows no WHERE
    /// term on the target may turn away before they are joined to it.
    #[cfg(feature = "planner")]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn plan_update_join(
        &self,
        arena: &Arena,
        table: &crate::arena::ABytes,
        alias: &Option<crate::arena::ABytes>,
        indexed: Option<crate::sql::IndexHint>,
        ast: &[crate::sql::FromSource],
        from: &[SourcePlan],
        cur: &crate::query::ScopeGroup,
        filter: Option<&RExpr>,
        sets: &[(Target, RExpr)],
    ) -> Result<Option<Box<FromJoin>>, S::Error> {
        if from.iter().any(|sp| {
            matches!(
                sp.kind,
                crate::sql::JoinKind::Right | crate::sql::JoinKind::Full
            )
        }) {
            return Ok(None);
        }
        let target = crate::sql::FromSource {
            table: *table,
            alias: *alias,
            kind: crate::sql::JoinKind::Inner,
            on: None,
            derived: None,
            natural: false,
            using: AVec::new(),
            args: None,
            qualified: false,
            in_temp: false,
            #[cfg(feature = "attach")]
            schema: None,
            cte: None,
            indexed,
            #[cfg(feature = "planner")]
            flat: false,
            #[cfg(feature = "planner")]
            vflat: false,
            #[cfg(feature = "planner")]
            uflat: false,
            #[cfg(feature = "json")]
            merged: false,
        };
        let mut descs = AVec::new();
        let mut offs = AVec::new();
        let mut plans: AVec<SourcePlan> = AVec::new();
        self.plan_from(
            core::slice::from_ref(&target),
            arena,
            &[],
            0,
            &mut descs,
            &mut offs,
            &mut plans,
        )?;
        if plans.len() != 1 {
            return Ok(None);
        }
        #[cfg(feature = "explain")]
        if let (None, [sp]) = (alias, plans.as_mut_slice()) {
            sp.eqp.scan = self.shown_target(arena, Some(*table), handle_bytes(arena, *table));
        }
        for sp in from.iter() {
            plans.push(sp.clone());
        }
        let mut scope = cur.clone();
        let mut items: AVec<RExpr> = AVec::new();
        for (_, e) in sets.iter() {
            items.push(e.clone());
        }
        items.push(RExpr::Rowid(scope.first_src));
        let mut filt = filter.cloned();
        self.flatten_update(
            arena, target, ast, &mut plans, &mut scope, &mut items, &mut filt,
        )?;
        let joined = self.plan_join(
            arena,
            &mut plans,
            &mut scope,
            (0, 0),
            &mut items,
            &mut filt,
            &mut AVec::new(),
            &mut None,
            &mut AVec::new(),
            false,
            false,
            None,
            false,
        )?;
        if !joined {
            return Ok(None);
        }
        let Some(rowid) = items.pop() else {
            return Ok(None);
        };
        #[cfg(feature = "json")]
        {
            let mut cols = AVec::new();
            source_gens(&plans, (0, 0), &|sp, c| self.index_has(sp, c), &mut cols);
            for s in plans.as_mut_slice() {
                crate::jsub::place_source(s, &cols);
            }
            for e in items.as_mut_slice().iter_mut().chain(&mut filt) {
                crate::jsub::place_in(e, &cols, false);
            }
        }
        Ok(Some(Box::new(FromJoin {
            sources: plans,
            filter: filt,
            sets: items,
            rowid,
        })))
    }

    /// This connection's database for three-part names (v0.16,
    /// `sql`; `SourceDesc::db`): 1 main, 2 temp.
    #[cfg(feature = "sql")]
    pub(super) fn db_no(&self) -> u8 {
        if self.is_temp { 2 } else { 1 }
    }

    /// The name a three-part name reaches this database's sources by
    /// besides `main` (v0.16, `attach`): an attached database's alias
    /// (a view or trigger stored there may write `aux.t.c`, as on the
    /// pin); empty for main and temp.
    #[cfg(feature = "attach")]
    pub(super) fn own_dbname(&self) -> AVec<u8> {
        self.alias.clone().unwrap_or_default()
    }

    /// Resolve an `INDEXED BY` / `NOT INDEXED` on table `t` (v0.16,
    /// `sql`): the pin's "no such index" (`UnknownIndex`) when `t`
    /// has no index of the name. An index hipp cannot read (an
    /// expression or partial one below `expr_index`) is refused
    /// (`Unsupported`). Builds without the `expr_index` planner only
    /// check the clause: their scans keep rowid order.
    #[cfg(feature = "sql")]
    fn index_hint(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        h: Option<crate::sql::IndexHint>,
    ) -> Result<crate::query::Hint, S::Error> {
        use crate::query::Hint;
        let ca = &self.catalog_arena;
        Ok(match h {
            None => Hint::Any,
            Some(crate::sql::IndexHint::Not) => Hint::Not,
            Some(crate::sql::IndexHint::By(n)) => {
                let name = handle_bytes(arena, n);
                let Some(ix) = self
                    .catalog
                    .indexes_for(ca, handle_bytes(ca, t.name))
                    .find(|i| eq_ci(handle_bytes(ca, i.name), name))
                else {
                    return Err(crate::error::named_err!(
                        arena,
                        UnknownIndex,
                        b"no such index: ",
                        name
                    ));
                };
                if ix.opaque {
                    // (The pin never reads such an index.)
                    #[cfg(all(feature = "functions", feature = "expr_index"))]
                    if ix.coll_missing() {
                        return Err(Error::Schema {
                            kind: SchemaKind::NoQuerySolution,
                        });
                    }
                    return Err(Error::Unsupported);
                }
                Hint::By(ix.root)
            }
        })
    }

    /// Whether an INSERT of these `columns` (`None`: all) into `name`
    /// checks a constraint its DO UPDATE may answer: a rowid it gives,
    /// or a UNIQUE index. The pin compiles no DO UPDATE otherwise, so
    /// neither its triggers nor its foreign keys.
    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
    pub(super) fn upsert_runs(&self, name: &[u8], columns: Option<&AVec<AVec<u8>>>) -> bool {
        let ca = &self.catalog_arena;
        let Some(t) = self.catalog.find(ca, name) else {
            return true;
        };
        let alias = t.rowid_alias.and_then(|i| t.columns.as_slice().get(i));
        (match columns {
            None => alias.is_some(),
            Some(c) => c.iter().any(|c| {
                crate::query::is_rowid_name(c.as_slice())
                    || alias.is_some_and(|a| eq_ci(c.as_slice(), handle_bytes(ca, a.name)))
            }),
        }) || self.catalog.indexes_for(ca, name).any(|i| i.unique)
    }

    /// Whether a write of `name` under the statement action `stmt` may
    /// delete rows to resolve a conflict (v0.16, `sql`): OR REPLACE,
    /// or, without an OR clause, a rowid or UNIQUE / PRIMARY KEY
    /// constraint declared `ON CONFLICT REPLACE` (a NOT NULL one
    /// substitutes its default and deletes nothing). The write must
    /// check such a constraint: an INSERT every one, an UPDATE those on
    /// the columns it assigns (`sets`; v0.17: OR REPLACE alone counted).
    #[cfg(feature = "triggers")]
    pub(super) fn table_replaces(
        &self,
        name: &[u8],
        stmt: ConflictAction,
        sets: Option<&[AVec<u8>]>,
    ) -> bool {
        let r = Some(ConflictAction::Replace);
        let ca = &self.catalog_arena;
        let (Some(t), ConflictAction::Replace | ConflictAction::Unset) =
            (self.catalog.find(ca, name), stmt)
        else {
            return false;
        };
        let acts = |own: Option<ConflictAction>| stmt == ConflictAction::Replace || own == r;
        let assigns = |c: Option<usize>| {
            let (Some(sets), Some(c)) = (sets, c) else {
                return true;
            };
            let n = t.columns.as_slice().get(c).map(|c| c.name);
            n.is_none_or(|n| {
                sets.iter()
                    .any(|s| eq_ci(s.as_slice(), handle_bytes(ca, n)))
            })
        };
        let rowid = match sets {
            None => t.rowid_alias.is_some(),
            Some(s) => {
                (t.rowid_alias.is_some() && assigns(t.rowid_alias))
                    || s.iter().any(|n| crate::query::is_rowid_name(n.as_slice()))
            }
        };
        (rowid && acts(t.ipk_conflict))
            || self.catalog.indexes_for(ca, name).any(|i| {
                // (An expression or partial index may read any column.)
                i.unique
                    && acts(i.conflict)
                    && (!i.plain() || i.columns.iter().any(|c| assigns(c.col)))
            })
    }

    /// Plan a DELETE (v0.5; RETURNING is v0.7).
    #[cfg(feature = "write")]
    fn plan_delete(
        &self,
        arena: &Arena,
        table: &crate::arena::ABytes,
        #[cfg(feature = "sql")] alias: Option<crate::arena::ABytes>,
        filter: &Option<Expr>,
        returning: &AVec<SelectItem>,
        #[cfg(feature = "sql")] indexed: Option<crate::sql::IndexHint>,
    ) -> Result<Plan, S::Error> {
        #[cfg(not(feature = "sql"))]
        let _ = returning;
        let tname = handle_bytes(arena, *table);
        #[cfg(feature = "sql")]
        let qualifier = alias.map_or(tname, |a| handle_bytes(arena, a));
        #[cfg(not(feature = "sql"))]
        let qualifier = tname;
        let t = self.write_table(arena, table)?;
        #[cfg(feature = "sql")]
        #[allow(unused_variables)]
        let hint = self.index_hint(arena, t, indexed)?;
        let (sources, offsets) = self.single_source(t, qualifier);
        let cur = crate::query::ScopeGroup::new(sources, offsets, 0);
        let mut planner = self.sub_planner(arena);
        #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
        let mut filter = match filter {
            None => None,
            Some(e) => {
                let r = crate::query::resolve_where::<S::Error>(
                    e,
                    arena,
                    &cur,
                    &[],
                    false,
                    &mut planner,
                )?;
                crate::query::no_agg(arena, e, &r, false)?;
                Some(r)
            }
        };
        #[cfg(feature = "planner")]
        self.mark_target_loops(&mut filter, t);
        let mut defaults = AVec::new();
        let mut affs = AVec::new();
        for c in t.columns.iter() {
            defaults.push(read_default(&self.catalog_arena, c));
            affs.push(c.affinity);
        }
        #[cfg(feature = "sql")]
        let returning_r = self.plan_returning(arena, t, tname, returning)?;
        #[cfg(feature = "expr_index")]
        let mut access = self.plan_write_access(arena, t, filter.as_ref(), None, hint)?;
        #[cfg(feature = "expr_index")]
        if let Some(a) = access.as_mut() {
            a.one_pass = returning_r.is_empty()
                && !filter.as_ref().is_some_and(crate::query::has_sub)
                && !self.delete_programs(arena, t);
        }
        let rules = if t.has_generated() {
            self.table_rules(arena, t)?
        } else {
            None
        };
        #[cfg(feature = "json")]
        let returning_r = {
            let mut returning_r = returning_r;
            let cols = write_gens(rules.as_deref());
            for e in filter.iter_mut().chain(returning_r.as_mut_slice()) {
                crate::jsub::place_in(e, &cols, false);
            }
            returning_r
        };
        Ok(Plan::Delete {
            #[cfg(feature = "expr_index")]
            access,
            root: t.root,
            rowid_alias: t.rowid_alias,
            ncols: t.columns.len(),
            defaults,
            affs,
            filter,
            #[cfg(feature = "sql")]
            returning: returning_r,
            #[cfg(feature = "indexes")]
            indexes: self.write_index_plans(
                arena,
                tname,
                #[cfg(feature = "functions")]
                None,
            )?,
            rules,
        })
    }

    /// Evaluate one INSERT VALUES expression at plan time
    /// (v0.4: constant expressions; pre-v0.4: plain literals).
    /// Superseded under `sql` by the resolved-expression fold in
    /// the INSERT planner (which needs the resolved form to
    /// detect subqueries), so it only compiles there.
    #[cfg(not(feature = "sql"))]
    fn eval_value_expr(&self, arena: &Arena, e: &Expr) -> Result<OwnedValue, S::Error> {
        #[cfg(feature = "query")]
        {
            crate::query::eval_const::<S::Error>(e, arena)
        }
        #[cfg(not(feature = "query"))]
        {
            match e {
                Expr::Literal(l) => Ok(literal_owned(arena, Some(*l))),
                _ => Err(Error::Unsupported),
            }
        }
    }

    /// SELECT planning (v0.4): the legacy fast paths (full scan /
    /// rowid seek / index lookup, zero materialisation) serve the
    /// simple single-table shape; anything richer goes to the
    /// general query planner when the `query` feature is on. A
    /// simple shape whose only legacy failure is `Unsupported`
    /// (a general WHERE predicate) also falls through to it.
    fn plan_select(&self, stmt: &SelectStmt, arena: &Arena) -> Result<Plan, S::Error> {
        // (`PRAGMA reverse_unordered_selects`: the general planner
        // reads a table backwards.)
        #[cfg(feature = "pragma_settings")]
        let plain = !self.setting(settings::Flag::ReverseUnordered);
        #[cfg(not(feature = "pragma_settings"))]
        let plain = true;
        if plain && select_is_simple(stmt) {
            match self.plan_legacy_select(stmt, arena) {
                Ok(p) => return Ok(p),
                // The general planner has every error, and a name in
                // double quotes that is no column's is its string (v0.17).
                #[cfg(feature = "sql")]
                Err(_) => {}
                #[cfg(not(feature = "sql"))]
                Err(e) => {
                    if !matches!(e, Error::Unsupported) {
                        return Err(e);
                    }
                    #[cfg(not(feature = "query"))]
                    {
                        return Err(e);
                    }
                }
            }
        }
        #[cfg(feature = "query")]
        {
            Ok(Plan::Query(alloc::rc::Rc::new(
                self.plan_query(stmt, arena)?,
            )))
        }
        #[cfg(not(feature = "query"))]
        {
            Err(Error::Unsupported)
        }
    }

    /// The pre-v0.4 SELECT planner: single table, `*` or plain
    /// columns, optional `WHERE <col> = <literal>`.
    fn plan_legacy_select(&self, stmt: &SelectStmt, arena: &Arena) -> Result<Plan, S::Error> {
        let tname = handle_bytes(arena, stmt.from.as_slice()[0].table);
        // v0.16 (`vtab`): a virtual table reads through the general
        // planner.
        #[cfg(feature = "vtab")]
        if self.vtab_named(tname).is_some() {
            return Err(Error::Unsupported);
        }
        #[cfg(feature = "vtab_db")]
        if self.vt_away_from(&stmt.from.as_slice()[0], arena) {
            return Err(Error::Unsupported);
        }
        let t = match self.catalog.find(&self.catalog_arena, tname) {
            Some(t) => t.usable()?,
            // `sqlite_schema`, a table-valued pragma function, a view or
            // no source at all: the general planner's.
            #[cfg(feature = "sql")]
            None => return Err(Error::Unsupported),
            #[cfg(not(feature = "sql"))]
            None => {
                if self.catalog.find_view(&self.catalog_arena, tname).is_some() {
                    // Views are inert in v0.4 (SPEC §2).
                    return Err(Error::Unsupported);
                }
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                });
            }
        };
        // v0.16: a table with generated columns reads through
        // the general planner, which computes VIRTUAL columns.
        #[cfg(feature = "query")]
        if t.has_generated() {
            return Err(Error::Unsupported);
        }
        // v0.16 (`expr_index`): so does a table with an index — the
        // pin may read a covering index instead of the table.
        #[cfg(feature = "expr_index")]
        if self
            .catalog
            .indexes_for(&self.catalog_arena, tname)
            .next()
            .is_some()
        {
            return Err(Error::Unsupported);
        }
        let predicate: Option<(crate::arena::ABytes, Literal)> = match &stmt.filter {
            None => None,
            Some(Expr::Binary(BinOp::Eq, l, r)) => match (l.as_ref(), r.as_ref()) {
                (Expr::Column { name, .. }, Expr::Literal(lit)) => Some((*name, *lit)),
                _ => None,
            },
            _ => None,
        };
        // WHERE <col> = <literal> lowers to a rowid access
        // path when <col> is the rowid or its alias; any
        // other real column is beyond v0.2's executor.
        let access = match predicate {
            None => Access::FullScan,
            Some((colname, lit)) => {
                let nb = handle_bytes(arena, colname);
                match self.legacy_target(arena, t, nb)? {
                    Target::Rowid => literal_rowid(arena, lit),
                    Target::Col(i) if Some(i) == t.rowid_alias => literal_rowid(arena, lit),
                    // v0.16 (`expr_index`): the general planner
                    // chooses among the indexes as the pin does.
                    #[cfg(feature = "expr_index")]
                    Target::Col(_) => return Err(Error::Unsupported),
                    #[cfg(not(feature = "expr_index"))]
                    Target::Col(i) => {
                        // v0.3: an index on this column
                        // turns the predicate into a
                        // secondary-index lookup.
                        #[cfg(feature = "indexes")]
                        {
                            match self.plan_index_access(t, tname, i, arena, lit) {
                                Some(a) => a,
                                None => return Err(Error::Unsupported),
                            }
                        }
                        #[cfg(not(feature = "indexes"))]
                        {
                            let _ = i;
                            return Err(Error::Unsupported);
                        }
                    }
                }
            }
        };
        let mut out = AVec::new();
        let mut aff = AVec::new();
        if stmt.items.len() == 1 && matches!(stmt.items.as_slice()[0], SelectItem::Star(_)) {
            for (i, c) in t.columns.iter().enumerate() {
                out.push(i);
                aff.push(c.affinity);
            }
        } else {
            for it in stmt.items.iter() {
                let SelectItem::Expr(Expr::Column { name, .. }, _, _) = it else {
                    return Err(Error::Unsupported);
                };
                let nb = handle_bytes(arena, *name);
                match self.legacy_target(arena, t, nb)? {
                    Target::Col(i) => {
                        out.push(i);
                        aff.push(t.columns.as_slice()[i].affinity);
                    }
                    Target::Rowid => {
                        out.push(ROWID_COL);
                        aff.push(crate::record::Affinity::Integer);
                    }
                }
            }
        }
        let mut defaults = AVec::new();
        for c in t.columns.iter() {
            defaults.push(read_default(&self.catalog_arena, c));
        }
        Ok(Plan::Scan {
            root: t.root,
            rowid_alias: t.rowid_alias,
            ncols: t.columns.len(),
            out,
            aff,
            defaults,
            access,
        })
    }

    /// Width of a SELECT's result (for CREATE VIEW validation).
    #[cfg(all(feature = "query", not(feature = "sql")))]
    fn view_select_width(&self, stmt: &SelectStmt, arena: &Arena) -> Result<usize, S::Error> {
        match self.plan_select(stmt, arena)? {
            Plan::Scan { out, .. } => Ok(out.len()),
            Plan::Query(q) => Ok(q.width),
            _ => Err(Error::Unsupported),
        }
    }

    /// The v0.4 general query planner: resolve every expression
    /// against the FROM sources once, at prepare time.
    #[cfg(feature = "query")]
    fn plan_query(&self, stmt: &SelectStmt, arena: &Arena) -> Result<QueryPlan, S::Error> {
        self.plan_query_keyed(stmt, arena).map(|(p, _)| p)
    }

    /// `plan_query`, also returning the head core's compound
    /// ORDER BY matching data (v0.16; see `plan_subquery_keyed`).
    #[cfg(feature = "query")]
    fn plan_query_keyed(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
    ) -> Result<(QueryPlan, CompKeys), S::Error> {
        // (A statement whose rewriting does not plan is planned as
        // written: `session::unfold`.)
        #[cfg(feature = "planner")]
        if let Some(s) = self.unfold(stmt, arena, &[]) {
            return match self.plan_query_keyed(&s, arena) {
                Err(_) => self.plan_query_keyed(&unfold::unmarked(stmt), arena),
                r => r,
            };
        }
        #[cfg(feature = "planner")]
        let numbered = self.numbered(stmt, arena);
        #[cfg(feature = "planner")]
        let stmt = numbered.as_deref().unwrap_or(stmt);
        // A VALUES core (v0.9): no sources; rows resolve
        // against the empty scope.
        #[cfg(feature = "sql")]
        if !stmt.values.is_empty() {
            let (values, keys) = self.plan_values(stmt, arena, 0, &[])?;
            let width = keys.names.len();
            let (compound, comp_order) = if stmt.compound.is_empty() {
                (AVec::new(), AVec::new())
            } else {
                self.plan_query_compound(
                    stmt,
                    arena,
                    &keys,
                    width,
                    #[cfg(feature = "expr_index")]
                    core_colls(&[], values.as_slice()),
                )?
            };
            let qp = QueryPlan {
                sources: AVec::new(),
                items: AVec::new(),
                filter: None,
                group_by: AVec::new(),
                having: None,
                order_by: AVec::new(),
                distinct: false,
                limit: self.plan_limit(stmt.limit.as_deref(), arena)?,
                offset: self.plan_limit(stmt.offset.as_deref(), arena)?,
                has_agg: false,
                width,
                compound,
                values,
                comp_order,
                #[cfg(feature = "sql")]
                comp_sub: comp_sub(stmt),
                #[cfg(feature = "planner")]
                nest: stmt.nest.clone(),
                #[cfg(feature = "explain")]
                sel: stmt.sel,
                #[cfg(feature = "explain")]
                vchain: stmt.vchain,
            };
            return Ok((qp, keys));
        }
        #[cfg(feature = "expr_index")]
        if !stmt.compound.is_empty() {
            self.merge_core.set(merge_member(stmt, 0));
        }
        let core = self.plan_core(stmt, arena, &[])?;
        let width = core.items.len();
        #[cfg(feature = "sql")]
        let (compound, comp_order) = if stmt.compound.is_empty() {
            (AVec::new(), AVec::new())
        } else {
            self.plan_query_compound(
                stmt,
                arena,
                &core.keys,
                width,
                #[cfg(feature = "expr_index")]
                core_colls(core.items.as_slice(), &[]),
            )?
        };
        #[cfg(not(feature = "sql"))]
        let (compound, comp_order): QueryCompoundParts = (AVec::new(), AVec::new());
        #[cfg_attr(not(feature = "window"), allow(unused_mut))]
        let mut plan = QueryPlan {
            sources: core.sources,
            items: core.items,
            filter: core.filter,
            group_by: core.group_by,
            having: core.having,
            order_by: core.order_by,
            distinct: stmt.distinct,
            limit: core.limit,
            offset: core.offset,
            has_agg: core.has_agg,
            width,
            compound,
            values: AVec::new(),
            comp_order,
            #[cfg(feature = "sql")]
            comp_sub: comp_sub(stmt),
            #[cfg(feature = "planner")]
            nest: stmt.nest.clone(),
            #[cfg(feature = "explain")]
            sel: stmt.sel,
            #[cfg(feature = "explain")]
            vchain: false,
        };
        // A compound's cores sort by its ORDER BY (and, under
        // UNION / INTERSECT / EXCEPT, every column) on the pin,
        // which copies their window columns (v0.16 review fix,
        // `window`; see `window::compound_sorts`).
        #[cfg(feature = "window")]
        if !plan.compound.is_empty() {
            let mut ops = AVec::new();
            for (op, _) in plan.compound.iter() {
                ops.push(*op);
            }
            let mut cols = AVec::new();
            for (j, _) in plan.comp_order.iter() {
                cols.push(*j);
            }
            let sorts =
                crate::window::compound_sorts(ops.as_slice(), cols.as_slice(), plan.items.len());
            let mut it = sorts.iter();
            if let Some(c) = it.next() {
                crate::window::compound_copies(
                    plan.items.as_mut_slice(),
                    &mut plan.order_by,
                    c.as_slice(),
                    plan.distinct,
                );
            }
            for ((_, t), c) in plan.compound.as_mut_slice().iter_mut().zip(it) {
                crate::window::compound_copies(
                    t.items.as_mut_slice(),
                    &mut t.order_by,
                    c.as_slice(),
                    t.distinct,
                );
            }
        }
        Ok((plan, core.keys))
    }

    /// Plan the next subqueries as run by `q`'s loops, keeping what
    /// the plan has learnt so far (`QLoop::sens`).
    #[cfg(feature = "planner")]
    fn enter_loops(&self, q: QLoop) {
        self.qloop.set(QLoop {
            sens: self.qloop.get().sens,
            ..q
        });
    }

    /// The shared core planner (v0.16: the common body of
    /// `plan_query` and `plan_subquery`, formerly duplicated):
    /// FROM sources and their join constraints, result items,
    /// WHERE, GROUP BY, HAVING, ORDER BY and LIMIT / OFFSET of
    /// one SELECT core. The core's sources are numbered after
    /// every slot / source of `enclosing` (nearest first);
    /// derived tables plan against `enclosing` only — SQLite has
    /// no LATERAL, so a FROM subquery never sees its siblings.
    ///
    /// Under `planner` a subquery in one of the core's expressions is
    /// planned for the rows the core's own loops give it (`QLoop`),
    /// which only the core's plan tells: the core is planned once to
    /// learn them, and again when such a subquery's plan depends on
    /// them.
    #[cfg(feature = "query")]
    fn plan_core(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Result<CorePlan, S::Error> {
        #[cfg(feature = "planner")]
        {
            let was = self.qloop.get();
            // (A body its reader merges runs in its reader's loops.)
            if self.flat_raw.get() {
                let r = self.plan_core_in(stmt, arena, enclosing);
                self.qloop.set(was);
                return r;
            }
            let mut q = was;
            q.inner = was.outer;
            if was.probe || !core_has_sub(stmt) {
                self.qloop.set(q);
                let r = self.plan_core_in(stmt, arena, enclosing);
                self.qloop.set(QLoop {
                    sens: self.qloop.get().sens,
                    ..was
                });
                return r;
            }
            let merge = self.merge_core.take();
            self.merge_core.set(merge.clone());
            self.qloop.set(QLoop {
                outer: was.outer,
                inner: QLoop::UNKNOWN,
                probe: true,
                sens: false,
            });
            let mut r = self.plan_core_in(stmt, arena, enclosing);
            if r.is_ok() && self.qloop.get().sens {
                let mut out = self.plan_out.get();
                if out != -1 {
                    if stmt.distinct && !cte::core_is_agg(stmt, arena) {
                        out -= 30;
                    }
                    q.inner = was.outer + out;
                }
                self.merge_core.set(merge);
                self.qloop.set(q);
                r = self.plan_core_in(stmt, arena, enclosing);
            }
            self.qloop.set(was);
            r
        }
        #[cfg(not(feature = "planner"))]
        self.plan_core_in(stmt, arena, enclosing)
    }

    /// `plan_core`, its expressions' subqueries run `QLoop::inner`
    /// times.
    #[cfg(feature = "query")]
    fn plan_core_in(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Result<CorePlan, S::Error> {
        use crate::query::{ScopeGroup, has_agg, item_result_affinity, resolve_scoped};
        #[cfg(feature = "sql")]
        if count_of_view(stmt, arena, self.cfg.max_expr_depth) {
            return Err(Error::Parse {
                offset: 0,
                kind: crate::error::ParseKind::ExprTooDeep,
            });
        }
        #[cfg(feature = "expr_index")]
        let merge = self.merge_core.take();
        let (base_width, base_src) = ScopeGroup::stack_end(enclosing);
        // v0.17 (`planner`): a body its reader merges into itself is
        // planned without access paths or join order (`flat_raw`).
        #[cfg(feature = "planner")]
        let raw = self.flat_raw.take();
        #[cfg(not(feature = "planner"))]
        let raw = false;
        let _ = raw;
        let mut descs = AVec::new();
        let mut offsets = AVec::new();
        let mut sources: AVec<SourcePlan> = AVec::new();
        #[cfg(feature = "planner")]
        self.flat_from.set(true);
        self.plan_from(
            stmt.from.as_slice(),
            arena,
            enclosing,
            base_width,
            &mut descs,
            &mut offsets,
            &mut sources,
        )?;
        let mut cur = ScopeGroup::new(descs, offsets, base_src);
        // v0.16 (`window`): the core's WINDOW clause, and window
        // calls allowed in its result list.
        #[cfg(feature = "window")]
        {
            cur.win.defs = stmt.windows.clone();
            cur.win.ok.set(true);
        }
        let using = plan_using::<S::Error>(stmt.from.as_slice(), arena, &mut cur)?;
        // The subqueries of the clauses the pin codes inside the
        // core's loops; an aggregate core's result list, HAVING and
        // ORDER BY come after them.
        #[cfg(feature = "planner")]
        let (before, after, inside) = {
            let q = self.qloop.get();
            let i = QLoop {
                outer: q.inner,
                ..q
            };
            (q, if cte::core_is_agg(stmt, arena) { q } else { i }, i)
        };
        #[cfg(feature = "planner")]
        self.enter_loops(after);
        let mut planner = self.sub_planner(arena);
        // Items, with star expansion (USING-aware, v0.16);
        // aliases are remembered for term resolution.
        let mut items: AVec<RExpr> = AVec::new();
        let mut item_aliases: AVec<Option<AVec<u8>>> = AVec::new();
        let mut result_names: AVec<AVec<u8>> = AVec::new();
        let mut result_affs: AVec<Option<crate::record::Affinity>> = AVec::new();
        let mut result_named: AVec<bool> = AVec::new();
        #[cfg(feature = "nested_from")]
        let mut nest: AVec<crate::nested::Nest> = AVec::new();
        for it in stmt.items.iter() {
            let qual = match it {
                SelectItem::Expr(e, alias, text) => {
                    let r = resolve_scoped::<S::Error>(e, arena, &cur, enclosing, &mut planner)?;
                    result_names.push(item_name(arena, e, alias, text));
                    result_affs.push(item_result_affinity(&r));
                    result_named.push(alias.is_some());
                    items.push(r);
                    item_aliases.push(alias.map(|a| copy_vec(handle_bytes(arena, a))));
                    continue;
                }
                #[cfg(feature = "nested_from")]
                SelectItem::Nested => None,
                SelectItem::Star(_) => None,
                SelectItem::TableStar(q) => Some(handle_bytes(arena, *q)),
            };
            // `*` over no FROM clause (v0.16 review fix: one row of
            // no columns; the pin's "no tables specified").
            if qual.is_none() && cur.sources.is_empty() {
                return Err(Error::Schema {
                    kind: SchemaKind::NoTablesSpecified,
                });
            }
            #[cfg(feature = "sql")]
            if let SelectItem::TableStar(q) = it {
                crate::query::trace_star(&cur, *q, arena);
            }
            let mut expanded = AVec::new();
            #[cfg(feature = "nested_from")]
            let hit = if matches!(it, SelectItem::Nested) {
                nest = crate::nested::expand::<S::Error>(
                    &cur,
                    &mut expanded,
                    #[cfg(feature = "error_text")]
                    arena,
                )?;
                true
            } else {
                crate::query::expand_star::<S::Error>(
                    &cur,
                    qual,
                    &mut expanded,
                    #[cfg(feature = "error_text")]
                    (arena, star_text(arena, it)),
                )?
            };
            #[cfg(not(feature = "nested_from"))]
            let hit = crate::query::expand_star::<S::Error>(
                &cur,
                qual,
                &mut expanded,
                #[cfg(feature = "error_text")]
                (arena, star_text(arena, it)),
            )?;
            if !hit && qual.is_some() {
                return Err(says!(
                    arena,
                    UnknownColumn,
                    "no such table: {}",
                    Nm(qual.unwrap_or_default())
                ));
            }
            for (r, nm) in expanded.iter() {
                result_affs.push(item_result_affinity(r));
                result_named.push(false);
                items.push(r.clone());
                item_aliases.push(None);
                result_names.push(nm.clone());
            }
        }
        #[cfg(feature = "window")]
        cur.win.ok.set(false);
        // The pin's "too many columns in result set" once `*` is
        // expanded (v0.16 fix, ungated; the parser counts the
        // written items).
        if items.len() > crate::sql::parser::MAX_COLUMN {
            return Err(Error::Schema {
                kind: SchemaKind::TooManyColumns,
            });
        }
        // The pin's "HAVING clause on a non-aggregate query":
        // HAVING needs a GROUP BY or an aggregate in the result
        // list (aggregates elsewhere do not count).
        if stmt.having.is_some()
            && stmt.group_by.is_empty()
            && !items.iter().any(crate::query::has_result_agg)
        {
            return Err(Error::Schema {
                kind: SchemaKind::HavingWithoutAggregate,
            });
        }
        // `sql`: result-column aliases become visible to every
        // clause resolved below (and to subqueries inside them),
        // after the current scope's own columns (the pin's
        // `lookupName` order). The result list above never sees
        // them — there an alias is "no such column" on the pin.
        #[cfg(feature = "sql")]
        for (a, r) in item_aliases.iter().zip(items.iter()) {
            if let Some(a) = a {
                cur.aliases.push((a.clone(), r.clone()));
            }
        }
        #[cfg(feature = "planner")]
        self.enter_loops(inside);
        let hoisted = self.plan_on(
            stmt.from.as_slice(),
            arena,
            &cur,
            enclosing,
            sources.as_mut_slice(),
            using,
            &mut planner,
        )?;
        #[cfg(feature = "fts5")]
        let rank_order;
        #[cfg_attr(not(feature = "vtab"), allow(unused_mut))]
        let mut filter = match &stmt.filter {
            None => hoisted,
            Some(e) => {
                let r = crate::query::resolve_where::<S::Error>(
                    e,
                    arena,
                    &cur,
                    enclosing,
                    true,
                    &mut planner,
                )?;
                // None of this query's aggregates, and none of an
                // enclosing query's unless this query aggregates
                // (v0.16: the pin's "misuse of aggregate").
                let aggregates =
                    !stmt.group_by.is_empty() || items.iter().any(crate::query::has_result_agg);
                if self.coded() && crate::query::where_agg(&r, aggregates) {
                    return Err(crate::query::agg_misuse(
                        arena,
                        e,
                        stmt.items.as_slice(),
                        aggregates,
                    ));
                }
                Some(and_expr(hoisted, r))
            }
        };
        #[cfg(feature = "json")]
        json_tvf::plan_json_cons(
            sources.as_mut_slice(),
            &cur,
            (base_width, cur.first_src),
            &mut filter,
        )?;
        // v0.17 (`planner`): a join the planner orders asks its
        // virtual tables' xBestIndex once the order is known (below).
        #[cfg(all(feature = "vtab", feature = "planner"))]
        let vt_deferred = join::join_eligible(sources.as_slice());
        #[cfg(all(feature = "vtab", not(feature = "planner")))]
        let vt_deferred = false;
        // v0.16 (`vtab`): each virtual table's xBestIndex.
        #[cfg(feature = "vtab")]
        {
            // A one-term ORDER BY of a column (`aOrderBy`).
            let order = match stmt.order_by.as_slice() {
                [(Expr::Column { name, .. }, o)] if sources.len() == 1 => {
                    Some((handle_bytes(arena, *name), o.desc))
                }
                _ => None,
            };
            // A lone max(column)'s `ORDER BY column DESC` (v0.17 review
            // fix, `planner`: the pin's `minMaxQuery`; min()'s
            // NULLS LAST order is not offered to a virtual table).
            #[cfg(feature = "planner")]
            let order = order.or_else(|| {
                if !stmt.order_by.is_empty()
                    || !stmt.group_by.is_empty()
                    || stmt.having.is_some()
                    || sources.len() != 1
                {
                    return None;
                }
                let (arg, o) = crate::xmulti::minmax(items.as_slice(), &[], false, &|_| true)?;
                let RExpr::Column(slot, ..) = arg else {
                    return None;
                };
                let c = slot.checked_sub(cur.offsets.as_slice().first().copied()?)?;
                let col = cur.sources.as_slice().first()?.columns.as_slice().get(c)?;
                o.desc.then_some((col.0.as_slice(), true))
            });
            let consumed = if vt_deferred {
                false
            } else {
                self.plan_vtab_cons(sources.as_mut_slice(), &cur, &mut filter, order)?
            };
            // An fts5 table's ORDER BY rank (`orderByConsumed`): its
            // rows come in the pin's sorter order (leaf `fts5`).
            #[cfg(feature = "fts5")]
            {
                rank_order = consumed
                    && stmt.group_by.is_empty()
                    && !stmt.distinct
                    && !items.iter().any(crate::query::has_result_agg);
            }
            let _ = consumed;
        }
        // GROUP BY / HAVING / ORDER BY terms: an output ordinal
        // or alias substitutes the item expression itself
        // (SQLite's rule, per clause — see `resolve_term`), so
        // evaluation never needs an output-row context.
        let mut group_by = AVec::new();
        for e in stmt.group_by.iter() {
            let r = self.resolve_term(
                e,
                TermClause::Group,
                arena,
                items.as_slice(),
                item_aliases.as_slice(),
                &cur,
                enclosing,
                &mut planner,
            );
            #[cfg(feature = "error_text")]
            nth_term(&r, arena, (true, group_by.len()), stmt, items.len());
            let r = r?;
            // A window call there (through an ordinal or alias):
            // the pin's "misuse of window function" (v0.16,
            // `window`).
            #[cfg(feature = "window")]
            if crate::window::has_win(&r) {
                return Err(Error::Schema {
                    kind: SchemaKind::MisusedWindow,
                });
            }
            // The pin: "aggregate functions are not allowed in
            // the GROUP BY clause" (directly, or through an
            // ordinal / alias naming an aggregate item).
            if has_agg(&r) {
                return Err(says!(
                    arena,
                    MisusedAggregate,
                    "aggregate functions are not allowed in the GROUP BY clause"
                ));
            }
            #[cfg(feature = "sql")]
            crate::query::key_coll::<S::Error>(
                crate::query::expr_coll(&r).unwrap_or_default(),
                enclosing,
            )?;
            group_by.push(r);
        }
        // DISTINCT's key is every result column (v0.17).
        #[cfg(feature = "sql")]
        if stmt.distinct {
            for it in items.iter() {
                crate::query::key_coll::<S::Error>(
                    crate::query::expr_coll(it).unwrap_or_default(),
                    enclosing,
                )?;
            }
        }
        #[cfg(feature = "planner")]
        self.enter_loops(after);
        #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
        let mut having = match &stmt.having {
            None => None,
            Some(e) => Some(self.resolve_term(
                e,
                TermClause::Having,
                arena,
                items.as_slice(),
                item_aliases.as_slice(),
                &cur,
                enclosing,
                &mut planner,
            )?),
        };
        #[cfg(feature = "window")]
        if having.as_ref().is_some_and(crate::window::has_win) {
            return Err(Error::Schema {
                kind: SchemaKind::MisusedWindow,
            });
        }
        // Only GROUP BY or an aggregate in the result list makes
        // the query an aggregate one (v0.16 fix, ungated: an
        // aggregate in ORDER BY alone is the pin's "misuse of
        // aggregate" — hipp aggregated the query to one row).
        // HAVING needs one of them already (checked above).
        // (An EXISTS's inert aggregate counts here: the pin
        // aggregates `SELECT EXISTS(SELECT max(t.a) FROM u) FROM
        // t` to one row.)
        let has_agg = !group_by.is_empty() || items.iter().any(crate::query::has_result_agg);
        // A compound head's ORDER BY resolves against the
        // combined result (comp_order), not this core's rows,
        // so the term loop is skipped for it.
        let mut order_by: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
        // Which result column each ORDER BY term names, if any
        // (v0.16 review fix, `window`; see `window::order_copies`).
        #[cfg(feature = "window")]
        let mut order_refs: AVec<Option<usize>> = AVec::new();
        if stmt.compound.is_empty() {
            // Window calls are allowed in ORDER BY terms too.
            #[cfg(feature = "window")]
            cur.win.ok.set(true);
            // An ORDER BY the pin never codes (a FROM-less core's, an
            // aggregate one's without GROUP BY: see below) raises none
            // of its code-generation errors (v0.17 review fix:
            // `SELECT 1 ORDER BY (1,2)` is 1 there; `query::late`).
            #[cfg(feature = "sql")]
            if group_by.is_empty() && (sources.is_empty() || has_agg) {
                cur.late.set(Some(None));
            }
            for (e, dir) in stmt.order_by.iter() {
                let r = self.resolve_term(
                    e,
                    TermClause::Order,
                    arena,
                    items.as_slice(),
                    item_aliases.as_slice(),
                    &cur,
                    enclosing,
                    &mut planner,
                );
                #[cfg(feature = "error_text")]
                nth_term(&r, arena, (false, order_by.len()), stmt, items.len());
                let r = r?;
                #[cfg(feature = "window")]
                order_refs.push(order_ref(
                    e,
                    &r,
                    arena,
                    items.as_slice(),
                    item_aliases.as_slice(),
                ));
                // v0.16: the term sorts by its collation.
                let mut dir = *dir;
                dir.coll = crate::query::expr_coll(&r).unwrap_or_default();
                #[cfg(feature = "sql")]
                crate::query::key_coll::<S::Error>(dir.coll, enclosing)?;
                order_by.push((r, dir));
            }
            #[cfg(feature = "window")]
            cur.win.ok.set(false);
        }
        #[cfg(feature = "sql")]
        let late = cur.late.take().flatten();
        #[cfg(feature = "fts5")]
        if rank_order {
            order_by.clear();
        }
        // The window classes (v0.16, `window`).
        #[cfg(feature = "window")]
        {
            crate::window::order_copies(
                items.as_mut_slice(),
                order_by.as_mut_slice(),
                order_refs.as_slice(),
                stmt.distinct,
            );
            crate::window::classify(items.as_mut_slice(), order_by.as_mut_slice());
            // The pin reads the columns of a SELECT with a window call
            // through a subquery, whose column types look their
            // collations up (v0.17).
            #[cfg(feature = "functions")]
            {
                let order = order_by.iter().map(|(e, _)| e);
                if items.iter().any(crate::window::has_win)
                    || order.clone().any(crate::window::has_win)
                {
                    for e in items.iter().chain(order) {
                        crate::query::column_colls::<S::Error>(e)?;
                    }
                }
            }
        }
        // A subquery inside an aggregate's arguments needs
        // per-group-row execution (v0.11, the `sql` feature);
        // without it the plan is refused, as in v0.6.
        if cfg!(not(feature = "sql"))
            && (items.iter().any(crate::query::sub_in_agg_args)
                || having.as_ref().is_some_and(crate::query::sub_in_agg_args)
                || order_by
                    .iter()
                    .any(|(e, _)| crate::query::sub_in_agg_args(e)))
        {
            return Err(Error::Unsupported);
        }
        // An auxiliary function in an aggregate query over a
        // full-text table: the pin's columns there are aggregate
        // columns, which xFindFunction does not overload ("unable to
        // use function bm25 in the requested context"; v0.16 review
        // fix, `fts5`: hipp computed it).
        #[cfg(feature = "fts5")]
        if has_agg
            && cur.sources.iter().any(|s| s.fts_col.is_some())
            && items
                .iter()
                .chain(having.iter())
                .chain(order_by.iter().map(|(e, _)| e))
                .any(|e| {
                    crate::query::any_scalar(e, &|f| {
                        #[cfg(feature = "fts4")]
                        if matches!(f, crate::query::ScalarFn::Fts3(_)) {
                            return true;
                        }
                        matches!(f, crate::query::ScalarFn::Fts5(_))
                    })
                })
        {
            return Err(Error::Schema {
                kind: SchemaKind::Fts5Context,
            });
        }
        // A core over no table makes one row, which satisfies its
        // ORDER BY: the pin's loop over no table never computes the
        // terms (`nOBSat`; DISTINCT likewise), so an aggregate there
        // is no misuse either (v0.17 fix: hipp sorted the one row,
        // and failed on a term that errors or aggregates).
        let free = sources.is_empty() && !has_agg && stmt.compound.is_empty();
        if self.coded()
            && !has_agg
            && !free
            && order_by.iter().any(|(e, _)| crate::query::has_agg(e))
        {
            return Err(misused_agg(arena, stmt));
        }
        // An aggregate inside another's arguments (`sum(max(a))`,
        // or one of this query's inside a subquery argument).
        if self.coded()
            && items
                .iter()
                .chain(having.iter())
                .chain(order_by.iter().map(|(e, _)| e))
                .any(crate::query::has_nested_agg)
        {
            return Err(misused_agg(arena, stmt));
        }
        // An aggregate query without GROUP BY makes one row: the pin
        // drops its ORDER BY (`sSort.pOrderBy = 0`), only the
        // aggregates in it still accumulating — so the rest of a
        // term is never evaluated (v0.17 review fix: hipp sorted the
        // one row, and failed on a term that errors). A window query
        // keeps it (the pin's rewrite sorts the outer query).
        #[cfg(feature = "window")]
        let plain = crate::window::calls(items.as_slice(), order_by.as_slice()).is_empty();
        // The pin's rewrite moves a window query's own aggregates into
        // an inner query, but none of those a nested subquery holds
        // outside the window calls: "misuse of aggregate".
        #[cfg(feature = "window")]
        if !plain
            && items
                .iter()
                .chain(order_by.iter().map(|(e, _)| e))
                .any(crate::window::strands_agg)
        {
            return Err(Error::Schema {
                kind: SchemaKind::MisusedAggregate,
            });
        }
        #[cfg(not(feature = "window"))]
        let plain = true;
        // A core over no table keeps only the enclosing queries'
        // aggregates of its ORDER BY (v0.17 review fix: `SELECT
        // (SELECT 1 ORDER BY sum(t.a)) FROM t` is one row; see
        // `query::dropped_term_aggs`, which lifts one inside a
        // subquery of the term too). A window query keeps it (see
        // above).
        let dropped = plain && group_by.is_empty() && (has_agg || free);
        if dropped && !order_by.is_empty() {
            let mut kept: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
            for (e, o) in order_by.iter() {
                let mut aggs = AVec::new();
                crate::query::dropped_term_aggs(e, has_agg, &mut aggs);
                for a in aggs {
                    kept.push((a, *o));
                }
            }
            order_by = kept;
        }
        // A code-generation error of a term the pin codes after all.
        #[cfg(feature = "sql")]
        // (Inside an enclosing ORDER BY the pin never codes, the error
        // waits there instead: v0.17, a nested window query's own
        // ORDER BY, `SELECT 1 ORDER BY (SELECT row_number() OVER ()
        // ORDER BY (1,2))` is 1.)
        if let Some(kind) = late
            && !dropped
        {
            crate::query::late::<S::Error>(kind, &cur, enclosing)?;
        }
        // (The result aliases stay visible to the flattener's WHERE
        // push-down, v0.17: the pin's WHERE reads `x` of `column1 AS
        // x` as the item it names, `resolveAlias`, before it pushes
        // the term.)
        #[cfg(not(feature = "planner"))]
        cur.aliases.clear();
        // An EXISTS is planned with no ORDER BY or DISTINCT: the pin's
        // `IgnorableOrderby` drops them before its planner runs (v0.17;
        // they are resolved, and dropped for good by `mark_exists_inert`).
        #[cfg(feature = "expr_index")]
        let exists = stmt.first_row == 2;
        #[cfg(feature = "expr_index")]
        if exists {
            order_by.clear();
        }
        #[cfg(feature = "planner")]
        self.enter_loops(before);
        #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
        let mut limit = self.plan_limit(stmt.limit.as_deref(), arena)?;
        // The unread columns that only read subqueries about to be
        // merged (`flatten::replan_pruned`).
        #[cfg(feature = "planner")]
        let mut unread: AVec<usize> = AVec::new();
        #[cfg(feature = "planner")]
        for c in stmt.unread.iter() {
            let kept = |(i, f): (usize, &crate::sql::FromSource)| {
                let o = cur.offsets.as_slice().get(i).copied().unwrap_or(0);
                let n = sources.as_slice().get(i).map_or(0, |s| s.ncols);
                let r = crate::query::RefRange {
                    w: (o, o.saturating_add(n)),
                    s: (cur.first_src + i, cur.first_src + i + 1),
                };
                !f.flat
                    && items
                        .as_slice()
                        .get(*c)
                        .is_some_and(|e| crate::query::expr_refs_range(e, &r))
            };
            if !stmt.from.iter().enumerate().any(kept) {
                unread.push(*c);
            }
        }
        // v0.17 (`planner`): the pin's query flattener, WHERE
        // push-down, unused subquery columns and EXISTS-to-join
        // (`session::flatten`), before the join is planned.
        #[cfg(feature = "planner")]
        let view_names = self.flatten_core(
            arena,
            stmt,
            enclosing,
            (base_width, base_src),
            flatten::Parts {
                sources: &mut sources,
                cur: &mut cur,
                items: &mut items,
                filter: &mut filter,
                group_by: &mut group_by,
                having: &mut having,
                order_by: &mut order_by,
                limit: &mut limit,
                result_names: result_names.as_slice(),
                result_named: result_named.as_slice(),
                has_agg,
                raw,
            },
        )?;
        #[cfg(feature = "planner")]
        cur.aliases.clear();
        #[cfg(feature = "planner")]
        for c in unread.iter() {
            if let Some(it) = items.as_mut_slice().get_mut(*c) {
                *it = RExpr::Literal(OwnedValue::Null);
            }
        }
        #[cfg(feature = "sql")]
        crate::query::fix_constants::<S::Error>(
            filter.as_mut(),
            sources.as_mut_slice(),
            &cur,
            enclosing,
            has_agg || stmt.distinct,
            &self.env,
        );
        // v0.16 (`expr_index`): each table source's index access
        // path, the pin's choice (`xplan`).
        // A merged compound member's loop delivers the merge key if
        // it can (`merge_core`).
        #[cfg(feature = "expr_index")]
        let merge_key: AVec<(RExpr, crate::sql::SortOrder)> = match merge {
            Some((terms, rest, colls)) if order_by.is_empty() && !has_agg => {
                let key = |j: usize, desc: bool, nulls_first: bool, c: Option<_>| {
                    items.as_slice().get(j).map(|e| {
                        (
                            e.clone(),
                            crate::sql::SortOrder {
                                desc,
                                nulls_first,
                                coll: c
                                    .or_else(|| colls.as_slice().get(j).copied().flatten())
                                    .or_else(|| crate::query::expr_coll(e))
                                    .unwrap_or_default(),
                            },
                        )
                    })
                };
                let mut out: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
                for (j, d, n, c) in terms.iter() {
                    if let Some(k) = key(*j, *d, *n, *c) {
                        out.push(k);
                    }
                }
                for j in 0..items.len() {
                    if rest
                        && !terms.iter().any(|t| t.0 == j)
                        && let Some(k) = key(j, false, true, None)
                    {
                        out.push(k);
                    }
                }
                out
            }
            _ => AVec::new(),
        };
        // A core with window functions reads its rows in the order
        // of its last window class, which the pin's innermost window
        // subquery sorts by (v0.16 fix, `window`: ties of a window's
        // order then keep the pin's order).
        #[cfg(all(feature = "expr_index", feature = "window"))]
        let win_key = if !has_agg && group_by.is_empty() {
            crate::window::class_keys(items.as_slice(), order_by.as_slice(), None)
        } else {
            None
        };
        // (A window core's key replaces its ORDER BY even when empty,
        // `OVER ()`: its rows are read in their natural order — v0.16
        // review fix.)
        #[cfg(feature = "planner")]
        let own_key = !merge_key.is_empty();
        #[cfg(all(feature = "planner", not(feature = "window")))]
        let windowed = false;
        #[cfg(all(feature = "planner", feature = "window"))]
        let windowed = win_key.is_some();
        #[cfg(feature = "planner")]
        let own_key = own_key || windowed;
        #[cfg(all(feature = "expr_index", feature = "window"))]
        let (keyed, merge_key, info_limit) = match win_key {
            Some(k) => (true, k, None),
            None => (!merge_key.is_empty(), merge_key, limit.as_ref()),
        };
        #[cfg(all(feature = "expr_index", not(feature = "window")))]
        let (keyed, info_limit) = (!merge_key.is_empty(), limit.as_ref());
        // A scalar / EXISTS subquery is planned for the LIMIT the pin's
        // `sqlite3CodeSubselect` leaves it (v0.17): its implicit 1, or a
        // written bare 1; any other `X` became `X <> 0`, which no
        // planner reads as a constant.
        #[cfg(feature = "expr_index")]
        let one = RExpr::Literal(OwnedValue::Integer(1));
        #[cfg(feature = "expr_index")]
        let info_limit = match (stmt.first_row, stmt.limit.as_deref()) {
            // (A merged compound's LIMIT is not its members'.)
            _ if !stmt.compound.is_empty() && !stmt.order_by.is_empty() => None,
            (0, _) => info_limit,
            (_, None | Some(Expr::Literal(Literal::Integer(1)))) => Some(&one),
            (_, Some(_)) => None,
        };
        #[cfg(feature = "planner")]
        self.plan_out.set(-1);
        #[cfg(feature = "pragma_settings")]
        self.reverse_subqueries(
            sources.as_mut_slice(),
            &xindex::CoreInfo {
                items: items.as_slice(),
                filter: None,
                group_by: group_by.as_slice(),
                having: having.as_ref(),
                order_by: if keyed {
                    merge_key.as_slice()
                } else {
                    order_by.as_slice()
                },
                has_agg,
                distinct: stmt.distinct && !exists,
                limit: None,
                also_reads: &[],
            },
        );
        // v0.17 (`planner`): a join of tables in the pin's order
        // (`session::join`), the core laid out in it.
        #[cfg(feature = "planner")]
        let mut join_key = if own_key {
            merge_key.clone()
        } else {
            AVec::new()
        };
        // (A window query's own ORDER BY is read by its outer select, so
        // it goes along as result columns.)
        #[cfg(feature = "planner")]
        let nitems = items.len();
        #[cfg(feature = "planner")]
        if own_key {
            for (e, _) in order_by.iter() {
                items.push(e.clone());
            }
        }
        // (A merged compound member's join is planned for the merge
        // key, and a window query's for its innermost sort, as the
        // ORDER BY it is on the pin.)
        #[cfg(feature = "planner")]
        let joined = (!keyed || own_key && sources.len() > 1)
            && !raw
            && self.plan_join(
                arena,
                &mut sources,
                &mut cur,
                (base_width, base_src),
                &mut items,
                &mut filter,
                &mut group_by,
                &mut having,
                if own_key {
                    &mut join_key
                } else {
                    &mut order_by
                },
                has_agg,
                stmt.distinct && !exists && !windowed,
                info_limit,
                // (The flattener simplified the LEFT JOINs.)
                true,
            )?;
        #[cfg(feature = "planner")]
        while items.len() > nitems {
            let Some(e) = items.pop() else { break };
            if let Some(t) = order_by.as_mut_slice().get_mut(items.len() - nitems) {
                t.0 = e;
            }
        }
        #[cfg(not(feature = "planner"))]
        let joined = false;
        // v0.17 (`planner`): the deferred xBestIndex calls, in the
        // join's order; then no JSON table-valued function may read a
        // source after it.
        #[cfg(all(feature = "vtab", feature = "planner"))]
        if vt_deferred {
            self.plan_vtab_cons(sources.as_mut_slice(), &cur, &mut filter, None)?;
        }
        #[cfg(all(feature = "json", feature = "planner"))]
        json_tvf::fix_tvf_order::<S::Error>(sources.as_mut_slice(), &cur, &mut filter, joined)
            .map_err(|_| Error::Unsupported)?;
        #[cfg(feature = "planner")]
        if !joined && !raw && stmt.from.iter().any(|f| f.flat) {
            join::settle_ons(sources.as_mut_slice(), &cur, &mut filter);
        }
        #[cfg(feature = "expr_index")]
        if !joined && !raw {
            self.plan_accesses(
                arena,
                sources.as_mut_slice(),
                cur.offsets.as_slice(),
                cur.first_src,
                (base_width, base_src),
                &xindex::CoreInfo {
                    items: items.as_slice(),
                    filter: filter.as_ref(),
                    group_by: group_by.as_slice(),
                    having: having.as_ref(),
                    order_by: if keyed {
                        merge_key.as_slice()
                    } else {
                        order_by.as_slice()
                    },
                    has_agg,
                    distinct: stmt.distinct && !exists,
                    limit: info_limit,
                    also_reads: order_by.as_slice(),
                },
            )?;
        }
        #[cfg(feature = "planner")]
        if let Some(f) = filter.as_mut() {
            let mut tabs = AVec::new();
            for ((i, sp), &base) in sources.iter().enumerate().zip(cur.offsets.iter()) {
                if !sp.temp && sp.derived.is_none() {
                    tabs.push((
                        sp.root,
                        crate::xplan::Src {
                            base,
                            ncols: sp.ncols,
                            src: cur.first_src.saturating_add(i),
                            rowid_alias: sp.rowid_alias,
                        },
                    ));
                }
            }
            self.mark_in_loops(f, tabs.as_slice(), cur.end().0);
        }
        #[cfg(not(feature = "expr_index"))]
        let _ = joined;
        #[cfg(not(feature = "expr_index"))]
        let keyed = false;
        // An ORDER BY the lone table's loop delivers whole is no
        // sorter on the pin: none of its terms is computed (v0.17
        // fix, ungated: `ORDER BY rowid, abs(-9223372036854775808)`
        // and `ORDER BY a, abs(..)` over a UNIQUE NOT NULL `a` answer;
        // see `xplan::order_sat` for the distinct rows' later terms).
        // (Its plain column terms stay, harmless, for a reader that
        // matches its order against them: `sub_delivers`.)
        if plain
            && !has_agg
            && group_by.is_empty()
            && !keyed
            && !joined
            && let [sp] = sources.as_slice()
        {
            if order_delivered(
                sp,
                (
                    cur.offsets.as_slice().first().copied().unwrap_or(0),
                    cur.first_src,
                ),
                order_by.as_slice(),
            ) {
                let mut kept: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
                for t in order_by.iter() {
                    if matches!(skip_coll(&t.0), RExpr::Column(..) | RExpr::Rowid(_)) {
                        kept.push(t.clone());
                    }
                }
                order_by = kept;
            } else {
                // (Its WHERE's constant columns too: `sub_sat`; a part
                // it delivers is EXPLAIN QUERY PLAN's to show.)
                #[cfg(feature = "planner")]
                let co = flatten::is_coroutine(sources.as_slice(), 0);
                #[cfg(feature = "sql")]
                if let Some(SourcePlan {
                    derived: Some(d),
                    ncols,
                    ..
                }) = sources.as_mut_slice().first_mut()
                {
                    let base = cur.offsets.as_slice().first().copied().unwrap_or(0);
                    let band = crate::query::RefRange {
                        w: (base, base.saturating_add(*ncols)),
                        s: (cur.first_src, cur.first_src.saturating_add(1)),
                    };
                    let sat = |d: &crate::query::SubPlan| {
                        sub_sat(
                            d,
                            cur.offsets.as_slice(),
                            order_by.as_slice(),
                            filter.as_ref(),
                            &band,
                        )
                    };
                    let k = sat(d);
                    // A materialization is read backwards when that
                    // delivers more (`wherePathMatchSubqueryOB`).
                    #[cfg(feature = "planner")]
                    let k = {
                        if !co {
                            d.backwards = true;
                            let r = sat(d);
                            d.backwards = r > k;
                            r.max(k)
                        } else {
                            k
                        }
                    };
                    if k >= order_by.len() {
                        order_by.clear();
                    }
                    #[cfg(feature = "explain")]
                    if let Some(s) = sources.as_mut_slice().first_mut() {
                        s.eqp.natural = s.eqp.natural.max(k);
                    }
                }
            }
        }
        // A materialization whose order is the ORDER BY's reversed is
        // read backwards (`wherePathMatchSubqueryOB`).
        #[cfg(feature = "planner")]
        if plain
            && !joined
            && !keyed
            && !group_by.is_empty()
            && !order_by.is_empty()
            && sources.len() == 1
            && !flatten::is_coroutine(sources.as_slice(), 0)
            && let Some(d) = sources
                .as_mut_slice()
                .first_mut()
                .and_then(|s| s.derived.as_deref_mut())
        {
            let at = cur.offsets.as_slice();
            let (o, g) = (order_by.as_slice(), group_by.as_slice());
            if ob_grp(g, o) && sub_delivers(d, at, &[], g) && !sub_delivers(d, at, o, &[]) {
                d.backwards = true;
                d.backwards = sub_delivers(d, at, o, &[]);
            }
        }
        // The groups a lone FROM subquery's order delivers come in
        // its order, and an ORDER BY equal to the GROUP BY in that
        // order's directions is no sorter (`groups_sorted_at`, the
        // pin's `orderByGrp` with `sqlite3WhereIsSorted`; v0.17 review
        // fix: a subquery ordered `1 COLLATE NOCASE` kept its NOCASE
        // order there, hipp sorted the groups again).
        #[cfg(feature = "sql")]
        if plain
            && !group_by.is_empty()
            && let [sp] = sources.as_slice()
            && let Some(d) = sp.derived.as_deref()
            && ob_grp(group_by.as_slice(), order_by.as_slice())
            && sub_delivers(d, cur.offsets.as_slice(), &[], group_by.as_slice())
            && sub_delivers(d, cur.offsets.as_slice(), order_by.as_slice(), &[])
        {
            order_by.clear();
        }
        // v0.17 (`json`): the pin stores the rows of a window query, and
        // of a GROUP BY its loops do not deliver, which keep no JSON
        // subtype.
        #[cfg(feature = "json")]
        let gen_slots = {
            #[cfg(feature = "window")]
            let win = !crate::window::calls(items.as_slice(), order_by.as_slice()).is_empty();
            #[cfg(not(feature = "window"))]
            let win = false;
            let sorted = !group_by.is_empty()
                && !groups_delivered(sources.as_slice(), group_by.as_slice(), &cur);
            if win || sorted {
                let band = crate::query::RefRange {
                    w: (base_width, cur.end().0),
                    s: (0, 0),
                };
                let keys = if win { &[] } else { group_by.as_slice() };
                for e in items
                    .as_mut_slice()
                    .iter_mut()
                    .chain(having.iter_mut())
                    .chain(order_by.as_mut_slice().iter_mut().map(|(e, _)| e))
                {
                    crate::jsub::drop_subtypes(e, band, win, sorted, keys);
                }
            }
            // (Then its generated columns get theirs.)
            let mut cols = AVec::new();
            let at = (base_width, cur.first_src);
            source_gens(&sources, at, &|sp, c| self.index_has(sp, c), &mut cols);
            if !cols.is_empty() {
                for s in sources.as_mut_slice() {
                    crate::jsub::place_source(s, &cols);
                }
                let keys = group_by.clone();
                for e in filter.iter_mut().chain(group_by.as_mut_slice()) {
                    crate::jsub::place_in(e, &cols, false);
                }
                for e in items
                    .as_mut_slice()
                    .iter_mut()
                    .chain(having.iter_mut())
                    .chain(order_by.as_mut_slice().iter_mut().map(|(e, _)| e))
                {
                    if !sorted {
                        crate::jsub::place_in(e, &cols, win);
                    } else if !win {
                        crate::jsub::place_keys(e, keys.as_slice(), group_by.as_slice());
                    }
                }
                if sorted || win {
                    cols.clear();
                }
            }
            cols
        };
        // v0.16 (`json`, `vtab`): what a lateral `json_each` or
        // virtual table may drop from the rows it joins onto; and
        // (`vtab`) each virtual table's constraints (its xBestIndex).
        #[cfg(any(feature = "json", feature = "vtab"))]
        {
            let mut rest: AVec<&RExpr> = AVec::new();
            for e in items
                .iter()
                .chain(filter.iter())
                .chain(group_by.iter())
                .chain(having.iter())
                .chain(order_by.iter().map(|(e, _)| e))
            {
                rest.push(e);
            }
            json_tvf::plan_tvf_dead(
                sources.as_mut_slice(),
                cur.offsets.as_slice(),
                rest.as_slice(),
            );
            #[cfg(feature = "fts5")]
            vtab::plan_content_used(
                sources.as_mut_slice(),
                cur.offsets.as_slice(),
                rest.as_slice(),
            );
        }
        let keys = CompKeys {
            names: item_aliases,
            colls: core_colls(items.as_slice(), &[]),
            items: items.clone(),
            scope: cur,
        };
        Ok(CorePlan {
            sources,
            items,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset: self.plan_limit(stmt.offset.as_deref(), arena)?,
            has_agg,
            result_names,
            #[cfg(feature = "json")]
            gen_slots,
            result_affs,
            result_named,
            keys,
            #[cfg(feature = "planner")]
            view_names,
            #[cfg(feature = "nested_from")]
            nest,
        })
    }

    /// Whether source `sp` reads an index that holds its table's column
    /// `c`, from which the pin then takes a VIRTUAL one.
    #[cfg(feature = "json")]
    fn index_has(&self, sp: &SourcePlan, c: usize) -> bool {
        #[cfg(feature = "expr_index")]
        if let Some(a) = sp.access.as_deref() {
            let holds = |i: &crate::schema::IndexDef| {
                i.root == a.root && i.columns.iter().any(|k| k.col == Some(c))
            };
            return a.root != 0
                && match &a.cover {
                    Some(m) => m.iter().any(|x| *x == Some(c)),
                    // (Another database's index: not looked up.)
                    None => !sp.temp && self.catalog.indexes.iter().any(holds),
                };
        }
        #[cfg(not(feature = "expr_index"))]
        let _ = (sp, c);
        false
    }

    /// A FROM source that names no table or view: a table-valued
    /// pragma function or the empty temp schema, as the derived
    /// table of its rows (v0.16, `sql`). Out of line: `plan_from` is
    /// on the stack once per level of nested FROM subqueries.
    #[cfg(feature = "sql")]
    #[inline(never)]
    fn synth_source(
        &self,
        s: &crate::sql::FromSource,
        arena: &Arena,
    ) -> Result<Option<Box<crate::sql::SelectStmt>>, S::Error> {
        let n = handle_bytes(arena, s.table);
        // A table-valued pragma function's schema qualifier is
        // ignored, as on the pin (its `schema` argument chooses the
        // database; v0.16, `attach`).
        #[cfg(feature = "attach")]
        if s.schema.is_some() && n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_")) {
            let mut s2 = s.clone();
            s2.schema = None;
            return self.synth_source(&s2, arena);
        }
        let ca = &self.catalog_arena;
        let exists =
            self.catalog.find_readable(ca, n).is_some() || self.catalog.find_view(ca, n).is_some();
        if exists && s.args.is_some() {
            return Err(says!(
                arena,
                UnknownFunction,
                "'{}' is not a function",
                Nm(n)
            ));
        }
        if exists {
            return Ok(None);
        }
        match self.pragma_source(arena, n, s.args.as_ref())? {
            Some(sel) => Ok(Some(Box::new(sel))),
            None if s.args.is_some() => {
                Err(says!(arena, UnknownFunction, "no such table: {}", Nm(n)))
            }
            None => Ok(None),
        }
    }

    /// One derived table of a FROM clause (v0.9; a view's or CTE's
    /// expansion under `sql`): planned as a subquery against
    /// `derived_scope` only (no LATERAL), its description and plan
    /// pushed; returns its width. Out of line: `plan_from` is on
    /// the stack once per level of nested FROM subqueries.
    #[cfg(feature = "sql")]
    #[inline(never)]
    fn plan_derived_source(
        &self,
        s: &crate::sql::FromSource,
        d: &crate::sql::SelectStmt,
        arena: &Arena,
        derived_scope: &[crate::query::ScopeGroup],
        descs: &mut AVec<crate::query::SourceDesc>,
        plans: &mut AVec<SourcePlan>,
    ) -> Result<usize, S::Error> {
        use crate::query::SourceDesc;
        // v0.16: an expanded view or CTE, possibly recursive.
        #[cfg(feature = "sql")]
        let mut dplan = match s.cte.as_ref().map(|c| c.rec) {
            Some(crate::sql::RecMark::Body { split, id }) => {
                self.plan_recursive(d, split, id, s.cte.as_deref(), arena, derived_scope)?
            }
            _ => self.plan_subquery(d, arena, derived_scope)?,
        };
        #[cfg(not(feature = "sql"))]
        let dplan = self.plan_subquery(d, arena, derived_scope)?;
        // The pin first plans a view by itself, for its columns: a name
        // that only its reader has fails there (v0.17; a name in double
        // quotes is a string there, and the reader's column here).
        #[cfg(feature = "sql")]
        if !dplan.uncorrelated && s.cte.as_ref().is_some_and(|c| c.view) {
            self.plan_subquery(d, arena, &[])?;
        }
        let w = dplan.width();
        let mut cols = AVec::new();
        let mut affs = AVec::new();
        let mut defaults = AVec::new();
        // The pin names a derived table's duplicate
        // columns `id`, `id:1`, ... — so only the first
        // is `id` to `s.id`, NATURAL and USING (review
        // regression: every duplicate stayed `id`, and
        // `SELECT *` over a USING join dropped them all).
        // A shared materialization (`CteUse::mat`) is read
        // only by a plan that needs nothing of its reader.
        #[cfg(feature = "sql")]
        {
            dplan.mat = match s.cte.as_ref() {
                Some(c) if dplan.uncorrelated => c.mat,
                _ => 0,
            };
        }
        #[cfg(feature = "planner")]
        if let Some(c) = s.cte.as_ref() {
            dplan.is_cte = c.is_cte;
            dplan.lazy = c.lazy && dplan.mat != 0;
            dplan.grp = if dplan.uncorrelated { c.grp } else { 0 };
        }
        #[cfg(feature = "planner")]
        if !s.flat && flatten::over_merged(d) {
            dplan.written = Some(Box::new(s.clone()));
        }
        #[cfg(feature = "sql")]
        if s.cte.as_ref().is_some_and(|c| c.view) {
            dplan.result_names =
                self.result_col_names(&dplan, crate::query::ScopeGroup::stack_end(derived_scope))?;
        }
        #[cfg(feature = "sql")]
        let mut names = Self::cte_names(arena, s.cte.as_deref(), &dplan)?;
        // A column list renames the result for every reader
        // (CREATE TABLE ... AS names its columns by it).
        #[cfg(feature = "sql")]
        {
            dplan.result_names = names.clone();
        }
        #[cfg(not(feature = "sql"))]
        let mut names = dplan.result_names.clone();
        crate::rules::unique_names::<S::Error>(names.as_mut_slice())?;
        // The pin reads a REAL column of a subquery it does not
        // flatten with `OP_RealAffinity` (v0.17 review fix,
        // ungated): a compound never is (it would be with equal
        // affinities, whose REAL items already read as reals); a
        // plain core is when the flattener's model says so, and
        // without that model (no `planner`) is taken to be.
        #[cfg(feature = "planner")]
        let realify = s.derived.is_some() && (!dplan.compound.is_empty() || !s.flat);
        #[cfg(not(feature = "planner"))]
        let realify = s.derived.is_some() && !dplan.compound.is_empty();
        // Its columns' collations are looked up as its column types
        // are taken (the pin's `sqlite3SubqueryColumnTypes`, at
        // prepare: an unknown one fails, v0.17), its leftmost core's.
        #[cfg(feature = "sql")]
        if !self.uncoded.get() {
            crate::query::lead_colls::<S::Error>(&dplan)?;
        }
        let mut real_cols = AVec::new();
        for (i, (nm, aff)) in names.iter().zip(dplan.result_affs.iter()).enumerate() {
            // A compound's column affinity is demoted across
            // its cores, as on the pin (ungated fix: `(SELECT
            // text_col ... UNION ALL SELECT 5)` compared as
            // TEXT).
            let mut aff = derived_col_affinity(&dplan, i, *aff);
            // (A table-valued function's is a typeless table column.)
            if s.derived.is_none() && aff == crate::record::Affinity::None {
                aff = crate::record::Affinity::Blob;
            }
            if realify && aff == crate::record::Affinity::Real {
                real_cols.push(i);
            }
            cols.push((nm.clone(), aff));
            affs.push(crate::record::Affinity::Blob);
            defaults.push(OwnedValue::Null);
        }
        dplan.real_cols = real_cols;
        let qual = match s.alias {
            Some(a) => copy_vec(handle_bytes(arena, a)),
            // A table-valued function is named by its
            // name (v0.16).
            None if s.derived.is_none() => copy_vec(handle_bytes(arena, s.table)),
            None => AVec::new(),
        };
        let mut desc = SourceDesc::new(qual, cols, None, false);
        desc.kind = s.kind;
        #[cfg(feature = "sql")]
        {
            #[cfg(feature = "planner")]
            let flat = s.flat;
            #[cfg(not(feature = "planner"))]
            let flat = true;
            let outer = s.kind.pads_left();
            desc.merge = match crate::query::Merge::of(&dplan, flat || outer) {
                crate::query::Merge::Always if outer => crate::query::Merge::Inner,
                m => m,
            };
        }
        // A view is a schema object (v0.16): `main.v.col` reaches it;
        // a table-valued pragma function is main's, the empty temp
        // schema temp's (v0.16 review fix: both were unreachable).
        #[cfg(feature = "sql")]
        if s.cte.as_ref().is_some_and(|c| c.view) {
            desc.db = self.db_no();
            #[cfg(feature = "attach")]
            {
                desc.dbname = self.own_dbname();
                // An attached database's view read on main (v0.17):
                // its database's, as its tables are (`ext_source`).
                if let Some(i) = s
                    .schema
                    .and_then(|q| self.att_index(handle_bytes(arena, q)))
                {
                    desc.db = u8::try_from(i + 4).unwrap_or(u8::MAX);
                    desc.dbname = self
                        .attached
                        .as_slice()
                        .get(i)
                        .map(|a| a.name.clone())
                        .unwrap_or_default();
                }
            }
        } else if s.derived.is_none() {
            let n = handle_bytes(arena, s.table);
            desc.db = if eq_ci(n, b"sqlite_temp_schema") || eq_ci(n, b"sqlite_temp_master") {
                2
            } else {
                1
            };
        }
        #[cfg(feature = "temp_triggers")]
        if let Some(dbs) = &self.trig.scratch {
            alter::texts::scratch_source(&mut desc, handle_bytes(arena, s.table), dbs.as_slice());
        }
        // v0.16: a derived column compares by its
        // leftmost core's item collation (BINARY when
        // the item has none — still a column's).
        for it in dplan.items.iter() {
            desc.colls
                .push(crate::query::expr_coll(it).unwrap_or_default());
        }
        for v in dplan
            .values
            .as_slice()
            .first()
            .iter()
            .flat_map(|r| r.iter())
        {
            desc.colls
                .push(crate::query::expr_coll(v).unwrap_or_default());
        }
        #[cfg(feature = "json")]
        {
            if json_tvf::wants_reader_cons(&dplan) {
                return Err(Error::Unsupported);
            }
            if s.merged {
                desc.marked = crate::jsub::mark_derived(&mut dplan);
            }
        }
        #[cfg(feature = "nested_from")]
        {
            desc.nest = dplan.cols_in.clone();
        }
        descs.push(desc);
        #[cfg(feature = "planner")]
        let vclause = s.vflat
            && dplan.values.len() >= 2
            && dplan.compound.is_empty()
            && dplan.sources.is_empty()
            && !dplan.vchain;
        plans.push(SourcePlan {
            #[cfg(feature = "explain")]
            eqp: Default::default(),
            root: 0,
            kind: s.kind,
            on: None,
            rowid_alias: None,
            ncols: w,
            affs,
            defaults,
            derived: Some(Box::new(dplan)),
            gcols: None,
            #[cfg(feature = "sql")]
            rec: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf_dead: AVec::new(),
            #[cfg(feature = "vtab")]
            vt: None,
            #[cfg(feature = "expr_index")]
            access: None,
            #[cfg(feature = "expr_index")]
            hint: crate::query::Hint::Any,
            #[cfg(feature = "sql")]
            temp: false,
            #[cfg(feature = "attach")]
            ext: 0,
            #[cfg(feature = "planner")]
            exists: false,
            #[cfg(feature = "planner")]
            vclause,
            #[cfg(feature = "planner")]
            unmatched: None,
            #[cfg(feature = "planner")]
            nullable: false,
        });
        Ok(w)
    }

    /// Plan a FROM clause's sources (v0.4; one helper for
    /// SELECT cores, subqueries and UPDATE ... FROM since
    /// v0.16): each table or derived table gets its resolution
    /// description (qualifier, columns, join kind), its absolute
    /// first slot (counting from `total`), and its executor
    /// plan. Join constraints are resolved later
    /// (`plan_using`, `plan_on`) once the whole scope exists.
    #[cfg(feature = "query")]
    #[allow(clippy::too_many_arguments)]
    fn plan_from(
        &self,
        from: &[crate::sql::FromSource],
        arena: &Arena,
        derived_scope: &[crate::query::ScopeGroup],
        mut total: usize,
        descs: &mut AVec<crate::query::SourceDesc>,
        offsets: &mut AVec<usize>,
        plans: &mut AVec<SourcePlan>,
    ) -> Result<(), S::Error> {
        use crate::query::SourceDesc;
        #[cfg(not(feature = "sql"))]
        let _ = derived_scope;
        #[cfg(feature = "explain")]
        let first = plans.len();
        #[cfg(feature = "explain")]
        let first_off = offsets.len();
        #[cfg(feature = "planner")]
        let flat_from = self.flat_from.take();
        for s in from.iter() {
            offsets.push(total);
            // v0.16: a recursive CTE's recursive reference reads
            // the row its queue gave up.
            #[cfg(feature = "sql")]
            if let Some(crate::sql::RecMark::Ref { id }) = s.cte.as_ref().map(|c| c.rec) {
                total += self.plan_rec_ref(s, id, arena, descs, plans)?;
                continue;
            }
            // v0.16 (`json`): json_each / json_tree and their jsonb_
            // forms, unless a table or view takes the name.
            #[cfg(feature = "json")]
            if s.derived.is_none() {
                let n = handle_bytes(arena, s.table);
                let k = crate::json::tvf_kind(n);
                let ca = &self.catalog_arena;
                if k != 0
                    && self.catalog.find_readable(ca, n).is_none()
                    && self.catalog.find_view(ca, n).is_none()
                {
                    total += self.plan_json_tvf(s, k, arena, descs, plans)?;
                    continue;
                }
            }
            // v0.16 (`vtab`): a virtual table, or an eponymous module.
            #[cfg(feature = "vtab")]
            if s.derived.is_none()
                && let Some(w) = self.plan_vtab_source(s, arena, descs, plans)?
            {
                total += w;
                continue;
            }
            // v0.16: a table-valued pragma function, or the empty
            // temp schema, as the derived table of its rows.
            // A table or view of the name shadows the function; given
            // arguments it is the pin's "'t' is not a function" (v0.16
            // fix: the arguments were ignored).
            #[cfg(feature = "sql")]
            let synth = if s.derived.is_none() {
                self.synth_source(s, arena)?
            } else {
                None
            };
            #[cfg(feature = "sql")]
            let derived = synth.as_ref().or(s.derived.as_ref());
            // A derived table (v0.9): planned as a subquery
            // against `derived_scope` only (no LATERAL).
            #[cfg(feature = "sql")]
            if let Some(d) = derived {
                // A view or CTE has no index (the pin's "no such
                // index", v0.16); NOT INDEXED asks for none and is
                // accepted (v0.16 review fix).
                if matches!(s.indexed, Some(crate::sql::IndexHint::By(_))) {
                    return Err(says!(
                        arena,
                        UnknownIndex,
                        "no such index: {}",
                        match s.indexed {
                            Some(crate::sql::IndexHint::By(h)) => Nm(handle_bytes(arena, h)),
                            _ => Nm(b""),
                        }
                    ));
                }
                // v0.17 (`planner`): a subquery the flattener merges
                // into this core is planned for it (`flat_raw`).
                #[cfg(feature = "planner")]
                self.flat_raw
                    .set(flat_from && s.flat && d.compound.is_empty() && d.values.is_empty());
                let w = self.plan_derived_source(s, d, arena, derived_scope, descs, plans);
                #[cfg(feature = "planner")]
                self.flat_raw.set(false);
                total += w?;
                continue;
            }
            let tname = handle_bytes(arena, s.table);
            // A table of another database (v0.16, `attach`).
            #[cfg(feature = "attach")]
            if let Some(k) = self.ext_source(s, arena)? {
                total += self.plan_ext_source(s, k, arena, descs, plans)?;
                continue;
            }
            // A TEMP table read by a main statement (v0.16): an
            // unqualified name is the temp database's first, as on
            // the pin (the router cut a `temp.` and left `main.` in).
            #[cfg(feature = "sql")]
            if !self.is_temp && (s.in_temp || !s.qualified) {
                match self.temp.as_deref() {
                    Some(tc) if let Some(tt) = tc.catalog.find(&tc.catalog_arena, tname) => {
                        total += self.plan_temp_source(s, tc, tt, arena, descs, plans)?;
                        continue;
                    }
                    _ if s.in_temp => return Err(no_such_source(arena, s)),
                    _ => {}
                }
            }
            #[cfg(feature = "sql")]
            let found = self.catalog.find_readable(&self.catalog_arena, tname);
            #[cfg(not(feature = "sql"))]
            let found = self.catalog.find(&self.catalog_arena, tname);
            let t = match found {
                Some(t) => t.usable()?,
                None => {
                    if self.catalog.find_view(&self.catalog_arena, tname).is_some() {
                        // Views are inert (SPEC §2): stored,
                        // never executed.
                        return Err(Error::Unsupported);
                    }
                    #[cfg(feature = "sql")]
                    return Err(self.no_such_from(arena, s));
                    #[cfg(not(feature = "sql"))]
                    return Err(Error::Schema {
                        kind: SchemaKind::UnknownTable,
                    });
                }
            };
            #[cfg(feature = "sql")]
            #[allow(unused_variables)]
            let hint = {
                let by = s.indexed;
                // (An ALTER TABLE's scratch copy has no index.)
                #[cfg(feature = "temp_triggers")]
                let by = by.filter(|_| self.trig.scratch.is_none());
                self.index_hint(arena, t, by)?
            };
            let mut cols = AVec::new();
            let mut affs = AVec::new();
            let mut defaults = AVec::new();
            for c in t.columns.iter() {
                cols.push((
                    copy_vec(handle_bytes(&self.catalog_arena, c.name)),
                    c.affinity,
                ));
                affs.push(c.affinity);
                defaults.push(read_default(&self.catalog_arena, c));
            }
            let qual = match s.alias {
                Some(a) => copy_vec(handle_bytes(arena, a)),
                None => copy_vec(tname),
            };
            let mut desc = SourceDesc::new(qual, cols, t.rowid_alias, t.has_rowid());
            desc.kind = s.kind;
            desc.colls = table_colls(t);
            #[cfg(feature = "sql")]
            {
                desc.db = self.db_no();
            }
            #[cfg(feature = "attach")]
            {
                desc.dbname = self.own_dbname();
            }
            desc.schema_table = t.root == 1 && s.alias.is_none();
            // The temp database's schema table answers to its own
            // names only, whatever the FROM clause wrote (v0.16
            // review fix: `sqlite_schema.name FROM temp.sqlite_schema`).
            #[cfg(feature = "sql")]
            if self.is_temp && desc.schema_table {
                desc.qualifier = copy_vec(b"sqlite_temp_master");
            }
            #[cfg(feature = "temp_triggers")]
            if let Some(dbs) = &self.trig.scratch {
                alter::texts::scratch_source(&mut desc, tname, dbs.as_slice());
            }
            // An ALTER TABLE tracing references to its table (v0.16).
            #[cfg(feature = "sql")]
            if let Some(tr) = &self.alter_trace
                && eq_ci(tr.borrow().table.as_slice(), tname)
            {
                tr.borrow_mut().from.push(s.table.pos);
                desc.trace = Some((tr.clone(), s.alias.is_some()));
            }
            descs.push(desc);
            let gcols = if t.has_generated() {
                self.table_rules(arena, t)?
                    .and_then(|r| r.gcols)
                    .map(Box::new)
            } else {
                None
            };
            plans.push(SourcePlan {
                #[cfg(feature = "explain")]
                eqp: Default::default(),
                root: t.root,
                kind: s.kind,
                on: None,
                rowid_alias: t.rowid_alias,
                ncols: t.columns.len(),
                affs,
                defaults,
                derived: None,
                gcols,
                #[cfg(feature = "sql")]
                rec: 0,
                #[cfg(any(feature = "json", feature = "vtab"))]
                tvf: 0,
                #[cfg(any(feature = "json", feature = "vtab"))]
                tvf_dead: AVec::new(),
                #[cfg(feature = "vtab")]
                vt: None,
                #[cfg(feature = "expr_index")]
                access: None,
                #[cfg(feature = "expr_index")]
                hint,
                #[cfg(feature = "sql")]
                temp: false,
                #[cfg(feature = "attach")]
                ext: 0,
                #[cfg(feature = "planner")]
                exists: false,
                #[cfg(feature = "planner")]
                vclause: false,
                #[cfg(feature = "planner")]
                unmatched: None,
                #[cfg(feature = "planner")]
                nullable: false,
            });
            total += t.columns.len();
        }
        #[cfg(feature = "explain")]
        if let Some(ps) = plans.as_mut_slice().get_mut(first..)
            && ps.len() == from.len()
        {
            for (i, (s, p)) in from.iter().zip(ps.iter_mut()).enumerate() {
                let (scan, mat) = eqp::source_names(s, arena);
                let base = offsets.as_slice().get(first_off + i).copied().unwrap_or(0);
                p.eqp = crate::query::EqpInfo {
                    scan,
                    mat,
                    base,
                    ..Default::default()
                };
                // A table-valued pragma function or the empty temp
                // schema: rows the planner made, read as a table.
                #[cfg(any(feature = "json", feature = "vtab"))]
                let tvf = p.tvf != 0;
                #[cfg(not(any(feature = "json", feature = "vtab")))]
                let tvf = false;
                if s.derived.is_none() && p.derived.is_some() && !tvf && p.rec == 0 {
                    p.eqp.mat = copy_vec(b"\0");
                }
                // A VALUES co-routine the pin's flattener brought up
                // (v0.17, `planner`): no CO-ROUTINE line; its loop
                // reads `N-ROW VALUES CLAUSE`.
                #[cfg(feature = "planner")]
                if p.vclause {
                    let n = p.derived.as_deref().map_or(0, |d| d.values.len());
                    p.eqp.scan = eqp::values_clause(n);
                    p.eqp.mat = copy_vec(b"\0");
                }
            }
        }
        Ok(())
    }

    /// Resolve each joined source's ON clause (v0.16) and fold
    /// it — or the USING / NATURAL equalities `plan_using`
    /// built — into the source's executor `on`. An ON term that
    /// references a source joined LATER follows the pin: on an
    /// outer join (LEFT / RIGHT / FULL), or anywhere once the
    /// FROM clause has a RIGHT / FULL join, it is an error;
    /// otherwise (an inner join's ON) it is hoisted into WHERE —
    /// the returned conjunction — exactly as SQLite moves it,
    /// which for an inner join changes no result.
    #[cfg(feature = "query")]
    #[allow(clippy::too_many_arguments)]
    fn plan_on(
        &self,
        from: &[crate::sql::FromSource],
        arena: &Arena,
        cur: &crate::query::ScopeGroup,
        enclosing: &[crate::query::ScopeGroup],
        plans: &mut [SourcePlan],
        using: AVec<Option<RExpr>>,
        planner: crate::query::SubPlanner<'_, S::Error>,
    ) -> Result<Option<RExpr>, S::Error> {
        use crate::query::{RefRange, expr_refs_range, has_agg, resolve_scoped};
        let any_right = from.iter().any(|s| s.kind.pads_left());
        let n = cur.sources.len();
        let end = cur.offsets.as_slice().last().copied().unwrap_or(0)
            + cur.sources.as_slice().last().map_or(0, |s| s.columns.len());
        let mut hoisted = None;
        let mut using = using.as_slice().iter();
        for (i, (s, plan)) in from.iter().zip(plans.iter_mut()).enumerate() {
            // A JSON table-valued function's arguments (v0.16).
            #[cfg(any(feature = "json", feature = "vtab"))]
            if plan.tvf != 0 {
                self.plan_tvf_args(s, i, arena, cur, enclosing, plan, &mut *planner)?;
            }
            let mut cond = using.next().cloned().flatten();
            if let Some(on) = &s.on {
                // (The pin's ON nodes keep their join where others keep
                // their offset, so only a subquery's error is placed.)
                #[cfg(feature = "error_text")]
                let r = {
                    let mut inner = false;
                    let mut sub = |s: &SelectStmt, c: &_, e: &[_]| {
                        let p = planner(s, c, e);
                        inner = p.is_err();
                        p
                    };
                    let r = resolve_scoped::<S::Error>(on, arena, cur, enclosing, &mut sub);
                    if r.is_err() && !inner {
                        self.env.notes.unplace();
                    }
                    r?
                };
                #[cfg(not(feature = "error_text"))]
                let r = resolve_scoped::<S::Error>(on, arena, cur, enclosing, &mut *planner)?;
                if self.coded() && has_agg(&r) {
                    let e = crate::query::agg_misuse(arena, on, &[], false);
                    #[cfg(feature = "error_text")]
                    self.env.notes.unplace();
                    return Err(e);
                }
                let later = RefRange {
                    w: (
                        cur.offsets.as_slice().get(i + 1).copied().unwrap_or(end),
                        end,
                    ),
                    s: (cur.first_src + i + 1, cur.first_src + n),
                };
                if expr_refs_range(&r, &later) {
                    if any_right || s.kind.pads_left() || s.kind.pads_right() {
                        return Err(Error::Schema {
                            kind: SchemaKind::OnReferencesLaterSource,
                        });
                    }
                    hoisted = Some(and_expr(hoisted, r));
                } else {
                    cond = Some(and_expr(cond, r));
                }
            }
            plan.on = cond;
        }
        Ok(hoisted)
    }

    /// Plan a LIMIT / OFFSET expression (v0.16): resolved
    /// against an empty scope with no enclosing scopes — the
    /// pin resolves LIMIT with an empty name context, so a
    /// column reference (even an outer one) is "no such
    /// column" and any subquery in it is uncorrelated — and
    /// aggregate-free ("misuse of aggregate").
    #[cfg(feature = "query")]
    fn plan_limit(&self, e: Option<&Expr>, arena: &Arena) -> Result<Option<RExpr>, S::Error> {
        let Some(e) = e else {
            return Ok(None);
        };
        let empty = crate::query::ScopeGroup::new(AVec::new(), AVec::new(), 0);
        let mut planner = self.sub_planner(arena);
        let r = crate::query::resolve_scoped::<S::Error>(e, arena, &empty, &[], &mut planner)?;
        if self.coded() && crate::query::has_agg(&r) {
            return Err(crate::query::agg_misuse(arena, e, &[], false));
        }
        Ok(Some(r))
    }

    /// Whether the statement being planned will be coded: one ALTER
    /// TABLE only reads the names of may hold a misused aggregate (the
    /// pin's resolver, `IN_RENAME_OBJECT`).
    #[cfg(feature = "query")]
    #[inline]
    fn coded(&self) -> bool {
        #[cfg(feature = "sql")]
        return !self.uncoded.get();
        #[cfg(not(feature = "sql"))]
        true
    }

    /// The v0.3 planner seam for `WHERE <col> = <literal>` on a
    /// non-rowid column: pick an index whose first key column is
    /// `col` (preferring a UNIQUE one), convert the literal with
    /// the column's affinity, and lower to `Access::Index`.
    /// Returns None when no usable index exists.
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    fn plan_index_access(
        &self,
        t: &crate::schema::TableDef,
        tname: &[u8],
        col: usize,
        arena: &Arena,
        lit: Literal,
    ) -> Option<Access> {
        if matches!(lit, Literal::Null) {
            return Some(Access::Empty);
        }
        let mut chosen: Option<(u32, bool, AVec<crate::record::KeyOrder>)> = None;
        let col_coll = t.columns.as_slice().get(col).map(|c| c.coll);
        for ix in self.catalog.indexes_for(&self.catalog_arena, tname) {
            if !ix.plain() {
                continue;
            }
            let Some(first) = ix.columns.as_slice().first() else {
                continue;
            };
            // v0.16: `col = lit` compares by the column's
            // collation; only an index keyed by that same
            // collation can answer it.
            if first.col != Some(col) || Some(first.coll) != col_coll {
                continue;
            }
            let mut desc = AVec::new();
            for c in ix.columns.iter() {
                desc.push(crate::record::KeyOrder {
                    desc: c.desc,
                    coll: c.coll,
                });
            }
            match &chosen {
                None => chosen = Some((ix.root, ix.unique, desc)),
                Some((_, unique, _)) if ix.unique && !unique => {
                    chosen = Some((ix.root, ix.unique, desc));
                }
                _ => {}
            }
        }
        let (root, _, desc) = chosen?;
        let probe = apply_affinity(
            literal_owned(arena, Some(lit)),
            t.columns.as_slice()[col].affinity,
        );
        if matches!(probe, OwnedValue::Null) {
            return Some(Access::Empty);
        }
        Some(Access::Index { root, desc, probe })
    }

    /// What `name` is of table `t`.
    #[cfg(feature = "sql")]
    fn target_of(&self, t: &crate::schema::TableDef, name: &[u8]) -> Option<Target> {
        for (i, c) in t.columns.iter().enumerate() {
            if eq_ci(handle_bytes(&self.catalog_arena, c.name), name) {
                return Some(Target::Col(i));
            }
        }
        (t.has_rowid() && crate::query::is_rowid_name(name)).then_some(Target::Rowid)
    }

    /// `resolve_target` for `plan_legacy_select`, whose errors only
    /// send the statement to the general planner (`sql`).
    fn legacy_target(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        name: &[u8],
    ) -> Result<Target, S::Error> {
        #[cfg(feature = "sql")]
        {
            let _ = arena;
            self.target_of(t, name).ok_or(Error::Unsupported)
        }
        #[cfg(not(feature = "sql"))]
        self.resolve_target(arena, t, name, true)
    }

    fn resolve_target(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        name: &[u8],
        placed: bool,
    ) -> Result<Target, S::Error> {
        #[cfg(feature = "sql")]
        if let Some(x) = self.target_of(t, name) {
            return Ok(x);
        }
        #[cfg(not(feature = "sql"))]
        for (i, c) in t.columns.iter().enumerate() {
            if eq_ci(handle_bytes(&self.catalog_arena, c.name), name) {
                return Ok(Target::Col(i));
            }
        }
        #[cfg(not(feature = "sql"))]
        if t.has_rowid()
            && (eq_ci(name, b"rowid") || eq_ci(name, b"oid") || eq_ci(name, b"_rowid_"))
        {
            return Ok(Target::Rowid);
        }
        // (The pin places a column it resolves as an expression, not
        // an UPDATE target or an INSERT column list: `placed`.)
        #[cfg(feature = "sql")]
        if placed {
            return Err(crate::error::named_err!(
                @at name;
                arena,
                UnknownColumn,
                b"no such column: ",
                name
            ));
        }
        #[cfg(not(feature = "sql"))]
        let _ = placed;
        Err(crate::error::named_err!(
            arena,
            UnknownColumn,
            b"no such column: ",
            name
        ))
    }

    /// One row inserted into the table rooted at `root` (v0.16):
    /// it counts as a change, and sets `last_insert_rowid()` unless
    /// the table is WITHOUT ROWID (the pin leaves it alone then).
    #[cfg(feature = "sql")]
    fn note_insert(&self, root: u32, rowid: i64) {
        #[cfg(feature = "without_rowid")]
        if self.pager.wr.table_of(root).is_some() {
            self.env.note_change();
            return;
        }
        let _ = root;
        self.env.note_insert(rowid);
    }

    /// Drive a transaction left mid-commit by a dropped future to
    /// completion (SPEC §5.1.1's `resume_txn`). Returns whether a
    /// transaction was in flight.
    pub async fn resume_txn(&mut self) -> Result<bool, S::Error> {
        if !self.pager.in_txn() {
            return Ok(false);
        }
        self.pager.drive_commit().await?;
        // The resumed transaction is committed, which closes any
        // explicit bracket that contained it (v0.2).
        self.explicit_txn = false;
        #[cfg(feature = "locking")]
        crate::pager::share::boxed(self.settle()).await;
        Ok(true)
    }

    /// Close the connection (v0.16): an open transaction is rolled
    /// back and — in WAL mode (`wal`) — the log is checkpointed and
    /// the `-wal` file (and a stale `-shm`) deleted, as the pin's
    /// close does. A connection dropped without `close` leaves its
    /// log for the next open to read (as after a crash); nothing
    /// committed is lost either way. On an error the database stays
    /// as it was (the log kept).
    pub async fn close(mut self) -> Result<(), S::Error> {
        // The attached databases close first, each as its own
        // (v0.16, `attach`).
        #[cfg(feature = "attach")]
        self.close_attached().await;
        #[cfg(feature = "wal")]
        let r = self.pager.close_wal().await;
        #[cfg(not(feature = "wal"))]
        let r = self.pager.rollback().await;
        // A journal kept under EXCLUSIVE locking goes (v0.17,
        // `journal_modes`), as the pin's close releases the lock.
        #[cfg(feature = "journal_modes")]
        if r.is_ok() {
            self.pager.drop_kept_journal().await;
        }
        r
    }

    /// Roll back the connection's open transaction, if any.
    pub async fn rollback(&mut self) -> Result<(), S::Error> {
        #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
        let ck0 = self.pager.schema_cookie();
        self.pager.rollback().await?;
        #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
        if self.pager.schema_cookie() != ck0 {
            self.fts5_schema_reset();
        }
        self.explicit_txn = false;
        #[cfg(feature = "locking")]
        crate::pager::share::boxed(self.settle()).await;
        Ok(())
    }

    /// The rowid of the most recent row an INSERT (or REPLACE, or
    /// an upsert's insert branch) put into a table on this
    /// connection, 0 before any (v0.16, `sql`; the pin's
    /// `sqlite3_last_insert_rowid`, also read by the SQL function
    /// `last_insert_rowid()`). An upsert's DO UPDATE, UPDATE and
    /// CREATE TABLE ... AS SELECT leave it alone; a failed
    /// statement keeps the rowids it inserted before failing.
    #[cfg(feature = "sql")]
    pub fn last_insert_rowid(&self) -> i64 {
        self.env.last_rowid.get()
    }

    /// Set what `last_insert_rowid()` returns until the next insert
    /// (v0.17, #67, `sql`; the pin's `sqlite3_set_last_insert_rowid`).
    #[cfg(feature = "sql")]
    pub fn set_last_insert_rowid(&self, rowid: i64) {
        self.env.last_rowid.set(rowid);
    }

    /// The rows the most recent successful INSERT, UPDATE or DELETE
    /// changed (v0.16, `sql`; the pin's `sqlite3_changes64`, also
    /// `changes()`): inserted rows (REPLACE's deletions not
    /// counted), rows updated (once per row, also by an upsert's
    /// DO UPDATE) and rows deleted. A failed write sets it to 0;
    /// other statements (SELECT, DDL, CREATE TABLE ... AS SELECT,
    /// transaction control) leave it alone.
    #[cfg(feature = "sql")]
    pub fn changes(&self) -> i64 {
        self.env.changes.get()
    }

    /// The sum of `changes()` over every successful INSERT, UPDATE
    /// and DELETE since the connection opened (v0.16, `sql`; the
    /// pin's `sqlite3_total_changes64`, also `total_changes()`) —
    /// a write later rolled back still counts.
    #[cfg(feature = "sql")]
    pub fn total_changes(&self) -> i64 {
        self.env.total_changes.get()
    }

    /// Whether a write transaction is currently open on this
    /// connection (including one left behind by a dropped future).
    pub fn in_transaction(&self) -> bool {
        self.pager.in_txn()
    }

    /// Whether an explicit `BEGIN` transaction is open (v0.2).
    /// Distinct from `in_transaction`, which reports the pager's
    /// write transaction — that one opens lazily at first write.
    pub fn in_explicit_transaction(&self) -> bool {
        self.explicit_txn
    }

    /// Catalog entries for tools (the CLI's `.tables` / `.schema`
    /// / `.dump`): table name + stored CREATE SQL, in schema
    /// (creation) order.
    pub fn tables(&self) -> AVec<TableMeta<'_>> {
        let mut out = AVec::new();
        for t in self.catalog.tables.iter() {
            let mut columns = AVec::new();
            let mut generated = AVec::new();
            for c in t.columns.iter() {
                columns.push(handle_bytes(&self.catalog_arena, c.name));
                #[cfg(feature = "query")]
                generated.push(c.gen_expr.is_some());
                #[cfg(not(feature = "query"))]
                generated.push(false);
            }
            out.push(TableMeta {
                name: handle_bytes(&self.catalog_arena, t.name),
                sql: handle_bytes(&self.catalog_arena, t.sql),
                columns,
                generated,
            });
        }
        out
    }

    /// Index catalog entries for tools (v0.3): every index in
    /// schema order; `sql` is None for implicit (constraint-owned)
    /// indexes, which have no CREATE INDEX text.
    pub fn indexes(&self) -> AVec<IndexMeta<'_>> {
        let mut out = AVec::new();
        for i in self.catalog.indexes.iter() {
            out.push(IndexMeta {
                name: handle_bytes(&self.catalog_arena, i.name),
                table: handle_bytes(&self.catalog_arena, i.table),
                sql: i.sql.map(|h| handle_bytes(&self.catalog_arena, h)),
                unique: i.unique,
            });
        }
        out
    }

    /// View catalog entries for tools (v0.4): name, stored SQL,
    /// and derived column names, in schema order.
    pub fn views(&self) -> AVec<ViewMeta<'_>> {
        let mut out = AVec::new();
        for v in self.catalog.views.iter() {
            let mut cols = AVec::new();
            for c in v.columns.iter() {
                cols.push(handle_bytes(&self.catalog_arena, *c));
            }
            out.push(ViewMeta {
                name: handle_bytes(&self.catalog_arena, v.name),
                sql: handle_bytes(&self.catalog_arena, v.sql),
                columns: cols,
            });
        }
        out
    }

    /// The connection's TEMP database (v0.16, `sql`), once a
    /// statement has used it: a private in-memory connection whose
    /// `tables()` / `indexes()` / `views()` are the temp schema's
    /// (tools print them as `temp.name`). `None` before first use.
    #[cfg(feature = "sql")]
    pub fn temp_db(&self) -> Option<&Connection<crate::storage::MemStorage>> {
        self.temp.as_deref()
    }

    /// Mutable pager access for tools/tests driving the layers
    /// below the session API (cursor-level scans, §4.1 gates).
    pub fn pager_mut(&mut self) -> &mut Pager<S> {
        &mut self.pager
    }

    /// The underlying storage (for tests/tools that snapshot bytes).
    pub fn storage(&self) -> &S {
        self.pager.storage()
    }

    /// Cumulative subquery-plan executions on this connection
    /// (v0.13; see the `sub_execs` field). Tests assert the
    /// hoisting win with it: an uncorrelated subquery node's
    /// executions per statement drop from O(outer rows) to 1.
    #[cfg(feature = "sql")]
    pub fn subquery_executions(&self) -> usize {
        self.sub_execs
    }

    /// Arena high-water marks + pool bytes (SPEC §7.5.3 stats).
    pub fn arena_stats(&self) -> ArenaStats {
        ArenaStats {
            catalog_high_water: self.catalog_arena.high_water(),
            txn_high_water: self.pager.txn_arena.high_water(),
            pool_bytes: self.pager.pool_bytes(),
            page_count: self.pager.page_count(),
        }
    }
}

/// One catalog row for tools: a table's name and its stored
/// `CREATE TABLE` text (SPEC §5.5 stores the statement as issued).
#[derive(Debug, Clone)]
pub struct TableMeta<'a> {
    pub name: &'a [u8],
    pub sql: &'a [u8],
    /// Column names, in table order (v0.16).
    pub columns: AVec<&'a [u8]>,
    /// Per column, whether it is a generated column (v0.16): a
    /// dump replays only the others, as the pin's shell does
    /// (`INSERT INTO t VALUES (...)` takes non-generated values).
    pub generated: AVec<bool>,
}

/// One view catalog row for tools (v0.4).
#[derive(Debug, Clone)]
pub struct ViewMeta<'a> {
    pub name: &'a [u8],
    pub sql: &'a [u8],
    pub columns: AVec<&'a [u8]>,
}

/// One index catalog row for tools (v0.3).
#[derive(Debug, Clone, Copy)]
pub struct IndexMeta<'a> {
    pub name: &'a [u8],
    pub table: &'a [u8],
    pub sql: Option<&'a [u8]>,
    pub unique: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ArenaStats {
    pub catalog_high_water: usize,
    pub txn_high_water: usize,
    pub pool_bytes: usize,
    pub page_count: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Fresh,
    Running,
    Done,
}

/// A statement's parameters and re-execution state (v0.16,
/// `params`).
#[cfg(feature = "params")]
struct Binds {
    /// The numbering the lexer assigned (count, names).
    table: crate::sql::lexer::ParamTable,
    /// The bound values, one per index (`table.count` of them);
    /// NULL until bound.
    values: AVec<OwnedValue>,
    /// The statement as parsed, its parameters unbound; `None`
    /// when it has none (then `Statement::ast` is the source).
    src: Option<Ast>,
    /// The statement arena's mark before planning: re-planning
    /// rewinds here, so a re-executed statement does not grow
    /// its arena.
    plan_ckpt: usize,
    /// The plan must be made again before the next execution:
    /// the bindings changed, or the statement was reset (a plan
    /// holds execution-time state — the schema it resolved, the
    /// clock read of an expression DEFAULT — so every execution
    /// after the first plans afresh, from the parsed tree).
    stale: bool,
    /// `step` has run since prepare / the last `reset`.
    started: bool,
}

/// Whether a planning error of the all-NULL bindings is a value
/// error that another binding could avoid (v0.16, `params`): a
/// constraint, type or range failure of a constant row or operand
/// — errors the pin reports only when it runs the statement.
/// Only these are deferred to `step` (see
/// `Connection::prepare_params`); every other error (grammar, name
/// resolution, an existing table, storage, corruption) is what the
/// pin's `sqlite3_prepare` reports, so prepare reports it.
#[cfg(feature = "params")]
fn binding_dependent<E>(e: &Error<E>) -> bool {
    // The percentile family's runtime checks read the bound
    // values too (v0.16, `sql`).
    #[cfg(feature = "sql")]
    if matches!(
        e,
        Error::Schema {
            kind: SchemaKind::PercentileFraction
                | SchemaKind::PercentileFractionVaries
                | SchemaKind::PercentileNotNumeric
                | SchemaKind::PercentileInfinite
        }
    ) {
        return true;
    }
    matches!(
        e,
        Error::Schema {
            kind: SchemaKind::DuplicateRowid
                | SchemaKind::DatatypeMismatch
                | SchemaKind::MissingRowidValue
                | SchemaKind::UniqueViolation
                | SchemaKind::NotNullViolation
                | SchemaKind::IntegerOverflow
                | SchemaKind::CheckViolation
                | SchemaKind::StrictTypeViolation
                | SchemaKind::EscapeNotSingleChar
                | SchemaKind::PatternTooComplex
        }
    )
}

/// The name `h` as the statement `sql` spells it (v0.17, #54; the
/// pin's `%T`): with its quotes when the text has them around it.
#[cfg(feature = "sql")]
pub(crate) fn as_written(
    arena: &Arena,
    sql: crate::arena::ABytes,
    h: crate::arena::ABytes,
) -> &[u8] {
    let (p, n) = (h.pos as usize, h.len as usize);
    let (s0, s1) = (sql.pos as usize, sql.pos as usize + sql.len as usize);
    if p > s0
        && p + n < s1
        && let Some(w) = arena.slice_at(p - 1, n + 2)
        && let (Some(&a), Some(&b)) = (w.first(), w.last())
        && matches!(
            (a, b),
            (b'"', b'"') | (b'`', b'`') | (b'[', b']') | (b'\'', b'\'')
        )
    {
        return w;
    }
    handle_bytes(arena, h)
}

/// The `*` of result column `it`, in the statement's text.
#[cfg(feature = "error_text")]
fn star_text<'a>(arena: &'a Arena, it: &SelectItem) -> Option<&'a [u8]> {
    match it {
        SelectItem::Star(s) => s.at.map(|h| handle_bytes(arena, h)),
        SelectItem::TableStar(q) => arena.star_after(*q),
        _ => None,
    }
}

/// The pin's `no such table: [db.]name` for FROM source `s` (v0.17,
/// #54): the qualifier as written, or the one the router cut.
#[cfg(feature = "sql")]
pub(crate) fn no_such_source<E>(arena: &Arena, s: &crate::sql::FromSource) -> Error<E> {
    let name = handle_bytes(arena, s.table);
    #[cfg(feature = "attach")]
    if let Some(db) = s.schema {
        return crate::error::named(
            arena,
            SchemaKind::UnknownTable,
            &[b"no such table: ", handle_bytes(arena, db), b".", name],
        );
    }
    let db: &[u8] = if s.in_temp {
        b"temp."
    } else if s.qualified {
        b"main."
    } else {
        b""
    };
    crate::error::named(
        arena,
        SchemaKind::UnknownTable,
        &[b"no such table: ", db, name],
    )
}

pub struct Statement<'c, S: Storage> {
    /// The statement's claim on the connection's clock cache
    /// (v0.16, `datetime`; `query::Env::claim_clock`).
    #[cfg(feature = "datetime")]
    clock_id: u64,
    #[cfg(feature = "params")]
    binds: Binds,
    conn: &'c mut Connection<S>,
    arena: crate::arena::HomedArena,
    sql_text: crate::arena::ABytes,
    ast: Ast,
    plan: Plan,
    /// The read transactions this execution holds open (`locking`;
    /// `session::share`).
    #[cfg(feature = "locking")]
    guards: AVec<crate::lock::ReadUse>,
    /// The result columns' names and declared types (v0.17, `sql`;
    /// `session::colnames`), worked out on the first call that asks.
    #[cfg(feature = "sql")]
    col_meta: core::cell::OnceCell<colnames::ColMeta>,
    phase: Phase,
    cursor: Option<ScanCursor>,
    row_buf: AVec<u8>,
    current: AVec<OwnedValue>,
    current_rowid: Option<i64>,
    row_ckpt: usize,
    /// Secondary-index scan state (v0.3): the rowids an
    /// `Access::Index` lookup produced, consumed one per step.
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    index_rowids: AVec<i64>,
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    index_pos: usize,
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    index_loaded: bool,
    /// v0.4 query results, materialised on first step.
    #[cfg(feature = "query")]
    query_rows: AVec<AVec<OwnedValue>>,
    #[cfg(feature = "query")]
    query_rowids: AVec<Option<i64>>,
    #[cfg(feature = "query")]
    query_pos: usize,
    #[cfg(feature = "query")]
    query_loaded: bool,
    /// The query streaming its rows (v0.17, `sql`; `session::stream`),
    /// while it has more.
    #[cfg(feature = "sql")]
    stream: Option<Box<stream::Stream>>,
    /// The error a materialised query met after the rows in
    /// `query_rows` (v0.17, #58: a compound merge's failing pull),
    /// returned once they are served.
    #[cfg(feature = "sql")]
    query_err: Option<Error<S::Error>>,
    /// Hoisted uncorrelated-subquery results for this
    /// statement's execution (v0.13): `(plan node id, value)`
    /// pairs, populated on first use and cleared when a fresh
    /// execution begins (see `Statement::step`). The pinned
    /// oracle fixes an uncorrelated subquery's value for the
    /// whole statement, so one entry serves every outer row —
    /// including a statement that writes the subquery's own
    /// table, whose pre-statement snapshot the first use
    /// captures.
    #[cfg(feature = "sql")]
    hoist: AVec<((usize, usize), crate::query::SubValue)>,
    /// Where the next subquery run's rows go (v0.17;
    /// `exec_subplan_inner` takes it): `DEST_MEM`, registers the pin
    /// preallocates (a scalar subquery's `SRT_Mem`, an INSERT's row:
    /// `iSdst` set), so its sorter loads every row first (no
    /// `TopN`); `DEST_EXISTS`, an EXISTS (`SRT_Exists`), which
    /// computes no result column of any core (only the aggregates
    /// step and finish); 0, anywhere else.
    #[cfg(feature = "sql")]
    dest: u8,
    /// The uncorrelated subqueries of a RETURNING list that do not
    /// read the written table, cached for the statement (v0.16
    /// review fix; see `eval_returning`).
    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
    ret_hoist: AVec<((usize, usize), crate::query::SubValue)>,
    /// v0.7 RETURNING results of a write statement, materialised
    /// by the write's execution on first step and then served
    /// one row per step, like a query's.
    #[cfg(feature = "sql")]
    ret_rows: AVec<AVec<OwnedValue>>,
    #[cfg(feature = "sql")]
    ret_rowids: AVec<Option<i64>>,
    /// The values of the row being written that have the JSON subtype,
    /// for its RETURNING clause and triggers.
    #[cfg(feature = "sql")]
    subs: crate::query::Subs,
    #[cfg(feature = "sql")]
    ret_pos: usize,
    #[cfg(feature = "sql")]
    ret_loaded: bool,
    /// `PRAGMA count_changes` (leaf `pragma_settings`): how far the
    /// pin's count of this write is from `changes()`, and whether its
    /// row has been returned.
    #[cfg(feature = "pragma_settings")]
    count: (i64, bool),
    /// An error to report after the rows already produced (v0.16,
    /// `sql`: an integrity check that met a corrupt page).
    #[cfg(feature = "sql")]
    deferred: Option<Error<S::Error>>,
    /// The rows recursive CTEs' queues gave up, innermost last
    /// (v0.16, `sql`): a recursive reference (`SubSource::rec`)
    /// reads the last entry with its id.
    #[cfg(feature = "sql")]
    rec_rows: AVec<(u32, AVec<OwnedValue>)>,
    /// Shared materializations of this execution (v0.16 review
    /// fix, `sql`; `SubPlan::mat`): (id, rows, complete). A
    /// recursive CTE's entry may hold only the prefix a bounded
    /// reader took (`complete` false).
    #[cfg(feature = "sql")]
    mats: AVec<(u32, AVec<AVec<OwnedValue>>, bool)>,
    /// The savepoint level of the statement savepoint this write
    /// runs under inside a transaction (v0.16, `sql`; see
    /// `abort_write`), while it is open.
    #[cfg(feature = "sql")]
    stmt_sp: Option<usize>,
    /// An upsert's DO UPDATE failed (v0.16, `sql`): its conflicts
    /// resolve by ABORT whatever the statement's OR clause says, as
    /// on the pin, so OR ROLLBACK does not end the transaction.
    #[cfg(feature = "sql")]
    upsert_failed: bool,
    /// This failed statement's changes were kept (OR FAIL): the fts5
    /// tables keep their pending terms too (v0.17 review fix).
    #[cfg(feature = "fts5")]
    fts_kept: bool,
    /// The resolved action of the constraint whose violation failed
    /// this write (v0.16, `sql`): a constraint-level `ON CONFLICT
    /// FAIL / ROLLBACK` decides what the failure undoes, so the
    /// statement's own action is not enough. `None`: the statement
    /// action applies (a CHECK, or no constraint failed).
    #[cfg(feature = "sql")]
    fail_act: core::cell::Cell<Option<ConflictAction>>,
    /// Which AFTER triggers the next `fire` runs (v0.17,
    /// `Statement::fire_ahead`): the TEMP database's, the others, or
    /// (`None`) all.
    #[cfg(feature = "temp_triggers")]
    ahead: core::cell::Cell<Option<bool>>,
    /// The running INSERT's AUTOINCREMENT state (v0.16, `sql`).
    #[cfg(feature = "sql")]
    autoinc: Option<Autoinc>,
    /// The rowids the rows of a table copied from another database keep,
    /// last first (v0.17; `session::xfer`).
    #[cfg(feature = "sql")]
    kept: AVec<i64>,
    /// The triggers this write may fire (v0.16, `triggers`), loaded
    /// when its execution starts; `None` when it fires none.
    #[cfg(feature = "triggers")]
    trig: Option<alloc::rc::Rc<trigger::Target>>,
    /// The foreign keys this write checks and acts on (v0.16,
    /// `foreign_keys`), loaded when its execution starts; `None`
    /// when `PRAGMA foreign_keys` is off or the table takes part in
    /// none.
    #[cfg(feature = "foreign_keys")]
    fk: Option<alloc::rc::Rc<fkey::FkTarget>>,
    /// An UPDATE OR REPLACE's keys for the rows its conflicts delete
    /// (all of the table's, as a DELETE's).
    #[cfg(feature = "foreign_keys")]
    fk_del: Option<alloc::rc::Rc<fkey::FkTarget>>,
    /// The keys whose new rows this write does not look up (the
    /// pin's `isSetNullAction`; see `fkey::Sim`), loaded with `fk`.
    #[cfg(feature = "foreign_keys")]
    fk_skip: fkey::Skip,
    /// The SELECT's program and its execution state (ADR 0005
    /// Stage 2, hidden `vm` feature): compiled at the first step of
    /// an execution (`vm_step`); `None` until then and for every
    /// other statement.
    #[cfg(feature = "vm")]
    vm: Option<Box<crate::vm::exec::Vm>>,
}

/// One INSERT's view of an AUTOINCREMENT table's `sqlite_sequence`
/// row (v0.16, `sql`), as the pin keeps it: read when the statement
/// starts (the first row whose `name` is the table's name, byte for
/// byte; `seq` converted as CAST AS INTEGER, NULL or no row reading
/// 0), raised by every rowid the statement inserts or generates,
/// and written back when it completes — only when there was no row
/// or the counter grew past what was read. A statement that fails
/// part way (OR FAIL keeps its earlier rows) writes nothing.
#[cfg(feature = "sql")]
struct Autoinc {
    name: AVec<u8>,
    seq_root: u32,
    seq_rowid: Option<i64>,
    counter: i64,
    orig: Option<i64>,
}

/// The whole text a handle lies in (`as_written` for a planner, which
/// has no statement text of its own).
#[cfg(feature = "sql")]
const WHOLE: crate::arena::ABytes = crate::arena::ABytes {
    pos: 0,
    len: u32::MAX,
};

/// The constraint error of a write that conflicts on its rowid
/// (`$ipk`) or on the UNIQUE index rooted at `$ix`, naming its columns
/// under `error_text` (`errname`).
#[cfg(feature = "sql")]
macro_rules! conflict_failed {
    ($self:ident, $ipk:expr, $root:expr, $ix:expr) => {{
        #[cfg(feature = "error_text")]
        let e = if $ipk {
            $self.conn.rowid_failed(&$self.arena, $root)
        } else {
            $self
                .conn
                .unique_failed(&$self.arena, $ix, SchemaKind::UniqueViolation)
        };
        #[cfg(not(feature = "error_text"))]
        let e = Error::Schema {
            kind: if $ipk {
                SchemaKind::DuplicateRowid
            } else {
                SchemaKind::UniqueViolation
            },
        };
        e
    }};
}

/// What `ast` does to its table (`dropped`, `indexed`, ...), and the
/// table's name.
#[cfg(any(feature = "indexes", feature = "query"))]
fn target_verb(ast: &Ast) -> (&'static str, Option<crate::arena::ABytes>) {
    match ast {
        #[cfg(feature = "indexes")]
        Ast::CreateIndex { table, .. } => ("indexed", Some(*table)),
        Ast::AlterAddColumn { table, .. } => ("altered", Some(*table)),
        Ast::DropTable { name, .. } => ("dropped", Some(*name)),
        _ => ("modified", None),
    }
}

/// "unknown database q", placed at `q` in the statement.
#[cfg(feature = "sql")]
#[inline(always)]
fn unknown_db<E>(arena: &Arena, q: &[u8]) -> Error<E> {
    says!(@at q; arena, UnknownDatabase, "unknown database {}", Nm(q))
}

/// `insert_width`'s error: without `error_text`, its arguments cost
/// nothing.
macro_rules! width_err {
    ($($a:expr),+ $(,)?) => {{
        #[cfg(feature = "error_text")]
        let e = insert_width($($a),+);
        #[cfg(not(feature = "error_text"))]
        let e = {
            if false {
                let _ = ($($a),+);
            }
            Error::Schema {
                kind: SchemaKind::ColumnCountMismatch,
            }
        };
        e
    }};
}
use width_err;

/// A row of `got` values for the `want` columns an INSERT into `table`
/// writes: `named` when it lists them. `rows` are its VALUES rows (the
/// pin's parser compares their widths first).
#[cfg(feature = "error_text")]
fn insert_width<E>(
    arena: &Arena,
    named: bool,
    table: Qn<'_>,
    want: usize,
    got: usize,
    rows: &[AVec<Expr>],
) -> Error<E> {
    let first = rows.first().map_or(got, |r| r.len());
    if rows.iter().any(|r| r.len() != first) {
        return says!(
            arena,
            ColumnCountMismatch,
            "all VALUES must have the same number of terms"
        );
    }
    if named {
        return says!(
            arena,
            ColumnCountMismatch,
            "{got} values for {want} columns"
        );
    }
    says!(
        arena,
        ColumnCountMismatch,
        "table {table} has {want} columns but {got} values were supplied"
    )
}

/// Column `c` of virtual table `t`, which write `ast` names, is none of
/// it.
#[cfg(any(feature = "rtree", feature = "fts5"))]
#[inline(always)]
fn no_such_col<E>(arena: &Arena, ast: &Ast, t: &[u8], c: &[u8]) -> Error<E> {
    if cfg!(feature = "error_text") && matches!(ast, Ast::Insert { .. }) {
        says!(
            arena,
            UnknownColumn,
            "table {} has no column named {}",
            Nm(t),
            Nm(c)
        )
    } else {
        says!(arena, UnknownColumn, "no such column: {}", Nm(c))
    }
}

/// A compound's core, joined by `op`, of another width than the first.
#[cfg(feature = "sql")]
#[inline(always)]
fn compound_width<E>(arena: &Arena, op: crate::sql::CompoundOp, values: bool) -> Error<E> {
    use crate::sql::CompoundOp;
    if cfg!(feature = "error_text") && values {
        return says!(
            arena,
            ColumnCountMismatch,
            "all VALUES must have the same number of terms"
        );
    }
    says!(
        arena,
        ColumnCountMismatch,
        "SELECTs to the left and right of {} do not have the same number of result columns",
        match op {
            CompoundOp::Union => "UNION",
            CompoundOp::UnionAll => "UNION ALL",
            CompoundOp::Intersect => "INTERSECT",
            CompoundOp::Except => "EXCEPT",
        }
    )
}

/// Whether term `e` is a number from 1 to 65535.
#[cfg(feature = "error_text")]
fn small_ordinal(mut e: &Expr) -> bool {
    while let Expr::Collate(x, ..) = e {
        e = x;
    }
    matches!(e, Expr::Literal(Literal::Integer(1..=0xffff)))
}

/// The number that is term `k` of `stmt`'s GROUP BY (`group`) or ORDER
/// BY, as written.
#[cfg(feature = "error_text")]
fn ordinal_text<'a>(
    arena: &'a Arena,
    stmt: &SelectStmt,
    (group, k): (bool, usize),
) -> Option<&'a [u8]> {
    let of = |o: &&(bool, usize, crate::arena::ABytes)| o.0 == group && o.1 == k;
    let o = stmt.ordinals.iter().find(of)?;
    Some(handle_bytes(arena, o.2))
}

/// Note `resolve_term`'s `TermOutOfRange` for term `which` (GROUP BY, its
/// index) of `stmt`, over `width` result columns.
#[cfg(feature = "error_text")]
fn nth_term<E>(
    r: &Result<RExpr, E>,
    arena: &Arena,
    which: (bool, usize),
    stmt: &SelectStmt,
    width: usize,
) {
    if let Err(Error::Schema {
        kind: SchemaKind::TermOutOfRange,
    }) = r
    {
        // (Of a number from 1 to 65535 the pin gives no place.)
        let at = ordinal_text(arena, stmt, which).filter(|_| {
            let e = if which.0 {
                stmt.group_by.as_slice().get(which.1)
            } else {
                stmt.order_by.as_slice().get(which.1).map(|o| &o.0)
            };
            !e.is_some_and(small_ordinal)
        });
        arena.say(
            crate::error::Key::Schema(SchemaKind::TermOutOfRange),
            at,
            format_args!(
                "{} {} BY term out of range - should be between 1 and {width}",
                crate::error::Nth(which.1 + 1),
                if which.0 { "GROUP" } else { "ORDER" }
            ),
        );
    }
}

/// `MisusedAggregate` for `stmt`: an aggregate in another's arguments,
/// else one in the ORDER BY of a query that does not aggregate.
#[cfg(feature = "query")]
#[inline(always)]
#[cfg_attr(not(feature = "error_text"), allow(unused_variables))]
fn misused_agg<E>(arena: &Arena, stmt: &SelectStmt) -> Error<E> {
    #[cfg(feature = "error_text")]
    crate::query::note_stmt_misuse(arena, stmt);
    Error::Schema {
        kind: SchemaKind::MisusedAggregate,
    }
}

/// Refuse a new object name the pin reserves (`sqlite_` prefix,
/// ASCII case-insensitive): `SchemaKind::ReservedName`.
fn reserved_name<E>(arena: &Arena, name: &[u8]) -> Result<(), E> {
    match name.get(..7) {
        Some(p) if eq_ci(p, b"sqlite_") => Err(says!(
            arena,
            ReservedName,
            "object name reserved for internal use: {}",
            Nm(name)
        )),
        _ => Ok(()),
    }
}

/// Whether `sp`, a table of another database (`sp.temp`), has an
/// access path to read it through (v0.17, `attach`:
/// `Connection::owner`) rather than being read whole (`scan_temp`).
#[cfg(feature = "sql")]
fn planned_foreign(sp: &SourcePlan) -> bool {
    #[cfg(all(feature = "attach", feature = "expr_index"))]
    return sp.access.is_some();
    #[cfg(not(all(feature = "attach", feature = "expr_index")))]
    {
        let _ = sp;
        false
    }
}

/// A column's default as a stored value: the literal with the
/// column's affinity applied (v0.16 fix). A record shorter than
/// the table (a column added by ALTER TABLE) reads this for the
/// missing field — `ADD COLUMN c INT DEFAULT '5'` reads as the
/// integer 5 on the pin, where hipp used to return the text.
fn read_default(arena: &Arena, c: &crate::schema::Column) -> OwnedValue {
    apply_affinity(literal_owned(arena, c.default), c.affinity)
}

/// Whether a column definition's text declares a REFERENCES
/// clause (v0.16).
#[cfg(feature = "sql")]
fn def_references<E>(text: &[u8], arena: &Arena) -> bool {
    use crate::sql::lexer::Tok;
    let Ok(toks) = crate::sql::lexer::lex::<E>(text, arena) else {
        return false;
    };
    toks.iter().any(
        |t| matches!(t.tok, Tok::Ident(h, false) if eq_ci(handle_bytes(arena, h), b"REFERENCES")),
    )
}

#[cfg(any(feature = "triggers", feature = "foreign_keys"))]
impl<S: Storage> Connection<S> {
    /// Whether a trigger or foreign-key action program (or DROP
    /// TABLE's inline DELETE) is running: its statements commit,
    /// roll back and check nothing themselves.
    pub(super) fn in_program(&self) -> bool {
        #[cfg(feature = "pragma_tables")]
        if self.prag_nest {
            return true;
        }
        #[cfg(feature = "triggers")]
        if self.in_trigger() {
            return true;
        }
        #[cfg(all(feature = "foreign_keys", not(feature = "triggers")))]
        if self.fk.depth > 0 {
            return true;
        }
        #[cfg(feature = "foreign_keys")]
        if self.fk.nest > 0 {
            return true;
        }
        false
    }
}

/// An INSERT plan's column affinities (v0.16, `foreign_keys`).
#[cfg(feature = "foreign_keys")]
fn ins_affs(cols: &[InsCol]) -> AVec<crate::record::Affinity> {
    let mut out = AVec::new();
    for c in cols {
        out.push(c.affinity);
    }
    out
}

/// Whether `e` calls `last_insert_rowid()` (v0.16), whose value
/// moves with every row an INSERT inserts.
#[cfg(feature = "sql")]
fn reads_last_rowid(e: &RExpr) -> bool {
    crate::query::any_scalar(e, &|f| f == crate::query::ScalarFn::LastInsertRowid)
}

fn literal_owned(arena: &Arena, lit: Option<Literal>) -> OwnedValue {
    match lit {
        None | Some(Literal::Null) => OwnedValue::Null,
        Some(Literal::Integer(i)) => OwnedValue::Integer(i),
        #[cfg(feature = "query")]
        Some(Literal::Bool(b)) => OwnedValue::Integer(i64::from(b)),
        Some(Literal::Real(f)) => OwnedValue::Real(f),
        Some(Literal::Text(h)) => OwnedValue::Text(copy_vec(handle_bytes(arena, h))),
        Some(Literal::Blob(h)) => OwnedValue::Blob(copy_vec(handle_bytes(arena, h))),
    }
}

/// A table's per-column collating sequences (v0.16), for its
/// resolution `SourceDesc`.
#[cfg(feature = "query")]
fn table_colls(t: &crate::schema::TableDef) -> AVec<crate::record::Coll> {
    let mut out = AVec::new();
    for c in t.columns.iter() {
        out.push(c.coll);
    }
    out
}

fn copy_vec(b: &[u8]) -> AVec<u8> {
    let mut v = AVec::new();
    for x in b {
        v.push(*x);
    }
    v
}

/// The stored schema text for a CREATE statement: the statement
/// as issued, minus any trailing semicolon/whitespace (SQLite's
/// convention), rebuilt from the bare created name on after the
/// pin's own `CREATE TABLE ` / `CREATE VIEW ` / `CREATE [UNIQUE]
/// INDEX ` prefix (v0.16: a stored `CREATE TABLE main.t(...)` is a
/// schema the pin reports as corrupt, and `IF NOT EXISTS` or the
/// keywords' spelling are not kept by the pin either). `arena`
/// holds the re-lexed tokens. AUTOINCREMENT is refused
/// (`Error::Unsupported`: hipp keeps no `sqlite_sequence`).
fn trimmed_sql_text<E>(raw: &[u8], arena: &Arena) -> Result<AVec<u8>, E> {
    // The pin's end of the stored text where it fixes one (see
    // `schema_text_end`), else the statement minus any trailing
    // semicolon/whitespace.
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b';' || (raw[end - 1] as char).is_whitespace()) {
        end -= 1;
    }
    #[cfg(any(feature = "sql", feature = "indexes"))]
    let end = crate::sql::parser::schema_text_end::<E>(raw, arena).unwrap_or(end);
    let raw = &raw[..end.min(raw.len())];
    Ok(
        match crate::sql::parser::schema_text_start::<E>(raw, arena)? {
            Some((prefix, at)) if at <= raw.len() => {
                let mut v = copy_vec(prefix);
                v.extend_from_slice(&raw[at..]);
                v
            }
            _ => copy_vec(raw),
        },
    )
}

/// Where ALTER TABLE ADD COLUMN splices `, <column>` into a stored
/// CREATE TABLE text: after the last column definition — at the
/// comma that opens the table constraints, or the closing `)` — as
/// the pin's `addColOffset` (v0.16 fix, ungated: hipp appended the
/// column after the table constraints, a text that no longer parses,
/// so ADD COLUMN failed on any table with one).
#[cfg(feature = "query")]
fn add_column_offset<E>(sql: &[u8], arena: &Arena) -> Result<usize, E> {
    use crate::sql::lexer::Tok;
    let toks = crate::sql::lexer::lex::<E>(sql, arena)?;
    let t = toks.as_slice();
    let kw = |i: usize| match t.get(i).map(|x| x.tok) {
        Some(Tok::Ident(h, false)) => {
            let w = handle_bytes(arena, h);
            [
                &b"CONSTRAINT"[..],
                b"PRIMARY",
                b"UNIQUE",
                b"CHECK",
                b"FOREIGN",
            ]
            .iter()
            .any(|k| eq_ci(w, k))
        }
        _ => false,
    };
    let mut depth = 0usize;
    for (i, x) in t.iter().enumerate() {
        match x.tok {
            Tok::LParen => depth += 1,
            Tok::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(x.offset);
                }
            }
            Tok::Comma if depth == 1 && kw(i + 1) => return Ok(x.offset),
            _ => {}
        }
    }
    Err(Error::Unsupported)
}

/// Whether a table is AUTOINCREMENT (v0.16): the catalog's flag
/// with `sql`; without it, whether its stored text carries the
/// clause (`schema_text_start` refuses that text there).
#[cfg(feature = "write")]
#[cfg_attr(feature = "sql", allow(clippy::extra_unused_type_parameters))]
fn table_autoinc<E>(t: &crate::schema::TableDef, cat: &Arena, arena: &Arena) -> bool {
    #[cfg(feature = "sql")]
    let _ = (cat, arena);
    #[cfg(feature = "sql")]
    return t.autoinc;
    #[cfg(not(feature = "sql"))]
    crate::sql::parser::schema_text_start::<E>(handle_bytes(cat, t.sql), arena).is_err()
}

/// Whether a CREATE TABLE is WITHOUT ROWID (v0.16).
#[cfg(feature = "without_rowid")]
fn create_without_rowid(ast: &Ast) -> bool {
    matches!(
        ast,
        Ast::CreateTable {
            without_rowid: true,
            ..
        }
    )
}

/// Whether a parsed CREATE TABLE has a rowid alias (v0.16, `sql`):
/// exactly one PRIMARY KEY column, declared exactly INTEGER and not
/// written `INTEGER PRIMARY KEY DESC` — the rule `schema.rs` applies
/// when it loads the table. AUTOINCREMENT needs one.
#[cfg(feature = "sql")]
fn create_has_rowid_alias(ast: &Ast, arena: &Arena) -> bool {
    let Ast::CreateTable {
        columns,
        pk_columns,
        ..
    } = ast
    else {
        return false;
    };
    pk_columns.len() == 1
        && columns.iter().any(|c| {
            eq_ci(
                handle_bytes(arena, c.name),
                handle_bytes(arena, pk_columns.as_slice()[0]),
            ) && !c.pk_desc
                && eq_ci(
                    crate::record::decl_token(handle_bytes(arena, c.decl)),
                    b"INTEGER",
                )
        })
}

/// Build an index key (the key columns' values, in index order)
/// for one table row (v0.3). `payload` is the row's table record;
/// short records materialise column defaults, as scans do. v0.16
/// (`expr_index`): an expression or partial index (`ext`) computes
/// its key from the decoded row, and `None` means the row has no
/// entry (the partial index's WHERE is not true for it).
#[cfg(feature = "indexes")]
#[allow(clippy::too_many_arguments)]
fn index_key_for_row<E>(
    cols: &[IdxColPlan],
    #[cfg(feature = "expr_index")] ext: Option<&xindex::IdxExt>,
    rowid_alias: Option<usize>,
    defaults: &[OwnedValue],
    payload: &[u8],
    ncols: usize,
    rowid: i64,
    #[cfg(feature = "query")] gcols: Option<&crate::rules::GenCols>,
    #[cfg(feature = "expr_index")] env: Option<&crate::query::Env>,
) -> Result<Option<AVec<OwnedValue>>, E> {
    // v0.16: with generated columns (or an index computing from
    // the whole row), decode around the VIRTUAL ones and compute
    // them — an index may key on one.
    #[cfg(feature = "expr_index")]
    if let Some(x) = ext {
        let mut rec = crate::rules::decode_rec::<E>(
            payload,
            ncols,
            defaults,
            gcols.map(|g| g.virt.as_slice()),
        )?;
        if let Some(g) = gcols {
            g.fill::<E>(rec.as_mut_slice(), rowid, true)?;
        }
        return xindex::ext_key::<E>(cols, x, rec.as_slice(), rowid, env);
    }
    #[cfg(feature = "query")]
    if let Some(g) = gcols {
        let mut rec =
            crate::rules::decode_rec::<E>(payload, ncols, defaults, Some(g.virt.as_slice()))?;
        g.fill::<E>(rec.as_mut_slice(), rowid, true)?;
        return Ok(Some(key_from_rec(cols, rowid_alias, rec.as_slice(), rowid)));
    }
    let mut dec: AVec<Value<'_>> = AVec::new();
    crate::record::decode_record_into::<E>(payload, ncols, &mut dec)?;
    let mut key = AVec::new();
    for c in cols {
        key.push(match c.col {
            None => OwnedValue::Integer(rowid),
            Some(i) => {
                if Some(i) == rowid_alias {
                    OwnedValue::Integer(rowid)
                } else if i < dec.len() {
                    OwnedValue::from_value(dec.as_slice()[i])
                } else {
                    defaults[i].clone()
                }
            }
        });
    }
    Ok(Some(key))
}

/// One row's key in index `ix`, from the row in record form
/// (v0.16: every write path's key computation). `None` when the
/// row has no entry in a partial index (`expr_index`).
#[cfg(feature = "indexes")]
fn ix_key<E>(
    ix: &IndexPlan,
    rec: &[OwnedValue],
    rowid: i64,
    rowid_alias: Option<usize>,
    #[cfg(feature = "expr_index")] env: &crate::query::Env,
) -> Result<Option<AVec<OwnedValue>>, E> {
    #[cfg(feature = "expr_index")]
    if let Some(x) = &ix.ext {
        return xindex::ext_key::<E>(ix.cols.as_slice(), x, rec, rowid, Some(env));
    }
    Ok(Some(key_from_rec(
        ix.cols.as_slice(),
        rowid_alias,
        rec,
        rowid,
    )))
}

/// Encode an index key payload: the record of key values with
/// the rowid appended (SQFMT §2.6).
/// The `sqlite_schema` record of a table being created: five NULLs.
#[cfg(any(feature = "write", feature = "indexes"))]
const NO_SCHEMA_ROW: [u8; 6] = [6, 0, 0, 0, 0, 0];

/// A `sqlite_schema` record.
fn schema_record(
    ty: &[u8],
    name: &[u8],
    tbl_name: &[u8],
    root: u32,
    sql: Option<&[u8]>,
) -> AVec<u8> {
    let vals = [
        Value::Text(ty),
        Value::Text(name),
        Value::Text(tbl_name),
        Value::Integer(i64::from(root)),
        sql.map_or(Value::Null, Value::Text),
    ];
    let mut rec = AVec::new();
    encode_record(&vals, &mut rec);
    rec
}

/// The rowid of the next `sqlite_schema` row.
async fn schema_rowid<S: Storage>(pager: &mut Pager<S>) -> Result<i64, S::Error> {
    // At the largest rowid: `sql` takes an unused one, as the pin
    // does; without it the insert fails as a duplicate (v0.16
    // review fix: the next rowid was computed unchecked).
    #[cfg(feature = "sql")]
    return btree::new_rowid(pager, 1).await;
    #[cfg(not(feature = "sql"))]
    Ok(match btree::seek_max_rowid(pager, 1).await? {
        Some(m) => m.saturating_add(1),
        None => 1,
    })
}

#[cfg(feature = "indexes")]
fn encode_index_payload(key: &[OwnedValue], rowid: i64) -> AVec<u8> {
    let mut vals: AVec<Value<'_>> = AVec::new();
    for v in key {
        vals.push(v.as_value());
    }
    vals.push(Value::Integer(rowid));
    let mut rec = AVec::new();
    encode_record(vals.as_slice(), &mut rec);
    rec
}

/// UNIQUE semantics: a key containing any NULL never conflicts
/// (SQLite treats NULLs as distinct for uniqueness).
#[cfg(feature = "indexes")]
fn key_has_no_null(key: &[OwnedValue]) -> bool {
    key.iter().all(|v| !matches!(v, OwnedValue::Null))
}

/// NOT NULL resolution for one fully-built row (v0.10; every
/// rule below probed on the pinned 3.54.1 oracle before
/// implementation). `row` holds one value per table column in
/// record form (affinities applied, defaults materialised);
/// the rowid-alias column is exempt — its record field is
/// NULL by construction and its value lives in the rowid.
/// Per conflict action — the statement's, or (v0.16, `sql`) each
/// column's own from `nn`:
/// - `Abort` (ABORT / FAIL / ROLLBACK / the default): any
///   NULL in a NOT NULL column is `NotNullViolation`.
/// - `Ignore`: returns `Ok(false)` — the caller skips this
///   row / combination and proceeds with the next.
/// - `Replace`: each NULL is replaced by the column's
///   default, affinity applied exactly as for a stored
///   value; a default that is itself NULL degrades to the
///   `Abort` error.
///
/// Callers run this BEFORE any uniqueness/rowid conflict
/// detection on the row: the pin reports the NOT NULL
/// violation when both are present, and an OR REPLACE
/// substitution is itself visible to conflict detection (a
/// substituted default that collides makes a victim).
/// Returns `Ok(true)` when the (possibly substituted) row
/// may proceed.
pub(crate) fn resolve_not_null<E>(
    row: &mut [OwnedValue],
    not_null: &[bool],
    defaults: &[OwnedValue],
    affs: &[crate::record::Affinity],
    rowid_alias: Option<usize>,
    action: ConflictAction,
    #[cfg(feature = "sql")] nn: NnActs<'_>,
) -> Result<bool, E> {
    // A REPLACE whose default is NULL fails as ABORT, but only after
    // every column had its turn (the pin's second pass): a later
    // column's IGNORE still skips the row, its FAIL still fails it.
    #[cfg(feature = "sql")]
    let mut deferred = false;
    for i in 0..row.len() {
        if !not_null[i] || Some(i) == rowid_alias || !matches!(row[i], OwnedValue::Null) {
            continue;
        }
        #[cfg(feature = "sql")]
        let act = nn.acts.get(i).copied().unwrap_or(action);
        #[cfg(not(feature = "sql"))]
        let act = action;
        match act {
            ConflictAction::Ignore => return Ok(false),
            ConflictAction::Replace => {
                if matches!(defaults[i], OwnedValue::Null) {
                    // One action for every column without `sql`: no
                    // later column can decide otherwise.
                    #[cfg(not(feature = "sql"))]
                    return Err(Error::Schema {
                        kind: SchemaKind::NotNullViolation,
                    });
                    #[cfg(feature = "sql")]
                    {
                        deferred = true;
                    }
                } else {
                    row[i] = apply_affinity(defaults[i].clone(), affs[i]);
                }
            }
            // ABORT, FAIL, ROLLBACK: the statement fails (FAIL and
            // ROLLBACK differ only in what the failure undoes).
            _ => {
                #[cfg(feature = "sql")]
                nn.failed.set(Some(act));
                return Err(Error::Schema {
                    kind: SchemaKind::NotNullViolation,
                });
            }
        }
    }
    #[cfg(feature = "sql")]
    if deferred {
        nn.failed.set(Some(ConflictAction::Abort));
        return Err(Error::Schema {
            kind: SchemaKind::NotNullViolation,
        });
    }
    Ok(true)
}

/// Per-column NOT NULL resolution (v0.16, `sql`): each column's
/// action (`acts`, parallel to the row; empty: the statement's
/// action for every column) and where the action of a failing
/// column is recorded (`Statement::fail_act`).
#[cfg(feature = "sql")]
#[derive(Clone, Copy)]
pub struct NnActs<'a> {
    /// Per column, its NOT NULL action; empty: the statement's.
    pub acts: &'a [ConflictAction],
    /// Set to the action of the column whose NULL fails the row.
    pub failed: &'a core::cell::Cell<Option<ConflictAction>>,
}

/// One row an UPDATE/DELETE will touch (v0.5), in record form:
/// decoded values with defaults materialised; the rowid-alias
/// column's slot holds its stored NULL — the rowid itself is in
/// `rowid`.
#[cfg(feature = "write")]
struct WriteRow {
    rowid: i64,
    rec: AVec<OwnedValue>,
}

/// Turn the values `sets`' marked expressions gave into the plain ones,
/// noting in `subs` the columns whose value has the JSON subtype.
#[cfg(feature = "sql")]
#[cfg_attr(not(feature = "json"), allow(unused_variables, clippy::ptr_arg))]
fn take_marks(
    sets: &[(Target, RExpr)],
    values: &mut AVec<(Target, OwnedValue)>,
    subs: &mut crate::query::Subs,
) {
    #[cfg(feature = "json")]
    for ((t, e), (_, v)) in sets.iter().zip(values.as_mut_slice()) {
        let sub = crate::jsub::is_marked(e) && crate::jsub::unmark(v);
        if let Target::Col(i) = t {
            subs.set(*i, sub);
        }
    }
}

/// The generated columns of a written table that may have the JSON
/// subtype.
#[cfg(feature = "json")]
fn write_gens(rules: Option<&crate::rules::TableRules>) -> crate::jsub::GenSlots {
    let mut cols = AVec::new();
    if let Some(g) = rules.and_then(|r| r.gcols.as_ref()) {
        crate::jsub::gen_cols(g, (0, 0), &|_| false, &mut cols);
    }
    cols
}

/// `jsub::gen_cols` of each of `sources`, whose row is laid out from
/// `at`.
#[cfg(feature = "json")]
fn source_gens(
    sources: &AVec<SourcePlan>,
    mut at: (usize, usize),
    skip: &dyn Fn(&SourcePlan, usize) -> bool,
    cols: &mut crate::jsub::GenSlots,
) {
    for sp in sources.iter() {
        if let Some(g) = &sp.gcols {
            crate::jsub::gen_cols(g, at, &|c| skip(sp, c), cols);
        }
        at = (at.0 + sp.ncols, at.1 + 1);
    }
}

/// The columns of a row being written, from slot `at` on, for the
/// subqueries that read them: `Op::Gen` finds their subtype in
/// `RowData::subs`.
#[cfg(feature = "json")]
fn row_gens(n: usize, at: usize) -> crate::jsub::GenSlots {
    let mut cols = AVec::new();
    for i in 0..n {
        cols.push((at + i, RExpr::Literal(OwnedValue::Null)));
    }
    cols
}

/// Prepare the values an UPDATE of `t` or an upsert assigns for
/// `take_marks`.
#[cfg(feature = "json")]
fn mark_sets(
    sets: &mut AVec<(Target, RExpr)>,
    t: &crate::schema::TableDef,
    cols: &crate::jsub::GenSlots,
) {
    for (target, e) in sets.as_mut_slice() {
        if matches!(target, Target::Col(i) if Some(*i) != t.rowid_alias) {
            crate::jsub::mark_value(e, cols);
        }
    }
}

/// Build the evaluation row for one write-side row (v0.5): the
/// alias column reads as the rowid and REAL columns force reals,
/// exactly as the query executor builds its rows (§5.5).
#[cfg(feature = "write")]
fn row_data_for(
    rowid_alias: Option<usize>,
    affs: &[crate::record::Affinity],
    rec: &[OwnedValue],
    rowid: i64,
) -> RowData {
    let mut vals = AVec::new();
    for i in 0..rec.len() {
        let mut v = if Some(i) == rowid_alias {
            OwnedValue::Integer(rowid)
        } else {
            rec[i].clone()
        };
        if affs[i] == crate::record::Affinity::Real
            && let OwnedValue::Integer(x) = v
        {
            v = OwnedValue::Real(x as f64);
        }
        vals.push(v);
    }
    let mut rowids = AVec::new();
    rowids.push(Some(rowid));
    RowData {
        vals,
        rowids,
        subs: crate::query::Subs::default(),
    }
}

/// An index key on plain columns for one row in record form
/// (v0.5; v0.16: every write path's, through `ix_key`).
#[cfg(feature = "indexes")]
fn key_from_rec(
    cols: &[IdxColPlan],
    rowid_alias: Option<usize>,
    rec: &[OwnedValue],
    rowid: i64,
) -> AVec<OwnedValue> {
    let mut key = AVec::new();
    for c in cols {
        key.push(match c.col {
            Some(i) if Some(i) != rowid_alias => rec.get(i).cloned().unwrap_or(OwnedValue::Null),
            _ => OwnedValue::Integer(rowid),
        });
    }
    key
}

/// An INSERT's column list, copied out of the arena.
#[cfg(any(feature = "triggers", feature = "foreign_keys"))]
fn copy_names(names: &Option<AVec<crate::arena::ABytes>>, arena: &Arena) -> Option<AVec<AVec<u8>>> {
    let mut out = AVec::new();
    for n in names.as_ref()?.iter() {
        out.push(copy_vec(handle_bytes(arena, *n)));
    }
    Some(out)
}

/// An UPDATE's (or upsert DO UPDATE's) change set (v0.16): per
/// column, whether a SET names it, and whether the rowid (or its
/// alias) is assigned.
#[cfg(feature = "write")]
fn assigned_columns(
    sets: &[(Target, RExpr)],
    ncols: usize,
    rowid_alias: Option<usize>,
) -> (AVec<bool>, bool) {
    let mut cols = AVec::new();
    for i in 0..ncols {
        cols.push(sets.iter().any(|(t, _)| *t == Target::Col(i)));
    }
    let rowid = sets.iter().any(|(t, _)| match t {
        Target::Rowid => true,
        Target::Col(i) => Some(*i) == rowid_alias,
    });
    (cols, rowid)
}

/// The names of the columns an UPDATE assigns, as `table_replaces`
/// reads them.
#[cfg(all(feature = "indexes", feature = "functions"))]
fn assigned_names(
    ca: &Arena,
    sets: &[(Target, RExpr)],
    t: &crate::schema::TableDef,
) -> AVec<AVec<u8>> {
    let mut names = AVec::new();
    for (target, _) in sets {
        match target {
            Target::Rowid => names.push(copy_vec(b"rowid")),
            Target::Col(i) => {
                if let Some(c) = t.columns.as_slice().get(*i) {
                    names.push(copy_vec(handle_bytes(ca, c.name)));
                }
            }
        }
    }
    names
}

/// A new rowid assigned by UPDATE SET or an upsert DO UPDATE
/// (v0.5; v0.16 conversion): the pin's MustBeInt — NUMERIC
/// affinity, then a lossless integer (`'5'` and `7.0` assign 5
/// and 7). Unlike INSERT, NULL does not auto-assign: it is a
/// datatype mismatch, like any non-integer (oracle-probed).
#[cfg(feature = "write")]
fn update_rowid<E>(v: &OwnedValue) -> Result<i64, E> {
    match apply_affinity(v.clone(), crate::record::Affinity::Integer) {
        OwnedValue::Integer(x) => Ok(x),
        _ => Err(Error::Schema {
            kind: SchemaKind::DatatypeMismatch,
        }),
    }
}

/// A unique index's canonical key columns with their
/// collations (v0.16), for upsert-target matching.
#[cfg(feature = "sql")]
type KeySet = AVec<(Target, crate::record::Coll)>;

/// Whether an upsert clause arbitrates one found conflict
/// (v0.7): no target arbitrates everything; a target arbitrates
/// a rowid conflict only when it is exactly `[Rowid]`, and an
/// index conflict only when the index's canonical key set is
/// exactly the target set.
#[cfg(feature = "sql")]
fn upsert_arbitrates(up: &UpsertPlan, by_rowid: bool, keyset: &Option<KeySet>) -> bool {
    let Some(target) = &up.target else {
        return true;
    };
    if by_rowid {
        return target.len() == 1 && target.as_slice()[0] == Target::Rowid;
    }
    match keyset {
        Some(ks) => keyset_matches(target.as_slice(), up.target_colls.as_slice(), ks.as_slice()),
        None => false,
    }
}

/// Whether a chained-upsert clause (v0.17, #45) arbitrates one
/// found conflict: an untargeted clause any; a target naming an
/// expression or partial index (`expr_index`) that index's
/// (`root`) only; otherwise the keyset rule of `upsert_arbitrates`.
#[cfg(feature = "sql")]
fn upsert_clause_matches(
    up: &UpsertPlan,
    by_rowid: bool,
    keyset: &Option<KeySet>,
    root: u32,
) -> bool {
    #[cfg(feature = "expr_index")]
    if let Some(t) = up.target_root {
        return !by_rowid && root == t;
    }
    let _ = root;
    upsert_arbitrates(up, by_rowid, keyset)
}

/// Whether two upsert clauses name the same conflict target
/// (v0.17): a later one is the pin's `isDup` clause, which never
/// fires.
#[cfg(feature = "sql")]
fn upsert_same_target(a: &UpsertPlan, b: &UpsertPlan) -> bool {
    #[cfg(feature = "expr_index")]
    if a.target_root != b.target_root {
        return false;
    }
    let ta = a.target.as_ref().map(AVec::as_slice);
    let tb = b.target.as_ref().map(AVec::as_slice);
    ta == tb && a.target_colls.as_slice() == b.target_colls.as_slice()
}

/// The order an INSERT under an upsert checks its conflicts in
/// (v0.17, #45; the pin's `sqlite3GenerateConstraintChecks`): the
/// indexes the targeted clauses name, in clause order, then the
/// others in table order. The rowid comes first when the first
/// clause targets it or has no target; otherwise right after the
/// index of the clause whose next distinct clause targets the rowid,
/// has no target, or does not exist (`sqlite3UpsertNextIsIPK`).
/// `conflicts` are in the natural order (the rowid, then each
/// index); the result indexes them.
#[cfg(feature = "sql")]
fn upsert_check_order(
    clauses: &[&UpsertPlan],
    conflicts: &[(i64, bool, Option<KeySet>)],
    roots: &[u32],
) -> AVec<usize> {
    let distinct = |k: usize| {
        !clauses[..k]
            .iter()
            .any(|e| upsert_same_target(e, clauses[k]))
    };
    let index_clause = |u: &UpsertPlan| u.target.is_some() && !u.targets_rowid();
    let delayed = clauses.first().is_some_and(|u| index_clause(u));
    // The clause the rowid check follows (`upsertIpkReturn`).
    let after = (0..clauses.len()).find(|&k| {
        index_clause(clauses[k])
            && distinct(k)
            && clauses[k + 1..]
                .iter()
                .enumerate()
                .find(|(j, _)| distinct(k + 1 + j))
                .is_none_or(|(_, n)| n.target.is_none() || n.targets_rowid())
    });
    let rank = |i: usize| -> usize {
        let (_, by_rowid, keyset) = &conflicts[i];
        if *by_rowid {
            return match (delayed, after) {
                (false, _) => 0,
                (true, Some(k)) => 2 * k + 2,
                (true, None) => usize::MAX,
            };
        }
        let root = roots.get(i).copied().unwrap_or(0);
        clauses
            .iter()
            .position(|u| index_clause(u) && upsert_clause_matches(u, false, keyset, root))
            .map_or(usize::MAX - 1, |k| 2 * k + 1)
    };
    // An insertion sort, stable: equal ranks keep the natural (table)
    // order. (A handful of conflicts; no sort routine to link.)
    let mut order: AVec<(usize, usize)> = AVec::new();
    for i in 0..conflicts.len() {
        let r = rank(i);
        let at = order
            .iter()
            .position(|&(_, q)| q > r)
            .unwrap_or(order.len());
        order.insert(at, (i, r));
    }
    order.iter().map(|&(i, _)| i).collect()
}

/// An index's canonical key-target set for upsert matching
/// (v0.17): the rowid alias and the rowid canonicalise to
/// `Target::Rowid`; an expression or partial index's is empty (it
/// arbitrates by identity).
#[cfg(all(feature = "sql", feature = "indexes"))]
fn index_keyset(ix: &IndexPlan, rowid_alias: Option<usize>) -> KeySet {
    let mut keyset = AVec::new();
    #[cfg(feature = "expr_index")]
    if ix.ext.is_some() {
        return keyset;
    }
    for c in ix.cols.iter() {
        keyset.push((
            match c.col {
                None => Target::Rowid,
                Some(i) if Some(i) == rowid_alias => Target::Rowid,
                Some(i) => Target::Col(i),
            },
            c.coll,
        ));
    }
    keyset
}

/// The DO UPDATE clauses an upsert codes, one per conflict check
/// in the pin's bytecode order (v0.17, `explain`): the rowid check
/// first (when the INSERT gives the rowid), then each UNIQUE index in
/// `upsert_check_order`. A check no DO UPDATE clause arbitrates codes
/// none.
#[cfg(all(feature = "explain", feature = "indexes"))]
fn upsert_update_sites<'u>(
    up: &'u UpsertPlan,
    indexes: &[IndexPlan],
    rowid_alias: Option<usize>,
    rowid_check: bool,
) -> AVec<&'u UpsertPlan> {
    let clauses: AVec<&UpsertPlan> = up.chain().collect();
    let mut sites = AVec::new();
    let pick = |by_rowid: bool, ks: &Option<KeySet>, root: u32| {
        clauses
            .iter()
            .find(|u| upsert_clause_matches(u, by_rowid, ks, root))
            .copied()
    };
    let pick = |by_rowid: bool, ks: &Option<KeySet>, root: u32| {
        pick(by_rowid, ks, root).filter(|u| u.do_update)
    };
    if rowid_check && let Some(u) = pick(true, &None, 0) {
        sites.push(u);
    }
    let mut checks = AVec::new();
    let mut roots = AVec::new();
    for ix in indexes.iter().filter(|ix| ix.unique) {
        checks.push((0, false, Some(index_keyset(ix, rowid_alias))));
        roots.push(ix.root);
    }
    let order = upsert_check_order(clauses.as_slice(), checks.as_slice(), roots.as_slice());
    for &i in order.iter() {
        let c = &checks.as_slice()[i];
        if let Some(u) = pick(false, &c.2, roots.as_slice()[i]) {
            sites.push(u);
        }
    }
    sites
}

/// Whether an upsert target names exactly an index's key
/// columns (v0.7), each target column written with a `COLLATE`
/// matching that key column's collation (v0.16; the pin's
/// `sqlite3UpsertAnalyzeTarget` — a bare column matches any).
#[cfg(feature = "sql")]
fn keyset_matches(
    target: &[Target],
    colls: &[Option<crate::record::Coll>],
    keyset: &[(Target, crate::record::Coll)],
) -> bool {
    keyset.len() == target.len()
        && keyset.iter().all(|(k, kc)| {
            target
                .iter()
                .zip(colls.iter().chain(core::iter::repeat(&None)))
                .any(|(t, c)| t == k && c.is_none_or(|c| c == *kc))
        })
}

/// Coerce a `WHERE rowid = <literal>` literal to an access path,
/// following SQLite's comparison rules: the literal gets numeric
/// conversion, and a value that cannot equal any rowid yields an
/// empty scan — never an error.
fn literal_rowid(arena: &Arena, lit: Literal) -> Access {
    match lit {
        Literal::Integer(i) => Access::Rowid(i),
        Literal::Real(f) => match integral_f64(f) {
            Some(i) => Access::Rowid(i),
            None => Access::Empty,
        },
        Literal::Text(h) => {
            // The rowid's INTEGER affinity, as on the INSERT path:
            // only ASCII spaces trimmed (`'\u{a0}5'` is no rowid;
            // v0.16 fix, ungated — `trim` used to take Unicode ones).
            match crate::record::text_to_number(handle_bytes(arena, h)) {
                Some(crate::record::OwnedValue::Integer(i)) => Access::Rowid(i),
                Some(crate::record::OwnedValue::Real(f)) => match integral_f64(f) {
                    Some(i) => Access::Rowid(i),
                    None => Access::Empty,
                },
                _ => Access::Empty,
            }
        }
        _ => Access::Empty,
    }
}

/// `f` as an `i64` when it is exactly integral and in range.
/// Cast round-trip only — no float libm helpers, so it compiles
/// on every no_std target (2^63 itself is excluded: it has no
/// `i64` representation).
fn integral_f64(f: f64) -> Option<i64> {
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    if (-TWO_63..TWO_63).contains(&f) {
        let i = f as i64;
        if i as f64 == f {
            return Some(i);
        }
    }
    None
}

/// One row's deletion with its index entries (v0.7; see
/// `Statement::delete_row_completely`), written once for its two
/// names.
macro_rules! row_delete_fn {
    (#[$m:meta] $name:ident) => {
        /// Delete one row and every index entry it owns (v0.7): the
        /// shared tail of OR REPLACE and upsert conflict handling. A
        /// rowid that is already gone is a no-op. Without `whole`
        /// the row itself stays, for the new one to overwrite.
        #[$m]
        async fn $name(
            &mut self,
            root: u32,
            rowid_alias: Option<usize>,
            ncols: usize,
            defaults: &[OwnedValue],
            rowid: i64,
            whole: bool,
        ) -> Result<(), S::Error> {
            #[cfg(feature = "indexes")]
            {
                let indexes: AVec<IndexPlan> = match &self.plan {
                    Plan::Insert { indexes, .. } => indexes.clone(),
                    Plan::Update { indexes, .. } => indexes.clone(),
                    Plan::Delete { indexes, .. } => indexes.clone(),
                    _ => AVec::new(),
                };
                let Some(payload) = btree::seek_rowid(&mut self.conn.pager, root, rowid).await?
                else {
                    return Ok(());
                };
                let gcols = self.plan_rules().and_then(|r| r.gcols);
                for ix in indexes.iter() {
                    let Some(key) = index_key_for_row(
                        ix.cols.as_slice(),
                        #[cfg(feature = "expr_index")]
                        ix.ext.as_deref(),
                        rowid_alias,
                        defaults,
                        payload.as_slice(),
                        ncols,
                        rowid,
                        gcols.as_ref(),
                        #[cfg(feature = "expr_index")]
                        Some(&self.conn.env),
                    )?
                    else {
                        continue;
                    };
                    let enc = encode_index_payload(key.as_slice(), rowid);
                    btree::index_delete(
                        &mut self.conn.pager,
                        ix.root,
                        enc.as_slice(),
                        ix.desc.as_slice(),
                    )
                    .await?;
                }
            }
            #[cfg(not(feature = "indexes"))]
            {
                let _ = (rowid_alias, ncols, defaults);
            }
            if whole {
                btree::btree_delete(&mut self.conn.pager, root, rowid).await?;
            }
            Ok(())
        }
    };
}

impl<'c, S: Storage> Statement<'c, S> {
    /// A statement over its parts (v0.16, `triggers`: the statements
    /// of a trigger program, `session::trigger`; the same fields as
    /// `Connection::prepare` sets, which builds its statement in
    /// place — a call here costs the tiny profile the struct's move).
    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
    fn assemble(
        conn: &'c mut Connection<S>,
        arena: Arena,
        sql_text: crate::arena::ABytes,
        ast: Ast,
        plan: Plan,
        #[cfg(feature = "params")] binds: Binds,
    ) -> Statement<'c, S> {
        let row_ckpt = arena.checkpoint();
        #[cfg(not(feature = "sql"))]
        let arena = crate::arena::HomedArena::home(arena, &conn.spare_arena);
        #[cfg(feature = "sql")]
        let arena =
            crate::arena::HomedArena::home(arena.with_notes(&conn.env.notes), &conn.spare_arena);
        Statement {
            // A program's statements share their trigger's instant.
            #[cfg(feature = "datetime")]
            clock_id: conn.env.now_owner.get(),
            #[cfg(feature = "params")]
            binds,
            conn,
            arena,
            sql_text,
            #[cfg(feature = "sql")]
            col_meta: core::cell::OnceCell::new(),
            ast,
            plan,
            phase: Phase::Fresh,
            cursor: None,
            row_buf: AVec::new(),
            current: AVec::new(),
            current_rowid: None,
            row_ckpt,
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_rowids: AVec::new(),
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_pos: 0,
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            index_loaded: false,
            #[cfg(feature = "query")]
            query_rows: AVec::new(),
            #[cfg(feature = "query")]
            query_rowids: AVec::new(),
            #[cfg(feature = "query")]
            query_pos: 0,
            #[cfg(feature = "query")]
            query_loaded: false,
            #[cfg(feature = "sql")]
            stream: None,
            #[cfg(feature = "sql")]
            query_err: None,
            #[cfg(feature = "sql")]
            hoist: AVec::new(),
            #[cfg(feature = "sql")]
            dest: 0,
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            ret_hoist: AVec::new(),
            #[cfg(feature = "sql")]
            ret_rows: AVec::new(),
            #[cfg(feature = "sql")]
            ret_rowids: AVec::new(),
            #[cfg(feature = "sql")]
            subs: crate::query::Subs::default(),
            #[cfg(feature = "sql")]
            ret_pos: 0,
            #[cfg(feature = "sql")]
            ret_loaded: false,
            #[cfg(feature = "pragma_settings")]
            count: (0, false),
            #[cfg(feature = "sql")]
            deferred: None,
            #[cfg(feature = "sql")]
            rec_rows: AVec::new(),
            #[cfg(feature = "sql")]
            mats: AVec::new(),
            #[cfg(feature = "sql")]
            stmt_sp: None,
            #[cfg(feature = "sql")]
            upsert_failed: false,
            #[cfg(feature = "fts5")]
            fts_kept: false,
            #[cfg(feature = "sql")]
            fail_act: core::cell::Cell::new(None),
            #[cfg(feature = "temp_triggers")]
            ahead: core::cell::Cell::new(None),
            #[cfg(feature = "sql")]
            autoinc: None,
            #[cfg(feature = "sql")]
            kept: AVec::new(),
            #[cfg(feature = "triggers")]
            trig: None,
            #[cfg(feature = "foreign_keys")]
            fk: None,
            #[cfg(feature = "foreign_keys")]
            fk_del: None,
            #[cfg(feature = "foreign_keys")]
            fk_skip: [None; 2],
            #[cfg(feature = "vm")]
            vm: None,
            #[cfg(feature = "locking")]
            guards: AVec::new(),
        }
    }
}

impl<'c, S: Storage> Statement<'c, S> {
    /// The write plan's table rules (v0.16), cloned out of the
    /// plan; `None` for a table with none (or a plan without).
    #[cfg(feature = "query")]
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    fn plan_rules(&self) -> Option<Box<crate::rules::TableRules>> {
        match &self.plan {
            Plan::Insert { rules, .. } => rules.clone(),
            #[cfg(feature = "write")]
            Plan::Update { rules, .. } | Plan::Delete { rules, .. } => rules.clone(),
            _ => None,
        }
    }

    /// The connection's [`Connection::error_message`] (v0.17, #54,
    /// `sql`): the full message of this statement's failed `step`.
    #[cfg(feature = "sql")]
    pub fn error_message(&self) -> alloc::string::String {
        self.conn.error_message()
    }

    /// The connection the statement borrows (v0.17, #67), for what it
    /// reports while a statement is alive: `changes()`,
    /// `last_insert_rowid()`, `in_explicit_transaction()`, ...
    #[must_use]
    pub const fn connection(&self) -> &Connection<S> {
        self.conn
    }

    /// Keep `e` as what this statement's `step` failed with (v0.17,
    /// #54; `Connection::error_message`).
    #[cfg(feature = "sql")]
    fn note_fail(&self, e: &Error<S::Error>) {
        self.conn
            .env
            .notes
            .fail(e, handle_bytes(&self.arena, self.sql_text));
    }

    /// Execute/advance the statement by one step.
    ///
    /// With feature `params`, the first step of an execution
    /// after `reset` or a binding change plans the statement
    /// again, so the plan reflects the values bound, the schema
    /// and the clock at the time.
    pub async fn step(&mut self) -> Result<Step, S::Error> {
        // The connection keeps what this call fails with (v0.17, #54):
        // `kept!` records an error on its way out. (Inline rather than
        // a wrapper future: one more level of future nesting overflows
        // the layout depth of an embassy task that steps a statement.)
        #[cfg(feature = "sql")]
        self.conn.env.notes.begin();
        // (A first step may plan the statement again: its own calls are
        // still the application's, `Notes::in_schema`.)
        #[cfg(feature = "functions")]
        {
            let notes = &self.conn.env.notes;
            notes.set_base(handle_bytes(&self.arena, self.sql_text));
            notes.set_temp(self.conn.is_temp);
        }
        #[cfg(feature = "sql")]
        macro_rules! kept {
            ($r:expr) => {{
                let r = $r;
                if let Err(e) = &r {
                    self.note_fail(e);
                }
                r
            }};
        }
        #[cfg(not(feature = "sql"))]
        macro_rules! kept {
            ($r:expr) => {
                $r
            };
        }
        // The row `PRAGMA count_changes` adds was the last.
        #[cfg(feature = "pragma_settings")]
        let counting = {
            if self.phase == Phase::Fresh {
                self.count = (0, false);
            }
            if self.count.1 {
                self.current.clear();
                return Ok(Step::Done);
            }
            self.count_label().is_some()
        };
        // An EXPLAIN QUERY PLAN returns its rows and nothing else.
        #[cfg(feature = "explain")]
        if matches!(self.plan, Plan::Explain(_)) {
            return kept!(self.step_explain().await);
        }
        // (Boxed: the step future, which every statement's step
        // polls, stays as it was.)
        #[cfg(all(feature = "explain", feature = "vm"))]
        if matches!(self.plan, Plan::Bytecode(_)) {
            return kept!(Box::pin(self.step_bytecode()).await);
        }
        // What a streamed query dropped part-way kept (v0.17).
        #[cfg(feature = "sql")]
        if self.phase == Phase::Fresh && self.stream.is_none() {
            self.reclaim_stream();
        }
        // The `json_each` documents this step holds (v0.16, `json`;
        // `Env::json_docs`) go once the plan has run: its rows are
        // projected by then (a query materialises its result in
        // its first step), and a nested step (a trigger body) drops
        // only its own.
        // A streamed query (v0.17) keeps them until its last row.
        #[cfg(feature = "json")]
        let mark = match &self.stream {
            Some(s) => s.marks.0,
            None => self.conn.env.json_docs.try_borrow().map_or(0, |d| d.len()),
        };
        // Likewise the full-text rows' auxiliary data (v0.16, `fts5`).
        #[cfg(feature = "fts5")]
        let fmark = match &self.stream {
            Some(s) => s.marks.1,
            None => self.conn.env.fts_rows.try_borrow().map_or(0, |d| d.len()),
        };
        // The statement's instant (v0.16, `datetime`): kept while
        // this statement owns the clock cache — from its prepare
        // (whose plan may read it for a DEFAULT) through its
        // execution, trigger programs included — and read afresh
        // once another statement has run in between.
        #[cfg(feature = "datetime")]
        self.conn.env.own_clock(self.clock_id);
        // The locks of the files it uses (`locking`). (A program's
        // statements run under the one that fired them.)
        #[cfg(feature = "locking")]
        let shared = self.conn.any_shared() && {
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            {
                !self.conn.in_program()
            }
            #[cfg(not(any(feature = "triggers", feature = "foreign_keys")))]
            {
                true
            }
        };
        #[cfg(feature = "locking")]
        if shared && self.phase == Phase::Fresh {
            kept!(crate::pager::share::boxed(self.enter_dbs()).await)?;
        }
        #[cfg(feature = "params")]
        if !self.binds.started {
            kept!(self.replan().await)?;
            self.binds.started = true;
        }
        // A fresh execution starts with an empty hoist cache
        // (v0.13): cached uncorrelated-subquery values belong
        // to one statement execution, never across statements
        // or across a re-execution after an error.
        #[cfg(feature = "sql")]
        if self.phase == Phase::Fresh {
            self.hoist.clear();
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            self.ret_hoist.clear();
            self.mats.clear();
            // The attached databases the statement reads are locked
            // against DETACH from its start, as the pin's
            // OP_Transaction locks them (v0.17, `attach`: a seek may
            // read none of their rows).
            #[cfg(feature = "attach")]
            self.conn.lock_ext();
            // `PRAGMA query_only` (v0.17): a statement that writes is
            // refused before it starts, rows or not, as the pin's
            // OP_Transaction refuses it (DDL meets the pager's check
            // when it writes: an IF [NOT] EXISTS no-op is allowed).
            // A read-only file refuses a write to its tables likewise.
            let writes = matches!(self.plan, Plan::Insert { .. }) || {
                #[cfg(feature = "write")]
                {
                    matches!(self.plan, Plan::Update { .. } | Plan::Delete { .. })
                }
                #[cfg(not(feature = "write"))]
                {
                    false
                }
            };
            if (writes && self.conn.storage().read_only())
                || (self.conn.prag.query_only
                    && (writes
                        || matches!(self.plan, Plan::BeginImmediate { .. } | Plan::Maint(_)))
                    && !self.query_only_ok())
            {
                return kept!(Err(Error::Schema {
                    kind: SchemaKind::ReadOnlyDatabase,
                }));
            }
        }
        #[cfg(feature = "sql")]
        let was_txn = self.conn.explicit_txn;
        // The schema cookie the statement starts from: a rollback that
        // moves it back undid a schema change (v0.17, `fts5_delete`).
        #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
        let ck0 = self.conn.pager.schema_cookie();
        let ddl_or_txn = matches!(self.plan, Plan::CreateTable | Plan::Commit | Plan::Rollback)
            || {
                #[cfg(feature = "vtab")]
                {
                    matches!(self.plan, Plan::Vtab(_))
                }
                #[cfg(not(feature = "vtab"))]
                {
                    false
                }
            }
            || {
                #[cfg(feature = "sql")]
                {
                    matches!(
                        self.plan,
                        Plan::CreateTableAs { .. } | Plan::Maint(_) | Plan::Alter16 { .. }
                    ) || {
                        #[cfg(feature = "triggers")]
                        {
                            matches!(
                                self.plan,
                                Plan::CreateTrigger { .. } | Plan::DropTrigger { .. }
                            )
                        }
                        #[cfg(not(feature = "triggers"))]
                        {
                            false
                        }
                    }
                }
                #[cfg(not(feature = "sql"))]
                {
                    false
                }
            }
            || {
                #[cfg(feature = "indexes")]
                {
                    matches!(self.plan, Plan::CreateIndex { .. } | Plan::DropIndex { .. })
                }
                #[cfg(not(feature = "indexes"))]
                {
                    false
                }
            }
            || {
                #[cfg(feature = "query")]
                {
                    matches!(
                        self.plan,
                        Plan::AlterAdd { .. } | Plan::CreateView | Plan::DropView { .. }
                    )
                }
                #[cfg(not(feature = "query"))]
                {
                    false
                }
            }
            || {
                #[cfg(feature = "write")]
                {
                    matches!(
                        self.plan,
                        Plan::Update { .. } | Plan::Delete { .. } | Plan::DropTable { .. }
                    )
                }
                #[cfg(not(feature = "write"))]
                {
                    false
                }
            };
        // A statement the pin gives a statement journal (several rows,
        // or a trigger program, with constraints that may abort) calls
        // xSavepoint on the fts5 tables in the transaction first: their
        // pending terms are flushed outside the statement's savepoint
        // (v0.16, `fts5`).
        // When it fails, its xRollbackTo discards every pending term
        // written since (v0.16 review fix: terms a trigger program had
        // added stayed in the index): the state after that flush is
        // restored.
        // A top-level statement loads the fts5 tables' config afresh.
        #[cfg(feature = "fts5_delete")]
        if self.phase == Phase::Fresh && !self.conn.fts_in_program() {
            self.conn.fts_ver.clear();
        }
        #[cfg(feature = "fts5")]
        if self.phase == Phase::Fresh {
            self.fts_kept = false;
        }
        #[cfg(feature = "fts5")]
        let fts_snap = if self.phase == Phase::Fresh
            && self.conn.explicit_txn
            && self.stmt_sp.is_none()
            && !self.conn.fts_in_program()
            && self.fts_journal()
        {
            let level = self.conn.pager.sp_depth();
            kept!(self.conn.fts_savepoint(level).await)?;
            #[cfg(feature = "vtab_db")]
            {
                self.conn.fts_opened = true;
                self.conn.env.counted.set(false);
                if self.conn.own_main() {
                    kept!(self.conn.fts_spread(None).await)?;
                }
            }
            Some(self.conn.fts.clone())
        } else {
            None
        };
        #[cfg(feature = "sql")]
        self.open_stmt();
        #[cfg(feature = "foreign_keys")]
        self.fk_stmt_begin();
        // The rarely run (DDL, maintenance, routed) kinds are boxed in
        // unoptimized builds, where every arm's future is a temporary of
        // `step`'s own frame (v0.17: the tiny-stack depth tests overflowed
        // 512 KiB in debug with `vm`). Optimized builds overlap those
        // temporaries, so they await inline and keep their size.
        #[cfg(debug_assertions)]
        #[allow(unused_macros)]
        macro_rules! cold_step {
            ($f:expr) => {
                alloc::boxed::Box::pin($f).await
            };
        }
        #[cfg(not(debug_assertions))]
        #[allow(unused_macros)]
        macro_rules! cold_step {
            ($f:expr) => {
                $f.await
            };
        }
        let r = match &self.plan {
            #[cfg(feature = "explain")]
            Plan::Explain(_) => cold_step!(self.step_explain()),
            #[cfg(all(feature = "explain", feature = "vm"))]
            Plan::Bytecode(_) => Box::pin(self.step_bytecode()).await,
            #[cfg(feature = "params")]
            Plan::Deferred => Err(Error::Unsupported),
            #[cfg(feature = "sql")]
            Plan::Maint(_) => cold_step!(self.step_maint()),
            #[cfg(feature = "sql")]
            Plan::Alter16 { .. } => cold_step!(self.step_alter16()),
            #[cfg(feature = "sql")]
            Plan::Temp { .. } => cold_step!(self.step_temp()),
            #[cfg(feature = "attach")]
            Plan::Att(_) => cold_step!(self.step_att()),
            #[cfg(feature = "attach")]
            Plan::Attach(_) => cold_step!(self.step_attach()),
            Plan::CreateTable => self.step_create().await,
            #[cfg(feature = "vtab")]
            Plan::Vtab(_) => cold_step!(self.step_vtab()),
            #[cfg(feature = "sql")]
            Plan::CreateTableAs { .. } => cold_step!(self.step_create_as()),
            #[cfg(feature = "query")]
            Plan::Query(_) => self.step_query().await,
            #[cfg(feature = "query")]
            Plan::AlterAdd { .. } => cold_step!(self.step_alter()),
            #[cfg(feature = "query")]
            Plan::CreateView => cold_step!(self.step_create_view()),
            #[cfg(feature = "query")]
            Plan::DropView { .. } => cold_step!(self.step_drop_view()),
            #[cfg(feature = "sql")]
            Plan::Pragma(_) => cold_step!(self.step_pragma()),
            #[cfg(feature = "indexes")]
            Plan::CreateIndex { .. } => cold_step!(self.step_create_index()),
            #[cfg(feature = "indexes")]
            Plan::DropIndex { .. } => cold_step!(self.step_drop_index()),
            Plan::Insert { .. } => self.step_insert().await,
            #[cfg(feature = "write")]
            Plan::Update { .. } => self.step_update().await,
            #[cfg(feature = "write")]
            Plan::Delete { .. } => self.step_delete().await,
            #[cfg(feature = "write")]
            Plan::DropTable { .. } => cold_step!(self.step_drop_table()),
            Plan::Scan { .. } => self.step_scan().await,
            Plan::Begin => self.step_begin().await,
            #[cfg(feature = "sql")]
            Plan::BeginImmediate { .. } => {
                let s = kept!(self.step_begin().await)?;
                self.conn.pager.fix_layout();
                self.conn.pager.begin_unborn();
                Ok(s)
            }
            Plan::Commit => self.step_commit().await,
            #[cfg(feature = "triggers")]
            Plan::CreateTrigger { .. } => cold_step!(self.step_create_trigger()),
            #[cfg(feature = "triggers")]
            Plan::DropTrigger { .. } => cold_step!(self.step_drop_trigger()),
            #[cfg(feature = "triggers")]
            Plan::Instead(_) => cold_step!(self.step_instead()),
            Plan::Rollback => self.step_rollback().await,
        };
        #[cfg(feature = "sql")]
        let r = kept!(r);
        #[cfg(all(feature = "json", not(feature = "vm")))]
        if self.stream.is_none()
            && let Ok(mut d) = self.conn.env.json_docs.try_borrow_mut()
        {
            d.truncate(mark);
        }
        #[cfg(all(feature = "fts5", not(feature = "vm")))]
        if self.stream.is_none()
            && let Ok(mut d) = self.conn.env.fts_rows.try_borrow_mut()
        {
            d.truncate(fmark);
        }
        // A query running on the VM (ADR 0005 Stage 2, hidden `vm`)
        // keeps them until its last row, as a stream does.
        #[cfg(all(feature = "json", feature = "vm"))]
        if self.stream.is_none()
            && !self.vm_running()
            && let Ok(mut d) = self.conn.env.json_docs.try_borrow_mut()
        {
            d.truncate(mark);
        }
        #[cfg(all(feature = "fts5", feature = "vm"))]
        if self.stream.is_none()
            && !self.vm_running()
            && let Ok(mut d) = self.conn.env.fts_rows.try_borrow_mut()
        {
            d.truncate(fmark);
        }
        #[cfg(feature = "fts5")]
        if r.is_err()
            && !self.fts_kept
            && let Some(f) = fts_snap
        {
            self.conn.fts = f;
        }
        #[cfg(feature = "sql")]
        self.close_stmt(r.is_err()).await;
        #[cfg(feature = "foreign_keys")]
        self.fk_stmt_end(r.is_err(), was_txn);
        // The other databases its TEMP triggers wrote end with it
        // (v0.17, #57).
        #[cfg(feature = "temp_triggers")]
        let r = if self.conn.in_program() {
            r
        } else {
            let keep = self.conn.trig.xdb_keep;
            // (Elsewhere `trigger::xdb::xdb_leave` reads it, for main.)
            if self.conn.main_db() {
                self.conn.trig.xdb_keep = false;
            }
            if self.conn.trig.xdb.is_empty() {
                r
            } else {
                let end = self.conn.xdb_end(r.is_ok() || keep).await;
                match (r, end) {
                    (Ok(s), Err(e)) => kept!(Err(e)).map(|()| s),
                    (r, _) => r,
                }
            }
        };
        // A failure that ended the transaction (OR ROLLBACK, an
        // I/O-class error) ends the TEMP database's too.
        #[cfg(feature = "sql")]
        if r.is_err()
            && was_txn
            && !self.conn.explicit_txn
            && !matches!(self.plan, Plan::Temp { .. })
        {
            self.conn.mirror_temp(b"ROLLBACK").await;
            // ... and every attached database's (v0.16, `attach`).
            #[cfg(feature = "attach")]
            if !matches!(self.plan, Plan::Att(_)) {
                self.conn.mirror_att(b"ROLLBACK").await;
            }
        }
        // A statement after which the pin reloads its schema forgets
        // the fts5 tables' connection state (v0.17 review fix).
        #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
        if self.reloads_schema(r.is_ok(), was_txn, ck0) {
            self.conn.fts5_schema_reset();
        }
        // A transaction statement applies to the TEMP database too.
        #[cfg(feature = "sql")]
        if r.is_ok()
            && matches!(
                self.plan,
                Plan::Begin
                    | Plan::BeginImmediate { .. }
                    | Plan::Commit
                    | Plan::Rollback
                    | Plan::Maint(maint::Maint::Savepoint(_))
                    | Plan::Maint(maint::Maint::Release(_))
                    | Plan::Maint(maint::Maint::RollbackTo(_))
            )
        {
            let sql = copy_vec(handle_bytes(&self.arena, self.sql_text));
            self.conn.mirror_temp(sql.as_slice()).await;
            #[cfg(feature = "attach")]
            self.conn.mirror_att(sql.as_slice()).await;
        }
        // (The pin reloads every database's schema at once.)
        #[cfg(all(feature = "vtab_db", any(feature = "fts5_delete", feature = "fts4")))]
        if !matches!(r, Ok(Step::Row)) {
            self.conn.fts_spread_reset();
        }
        // Outside a transaction no attached database is in use
        // (v0.16, `attach`: DETACH's "database is locked").
        #[cfg(feature = "attach")]
        self.conn.att_txn_ended();
        // Keep the connection's catalog in step with the schema
        // cookie after DDL / transaction boundaries, so metadata
        // readers (tables(), indexes()) see the new state without
        // waiting for the next prepare (§5.5).
        // (Not a file still to be read: locked since the open.)
        #[cfg(feature = "locking")]
        let read = self.conn.pager.loaded();
        #[cfg(not(feature = "locking"))]
        let read = true;
        if ddl_or_txn
            && r.is_ok()
            && read
            && self.conn.pager.schema_cookie() != self.conn.catalog.cookie
        {
            // (After CREATE / DROP / ANALYZE the pin keeps the
            // statistics it holds; after ALTER, a rollback or VACUUM
            // it reads the whole schema, statistics included, again.
            // v0.17 review fix, `planner`.)
            #[cfg(feature = "planner")]
            {
                self.conn.stat_keep = !matches!(
                    self.plan,
                    Plan::Commit | Plan::Rollback | Plan::Alter16 { .. } | Plan::AlterAdd { .. }
                ) && !matches!(
                    self.plan,
                    Plan::Maint(
                        maint::Maint::Savepoint(_)
                            | maint::Maint::Release(_)
                            | maint::Maint::RollbackTo(_)
                            | maint::Maint::Vacuum { .. }
                    )
                );
            }
            kept!(self.conn.rebuild_catalog().await)?;
        }
        #[cfg(feature = "pragma_settings")]
        if counting && matches!(r, Ok(Step::Done)) {
            let n = match &self.plan {
                #[cfg(feature = "triggers")]
                Plan::Instead(_) => 0,
                _ => self.conn.env.changes.get(),
            };
            self.current.clear();
            self.current
                .push(OwnedValue::Integer(n.saturating_add(self.count.0)));
            self.count.1 = true;
            return Ok(Step::Row);
        }
        // A UTF-16 database's result text is what the pin's
        // `sqlite3_column_text` shows (v0.16, `utf16`): an unpaired
        // surrogate combines with the unit after it (`utf16::view`).
        #[cfg(feature = "utf16")]
        if matches!(r, Ok(Step::Row)) && self.conn.pager.text_enc() != crate::record::TextEnc::Utf8
        {
            for v in self.current.as_mut_slice().iter_mut() {
                if let OwnedValue::Text(t) = &*v
                    && let Some(x) = crate::utf16::view(t.as_slice())
                {
                    *v = OwnedValue::Text(x);
                }
            }
        }
        #[cfg(feature = "locking")]
        if shared {
            crate::pager::share::boxed(self.leave_dbs(&r)).await;
        }
        r
    }

    /// Re-plan before an execution when the plan is stale (v0.16,
    /// `params`; see `Binds::stale`). The catalog is brought up
    /// to date first (a re-executed statement may have changed
    /// the schema itself, or rolled a change back), and the
    /// statement arena is rewound to its pre-plan mark, so
    /// repeated executions reuse the same arena space.
    #[cfg(feature = "params")]
    async fn replan(&mut self) -> Result<(), S::Error> {
        // An EXPLAIN QUERY PLAN never plans again (or runs).
        #[cfg(feature = "explain")]
        if matches!(self.plan, Plan::Explain(_)) {
            self.binds.stale = false;
        }
        #[cfg(all(feature = "explain", feature = "vm"))]
        if matches!(self.plan, Plan::Bytecode(_)) {
            self.binds.stale = false;
        }
        if !self.binds.stale {
            return Ok(());
        }
        // The TEMP database plans its own statements.
        #[cfg(feature = "sql")]
        if matches!(self.plan, Plan::Temp { .. }) {
            self.binds.stale = false;
            return Ok(());
        }
        // An attached database plans its own (v0.16, `attach`).
        #[cfg(feature = "attach")]
        if matches!(self.plan, Plan::Att(_)) {
            self.binds.stale = false;
            return Ok(());
        }
        if self.conn.pager.in_commit() {
            return Err(Error::OperationInFlight);
        }
        if self.conn.pager.schema_cookie() != self.conn.catalog.cookie {
            self.conn.rebuild_catalog().await?;
        }
        self.plan = Plan::Deferred;
        self.arena.rewind(self.binds.plan_ckpt);
        if let Some(src) = &self.binds.src {
            self.ast = crate::sql::bind::bind_ast::<S::Error>(
                src,
                self.binds.values.as_slice(),
                &self.arena,
            )?;
        }
        self.plan = self.conn.plan(&self.arena, &self.ast)?;
        self.binds.stale = false;
        self.row_ckpt = self.arena.checkpoint();
        // The new plan gets its own program.
        #[cfg(feature = "vm")]
        {
            self.vm = None;
        }
        Ok(())
    }

    /// The number of parameters (v0.16, `params`): the largest
    /// parameter index in the statement — `SELECT ?5` has 5 —
    /// as the pin's `sqlite3_bind_parameter_count`.
    #[cfg(feature = "params")]
    pub fn parameter_count(&self) -> usize {
        usize::from(self.binds.table.count)
    }

    /// The index of the parameter spelled exactly `name`,
    /// sigil included (`":a"`, `"$x"`, `"?3"`), as the pin's
    /// `sqlite3_bind_parameter_index`; `None` when no parameter
    /// has that spelling. Names are case-sensitive, and a
    /// numbered parameter answers only to its own spelling
    /// (`"?01"` is not `"?1"`).
    #[cfg(feature = "params")]
    pub fn parameter_index(&self, name: &str) -> Option<usize> {
        self.binds
            .table
            .index_of(&self.arena, name.as_bytes())
            .map(usize::from)
    }

    /// The name of parameter `i` (1-based) as written — `":a"`,
    /// `"?2"` for an explicitly numbered one — or `None` for a
    /// nameless `?` or an index the statement does not have (the
    /// pin's `sqlite3_bind_parameter_name`).
    #[cfg(feature = "params")]
    pub fn parameter_name(&self, i: usize) -> Option<&str> {
        let i = u16::try_from(i).ok()?;
        let h = self.binds.table.name_of(i)?;
        core::str::from_utf8(handle_bytes(&self.arena, h)).ok()
    }

    /// Bind parameter `i` (1-based) to `v` (v0.16, `params`).
    /// The value takes part in affinity exactly as a literal of
    /// the same storage class: no affinity of its own, the
    /// column's applied on store and comparison. Allowed only
    /// before the first `step` or after `reset`
    /// (`Error::ResetRequired`); `i` outside 1 ..=
    /// `parameter_count()` is `Error::BindIndexOutOfRange`.
    #[cfg(feature = "params")]
    pub fn bind_value(&mut self, i: usize, v: Value<'_>) -> Result<(), S::Error> {
        if self.binds.started {
            return Err(Error::ResetRequired);
        }
        let slot = i
            .checked_sub(1)
            .and_then(|k| self.binds.values.as_mut_slice().get_mut(k))
            .ok_or(Error::BindIndexOutOfRange { index: i })?;
        *slot = match v {
            // The pin stores a NaN double as NULL.
            Value::Real(f) if f.is_nan() => OwnedValue::Null,
            v => OwnedValue::from_value(v),
        };
        self.binds.stale = true;
        Ok(())
    }

    /// Bind parameter `i` to NULL (see `bind_value`).
    #[cfg(feature = "params")]
    pub fn bind_null(&mut self, i: usize) -> Result<(), S::Error> {
        self.bind_value(i, Value::Null)
    }

    /// Bind parameter `i` to an INTEGER (see `bind_value`).
    #[cfg(feature = "params")]
    pub fn bind_i64(&mut self, i: usize, v: i64) -> Result<(), S::Error> {
        self.bind_value(i, Value::Integer(v))
    }

    /// Bind parameter `i` to a REAL (see `bind_value`); a NaN
    /// binds NULL, as on the pin.
    #[cfg(feature = "params")]
    pub fn bind_f64(&mut self, i: usize, v: f64) -> Result<(), S::Error> {
        self.bind_value(i, Value::Real(v))
    }

    /// Bind parameter `i` to TEXT (see `bind_value`). The bytes
    /// are copied; an embedded NUL is kept, as on the pin. They
    /// count against the statement arena when the statement is
    /// planned, as the same literal in the SQL text would.
    #[cfg(feature = "params")]
    pub fn bind_text(&mut self, i: usize, v: &str) -> Result<(), S::Error> {
        self.bind_value(i, Value::Text(v.as_bytes()))
    }

    /// Bind parameter `i` to a BLOB (see `bind_text`).
    #[cfg(feature = "params")]
    pub fn bind_blob(&mut self, i: usize, v: &[u8]) -> Result<(), S::Error> {
        self.bind_value(i, Value::Blob(v))
    }

    /// Reset every parameter to NULL (v0.16, `params`; the pin's
    /// `sqlite3_clear_bindings`). Allowed at any time; a running
    /// execution keeps the values it started with, the next one
    /// (after `reset`) sees NULLs.
    #[cfg(feature = "params")]
    pub fn clear_bindings(&mut self) {
        for v in self.binds.values.as_mut_slice() {
            *v = OwnedValue::Null;
        }
        self.binds.stale = true;
    }

    /// Return the statement to its prepared state (v0.16,
    /// `params`; the pin's `sqlite3_reset`), so the next `step`
    /// executes it again from the start — with the bindings in
    /// force then, which `reset` keeps. Any unread rows are
    /// dropped; a write statement that already completed is not
    /// undone. Bindings may change only while reset.
    #[cfg(feature = "params")]
    pub fn reset(&mut self) {
        // The next execution reads the clock afresh (v0.16).
        #[cfg(feature = "datetime")]
        self.conn.env.release_clock(self.clock_id);
        self.binds.started = false;
        self.binds.stale = true;
        self.phase = Phase::Fresh;
        #[cfg(feature = "locking")]
        self.guards.clear();
        // Another database's rows are read again (v0.16, `attach`).
        #[cfg(feature = "attach")]
        self.forget_ext_rows();
        #[cfg(feature = "temp_triggers")]
        self.ahead.set(None);
        #[cfg(feature = "sql")]
        {
            self.deferred = None;
        }
        self.cursor = None;
        self.row_buf.clear();
        self.current.clear();
        self.current_rowid = None;
        #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
        {
            self.index_rowids.clear();
            self.index_pos = 0;
            self.index_loaded = false;
        }
        #[cfg(feature = "query")]
        {
            self.query_rows.clear();
            self.query_rowids.clear();
            self.query_pos = 0;
            self.query_loaded = false;
        }
        #[cfg(feature = "sql")]
        {
            self.query_err = None;
        }
        #[cfg(feature = "sql")]
        self.end_stream();
        #[cfg(feature = "vm")]
        {
            self.vm = None;
        }
        #[cfg(feature = "sql")]
        self.hoist.clear();
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        self.ret_hoist.clear();
        #[cfg(feature = "sql")]
        {
            self.deferred = None;
            self.mats.clear();
        }
        #[cfg(feature = "sql")]
        {
            self.ret_rows.clear();
            self.ret_rowids.clear();
            self.ret_pos = 0;
            self.ret_loaded = false;
        }
        self.arena.rewind(self.row_ckpt);
    }

    /// `BEGIN` (v0.2): opens the explicit bracket only — the pager
    /// transaction itself opens lazily at the first write, so a
    /// read-only transaction never touches the journal (as SQLite).
    async fn step_begin(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if self.conn.explicit_txn {
            return Err(Error::TransactionState { nested: true });
        }
        self.conn.explicit_txn = true;
        // The pin's checkpoint refuses a transaction that has read
        // the file since BEGIN (v0.16, `wal`).
        #[cfg(feature = "wal")]
        self.conn.pager.clear_touched();
        self.phase = Phase::Done;
        Ok(Step::Done)
    }

    /// `COMMIT` (v0.2): drives the pager's resumable commit machine.
    /// A storage error leaves the bracket open and the stage
    /// resumable (`resume_txn` / a retry finishes it) — the flag is
    /// only cleared once the commit point has passed.
    async fn step_commit(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if !self.conn.explicit_txn {
            return Err(Error::TransactionState { nested: false });
        }
        // Outstanding deferred foreign-key violations fail COMMIT,
        // the transaction staying open (v0.16, `foreign_keys`).
        #[cfg(feature = "foreign_keys")]
        self.conn.fk_commit_check()?;
        // The fts5 tables' pending terms (v0.16, `fts5`: xSync).
        #[cfg(feature = "fts5")]
        self.conn.fts_sync_all().await?;
        // Every database's commit, atomic across their files (v0.16,
        // `attach`).
        #[cfg(feature = "attach")]
        self.conn.commit_all().await?;
        self.conn.pager.drive_commit().await?;
        // Every savepoint ends with the transaction (v0.16, `sql`).
        #[cfg(feature = "sql")]
        self.conn.pager.sp_clear();
        self.conn.explicit_txn = false;
        self.phase = Phase::Done;
        Ok(Step::Done)
    }

    /// `ROLLBACK` (v0.2): the pager's rollback restores the
    /// pre-image; a read-only bracket (pager still idle) is a no-op
    /// at the pager level.
    async fn step_rollback(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if !self.conn.explicit_txn {
            return Err(Error::TransactionState { nested: false });
        }
        self.conn.pager.rollback().await?;
        self.conn.explicit_txn = false;
        #[cfg(feature = "fts5")]
        {
            // (The tables it wrote: `fts_rows` holds the others'.)
            self.conn.fts.clear();
        }
        self.phase = Phase::Done;
        Ok(Step::Done)
    }

    async fn step_create(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let Ast::CreateTable {
            name,
            if_not_exists,
            columns,
            ..
        } = &self.ast
        else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        // One namespace for tables, views and indexes (v0.16 fix,
        // ungated: hipp created a table over a view or an index of
        // its name). An index of the name errors even under IF NOT
        // EXISTS, as on the pin.
        let taken = self
            .conn
            .catalog
            .taken(&self.conn.catalog_arena, name_b.as_slice());
        if taken == Some(true) {
            return Err(crate::error::named_err!(
                &self.arena,
                DuplicateIndex,
                b"there is already an index named ",
                name_b.as_slice()
            ));
        }
        if taken.is_some() {
            if *if_not_exists {
                self.phase = Phase::Done;
                return Ok(Step::Done);
            }
            return Err(crate::error::named_err!(
                &self.arena,
                DuplicateTable,
                if self
                    .conn
                    .catalog
                    .find_view(&self.conn.catalog_arena, name_b.as_slice())
                    .is_some()
                {
                    b"view "
                } else {
                    b"table "
                },
                as_written(&self.arena, self.sql_text, *name),
                b" already exists"
            ));
        }
        let _ = columns;
        // Stored schema text: the statement as issued, minus any
        // trailing semicolon/whitespace (SQLite's convention);
        // AUTOINCREMENT is refused there (v0.16).
        let raw = handle_bytes(&self.arena, self.sql_text);
        let sql_text = trimmed_sql_text::<S::Error>(raw, &self.arena)?;
        // AUTOINCREMENT (v0.16, `sql`): only on the rowid alias.
        #[cfg(feature = "sql")]
        let autoinc =
            crate::sql::parser::has_autoincrement::<S::Error>(sql_text.as_slice(), &self.arena);
        // ... and never on a WITHOUT ROWID table (the pin's
        // "AUTOINCREMENT not allowed on WITHOUT ROWID tables").
        #[cfg(feature = "without_rowid")]
        if autoinc && create_without_rowid(&self.ast) {
            return Err(Error::Schema {
                kind: SchemaKind::AutoincrementWithoutRowid,
            });
        }
        #[cfg(feature = "sql")]
        if autoinc && !create_has_rowid_alias(&self.ast, &self.arena) {
            return Err(Error::Schema {
                kind: SchemaKind::AutoincrementNotIntegerPk,
            });
        }
        #[cfg(feature = "sql")]
        let r = self
            .exec_create(name_b.as_slice(), sql_text.as_slice(), autoinc)
            .await;
        #[cfg(not(feature = "sql"))]
        let r = self
            .exec_create(name_b.as_slice(), sql_text.as_slice())
            .await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                // §7.5.4: a failed write leaves no trace (see
                // `abort_write`).
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    /// `CREATE TABLE ... AS SELECT` (v0.16, `sql`): an existing
    /// name is an error (a no-op under IF NOT EXISTS, the SELECT
    /// not run); otherwise the SELECT's rows are materialised,
    /// the table is created with the derived schema text, and
    /// the rows are stored in result order under rowids 1, 2,
    /// ... with each new column's affinity applied — one atomic
    /// statement.
    #[cfg(feature = "sql")]
    async fn step_create_as(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let Ast::CreateTable {
            name,
            if_not_exists,
            ..
        } = &self.ast
        else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        let taken = self
            .conn
            .catalog
            .taken(&self.conn.catalog_arena, name_b.as_slice());
        if taken == Some(true) {
            return Err(says!(
                self.arena,
                DuplicateIndex,
                "there is already an index named {}",
                Nm(name_b.as_slice())
            ));
        }
        if taken.is_some() {
            if *if_not_exists {
                self.phase = Phase::Done;
                return Ok(Step::Done);
            }
            return Err(
                says!(@at handle_bytes(&self.arena, *name); self.arena, DuplicateTable, "table {} already exists", Nm(as_written(&self.arena, self.sql_text, *name))),
            );
        }
        let r = self.exec_create_as(name_b.as_slice()).await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "sql")]
    async fn exec_create_as(&mut self, name: &[u8]) -> Result<(), S::Error> {
        if matches!(&self.plan, Plan::CreateTableAs { select: None, .. }) {
            // The name was taken at plan time and is free now
            // (another connection's schema change): plan again,
            // as the pin re-prepares on a schema change.
            self.plan = self.conn.plan(&self.arena, &self.ast)?;
        }
        let (select, sql, affs, flex) = match &self.plan {
            Plan::CreateTableAs {
                select: Some(select),
                sql,
                affs,
                flex,
            } => (select.clone(), sql.clone(), affs.clone(), flex.clone()),
            _ => return Err(Error::Unsupported),
        };
        let root = alloc_root!(&mut self.conn.pager);
        btree::create_empty_root(&mut self.conn.pager, root).await?;
        // The held row is the pin's `sqlite3StartTable`'s, which the
        // SELECT sees.
        let row = self.hold_schema_row().await?;
        let rows = self.exec_subplan(&select, &RowData::empty()).await?;
        let mut rowid = 0i64;
        for row in rows.iter() {
            rowid = rowid.checked_add(1).ok_or(Error::Schema {
                kind: SchemaKind::DatatypeMismatch,
            })?;
            let mut rec = AVec::new();
            for (i, (v, a)) in row.iter().zip(affs.iter()).enumerate() {
                rec.push(match v {
                    OwnedValue::Real(_) if flex.as_slice().get(i) == Some(&true) => v.clone(),
                    _ => apply_affinity(v.clone(), *a),
                });
            }
            let bytes = crate::rules::encode_rec(rec.as_slice(), None, None);
            btree::btree_insert(&mut self.conn.pager, root, rowid, bytes.as_slice()).await?;
        }
        self.fill_schema_row(row, b"table", name, name, root, Some(sql.as_slice()))
            .await?;
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// Append one row to `sqlite_schema` (root page 1) with the
    /// next schema rowid.
    async fn insert_schema_row(
        &mut self,
        ty: &[u8],
        name: &[u8],
        tbl_name: &[u8],
        root: u32,
        sql: Option<&[u8]>,
    ) -> Result<(), S::Error> {
        #[cfg(any(feature = "write", feature = "indexes"))]
        if ty != b"index" && ty != b"trigger" {
            let row = self.hold_schema_row().await?;
            return self
                .fill_schema_row(row, ty, name, tbl_name, root, sql)
                .await;
        }
        let rec = schema_record(ty, name, tbl_name, root, sql);
        let pager = &mut self.conn.pager;
        let rowid = schema_rowid(pager).await?;
        btree::btree_insert(pager, 1, rowid, rec.as_slice()).await
    }

    /// Give a new table or view its schema row, five NULLs until
    /// `fill_schema_row`: the pin's `sqlite3StartTable`. The page is
    /// laid out by both writes, so both are made.
    #[cfg(any(feature = "write", feature = "indexes"))]
    async fn hold_schema_row(&mut self) -> Result<i64, S::Error> {
        let pager = &mut self.conn.pager;
        let rowid = schema_rowid(pager).await?;
        btree::btree_insert(pager, 1, rowid, &NO_SCHEMA_ROW).await?;
        Ok(rowid)
    }

    /// Write the schema row `hold_schema_row` made room for (the pin's
    /// `sqlite3EndTable`).
    #[cfg(any(feature = "write", feature = "indexes"))]
    async fn fill_schema_row(
        &mut self,
        rowid: i64,
        ty: &[u8],
        name: &[u8],
        tbl_name: &[u8],
        root: u32,
        sql: Option<&[u8]>,
    ) -> Result<(), S::Error> {
        let rec = schema_record(ty, name, tbl_name, root, sql);
        btree::btree_replace(&mut self.conn.pager, 1, rowid, rec.as_slice()).await
    }

    async fn exec_create(
        &mut self,
        name: &[u8],
        sql_text: &[u8],
        #[cfg(feature = "sql")] autoinc: bool,
    ) -> Result<(), S::Error> {
        let root = alloc_root!(&mut self.conn.pager);
        // A WITHOUT ROWID table's B-tree is an index B-tree (v0.16).
        #[cfg(feature = "without_rowid")]
        if create_without_rowid(&self.ast) {
            btree::create_empty_index_root(&mut self.conn.pager, root).await?;
        } else {
            btree::create_empty_root(&mut self.conn.pager, root).await?;
        }
        #[cfg(not(feature = "without_rowid"))]
        btree::create_empty_root(&mut self.conn.pager, root).await?;
        // Implicit indexes for the table's UNIQUE / PK constraint
        // sets (v0.3), in statement order, exactly as SQLite
        // creates them: while the table's own row is still held.
        #[cfg(feature = "indexes")]
        {
            let row = self.hold_schema_row().await?;
            self.create_auto_indexes(name).await?;
            self.fill_schema_row(row, b"table", name, name, root, Some(sql_text))
                .await?;
        }
        #[cfg(not(feature = "indexes"))]
        self.insert_schema_row(b"table", name, name, root, Some(sql_text))
            .await?;
        // The first AUTOINCREMENT table brings `sqlite_sequence`
        // (v0.16, `sql`): its schema row follows the table's
        // automatic indexes, with the pin's text, as on the pin.
        #[cfg(feature = "sql")]
        if autoinc
            && self
                .conn
                .catalog
                .find(&self.conn.catalog_arena, b"sqlite_sequence")
                .is_none()
        {
            let sroot = alloc_root!(&mut self.conn.pager);
            btree::create_empty_root(&mut self.conn.pager, sroot).await?;
            self.insert_schema_row(
                b"table",
                b"sqlite_sequence",
                b"sqlite_sequence",
                sroot,
                Some(b"CREATE TABLE sqlite_sequence(name,seq)"),
            )
            .await?;
        }
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// Create the implicit index B-trees + schema rows for a new
    /// table's constraint sets (v0.3). The rowid-alias PK set is
    /// skipped — it needs no index.
    #[cfg(feature = "indexes")]
    async fn create_auto_indexes(&mut self, table: &[u8]) -> Result<(), S::Error> {
        // Phase 1: compute the implicit index names from the AST
        // (borrows only the statement; the pager work follows).
        let names: AVec<AVec<u8>> = {
            let Ast::CreateTable {
                columns,
                pk_columns,
                constraint_sets,
                ..
            } = &self.ast
            else {
                unreachable!()
            };
            // Rowid alias determination, mirroring schema.rs.
            let mut alias = false;
            if pk_columns.len() == 1 {
                let target = handle_bytes(&self.arena, pk_columns.as_slice()[0]);
                for c in columns.iter() {
                    if eq_ci(handle_bytes(&self.arena, c.name), target) {
                        let decl = handle_bytes(&self.arena, c.decl);
                        alias = !c.pk_desc && eq_ci(crate::record::decl_token(decl), b"INTEGER");
                    }
                }
            }
            #[cfg(feature = "without_rowid")]
            let wr = create_without_rowid(&self.ast);
            #[cfg(feature = "without_rowid")]
            if wr {
                alias = false;
            }
            let mut out: AVec<AVec<u8>> = AVec::new();
            let mut n = 0usize;
            for set in constraint_sets.iter() {
                if set.primary_key && alias {
                    continue;
                }
                n += 1;
                // A WITHOUT ROWID table's PRIMARY KEY is the table's
                // own tree: numbered, but with no tree or row (v0.16).
                #[cfg(feature = "without_rowid")]
                if set.primary_key && wr {
                    continue;
                }
                let mut auto_name = AVec::new();
                for b in b"sqlite_autoindex_" {
                    auto_name.push(*b);
                }
                for b in table {
                    auto_name.push(*b);
                }
                auto_name.push(b'_');
                crate::record::render_int(n as i64, &mut auto_name);
                out.push(auto_name);
            }
            out
        };
        // Phase 2: one empty index B-tree + schema row per name.
        for auto_name in names.iter() {
            let root = alloc_root!(&mut self.conn.pager);
            btree::create_empty_index_root(&mut self.conn.pager, root).await?;
            self.insert_schema_row(b"index", auto_name.as_slice(), table, root, None)
                .await?;
        }
        Ok(())
    }

    /// `CREATE [UNIQUE] INDEX` (v0.3): allocate the root, write
    /// the schema row, then populate the index from the table's
    /// existing rows. A UNIQUE violation during population fails
    /// the statement (and, per the engine's write-error rule,
    /// rolls the transaction back — the half-built index and its
    /// schema row vanish with it).
    #[cfg(feature = "indexes")]
    async fn step_create_index(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_create_index().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "indexes")]
    async fn exec_create_index(&mut self) -> Result<(), S::Error> {
        let Ast::CreateIndex {
            name,
            table,
            if_not_exists,
            ..
        } = &self.ast
        else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        let table_b = copy_vec(handle_bytes(&self.arena, *table));
        // Index names share the schema namespace with tables and
        // views: a table or view of the name errors even under IF
        // NOT EXISTS, as on the pin (v0.16 fix, ungated: a view's
        // name was free, a table's a silent no-op).
        let taken = self
            .conn
            .catalog
            .taken(&self.conn.catalog_arena, name_b.as_slice());
        if taken == Some(false) {
            return Err(crate::error::named_err!(
                &self.arena,
                DuplicateTable,
                b"there is already a table named ",
                name_b.as_slice()
            ));
        }
        if taken == Some(true) {
            if *if_not_exists {
                return Ok(());
            }
            return Err(crate::error::named_err!(
                &self.arena,
                DuplicateIndex,
                b"index ",
                name_b.as_slice(),
                b" already exists"
            ));
        }
        let raw = handle_bytes(&self.arena, self.sql_text);
        let sql_text = trimmed_sql_text::<S::Error>(raw, &self.arena)?;
        let root = alloc_root!(&mut self.conn.pager);
        btree::create_empty_index_root(&mut self.conn.pager, root).await?;
        self.insert_schema_row(
            b"index",
            name_b.as_slice(),
            table_b.as_slice(),
            root,
            Some(sql_text.as_slice()),
        )
        .await?;
        // Populate from the table's current contents.
        let Plan::CreateIndex {
            table_root,
            rowid_alias,
            ncols,
            defaults,
            cols,
            unique,
            ..
        } = &self.plan
        else {
            unreachable!()
        };
        let (table_root, rowid_alias, ncols, unique) = (*table_root, *rowid_alias, *ncols, *unique);
        let defaults = defaults.clone();
        let cols = cols.clone();
        #[cfg(feature = "query")]
        let gcols = match &self.plan {
            Plan::CreateIndex { gcols, .. } => gcols.clone(),
            _ => None,
        };
        #[cfg(feature = "expr_index")]
        let ext = match &self.plan {
            Plan::CreateIndex { ext, .. } => ext.clone(),
            _ => None,
        };
        // An index on a WITHOUT ROWID table holds the table's key
        // columns (v0.16): lay it out before it is populated.
        #[cfg(feature = "without_rowid")]
        {
            let mut lay = AVec::new();
            for c in cols.iter() {
                lay.push((c.col, c.order()));
            }
            self.conn
                .pager
                .wr
                .add_index(table_root, root, lay.as_slice());
        }
        let unique = self
            .fill_index(
                root,
                table_root,
                cols.as_slice(),
                #[cfg(feature = "expr_index")]
                ext.as_deref(),
                rowid_alias,
                defaults.as_slice(),
                ncols,
                #[cfg(feature = "query")]
                gcols.as_deref(),
                unique,
            )
            .await?;
        if !unique {
            // The pin's message names the key (v0.17, #54).
            #[cfg(feature = "sql")]
            {
                let mut kc = AVec::new();
                for c in cols.iter() {
                    kc.push(c.col);
                }
                return Err(self.conn.new_index_failed(
                    &self.arena,
                    table_root,
                    name_b.as_slice(),
                    kc.as_slice(),
                ));
            }
            #[cfg(not(feature = "sql"))]
            return Err(Error::Schema {
                kind: SchemaKind::UniqueViolation,
            });
        }
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// Fill the empty index rooted at `root` from the table rooted at
    /// `table_root`, in key order as the pin does. `false` when it is to
    /// be `unique` and two rows agree on its key.
    #[cfg(feature = "indexes")]
    #[allow(clippy::too_many_arguments)]
    async fn fill_index(
        &mut self,
        root: u32,
        table_root: u32,
        cols: &[IdxColPlan],
        #[cfg(feature = "expr_index")] ext: Option<&xindex::IdxExt>,
        rowid_alias: Option<usize>,
        defaults: &[OwnedValue],
        ncols: usize,
        #[cfg(feature = "query")] gcols: Option<&crate::rules::GenCols>,
        unique: bool,
    ) -> Result<bool, S::Error> {
        let mut desc = AVec::new();
        for c in cols {
            desc.push(c.order());
        }
        // Past this the table is read again (see `Sorter`).
        let cap = if cfg!(feature = "std") {
            1 << 26
        } else {
            self.conn.cfg.stmt_max
        };
        let mut sorter = btree::Sorter::new(&self.conn.pager, root, desc.as_slice(), cap);
        loop {
            let mut cursor = ScanCursor::new(table_root);
            let mut buf = AVec::new();
            while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let Some(key) = index_key_for_row(
                    cols,
                    #[cfg(feature = "expr_index")]
                    ext,
                    rowid_alias,
                    defaults,
                    buf.as_slice(),
                    ncols,
                    rowid,
                    #[cfg(feature = "query")]
                    gcols,
                    #[cfg(feature = "expr_index")]
                    Some(&self.conn.env),
                )?
                else {
                    continue;
                };
                let payload = encode_index_payload(key.as_slice(), rowid);
                sorter.add(&self.conn.pager, payload.as_slice())?;
            }
            match sorter
                .store(&mut self.conn.pager, unique.then_some(cols.len()))
                .await?
            {
                Some(false) => {}
                done => return Ok(done.is_some()),
            }
        }
    }

    /// `DROP INDEX` (v0.3): free every page of the index B-tree
    /// (pages + overflow chains) to the freelist, then remove its
    /// schema row.
    #[cfg(feature = "indexes")]
    async fn step_drop_index(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_drop_index().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "indexes")]
    async fn exec_drop_index(&mut self) -> Result<(), S::Error> {
        let Plan::DropIndex { root } = &self.plan else {
            unreachable!()
        };
        let Some(root) = *root else {
            return Ok(()); // IF EXISTS no-op
        };
        let Ast::DropIndex { name, .. } = &self.ast else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        // Locate the schema row (its rowid keys the removal).
        let mut cursor = ScanCursor::new(1);
        let mut buf = AVec::new();
        let mut schema_rowid = None;
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
            if values.len() >= 2
                && matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"index"))
                && let Value::Text(n) = &values.as_slice()[1]
                && eq_ci(n, name_b.as_slice())
            {
                schema_rowid = Some((rowid, copy_vec(n)));
                break;
            }
        }
        let Some((schema_rowid, stored)) = schema_rowid else {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownIndex,
            });
        };
        // The pin's order: the schema row, the statistics, the tree (in
        // an auto-vacuum file the largest root then moves into its slot).
        btree::btree_delete(&mut self.conn.pager, 1, schema_rowid).await?;
        self.clear_stat_rows(1, stored.as_slice()).await?;
        self.drop_root(root).await?;
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// Whether this statement carries a v0.7 `RETURNING` clause
    /// with at least one result expression.
    #[cfg(feature = "sql")]
    fn has_returning(&self) -> bool {
        match &self.plan {
            Plan::Insert { returning, .. } => !returning.is_empty(),
            Plan::Update { returning, .. } => !returning.is_empty(),
            Plan::Delete { returning, .. } => !returning.is_empty(),
            #[cfg(feature = "triggers")]
            Plan::Instead(ip) => ip.has_returning(),
            _ => false,
        }
    }

    /// `serve_returning`, and after the last row an autocommit
    /// write's deferred foreign-key violations (v0.16,
    /// `foreign_keys`): the pin checks them when the statement
    /// halts, after its RETURNING rows (its immediate ones before).
    #[cfg(feature = "sql")]
    async fn serve_returning_fk(&mut self) -> Result<Step, S::Error> {
        let step = self.serve_returning();
        #[cfg(feature = "foreign_keys")]
        if step == Step::Done && core::mem::take(&mut self.conn.fk.late) {
            // (Its changes, counted when it ran, do not count.)
            let env = &self.conn.env;
            let n = env.changes.get();
            env.total_changes
                .set(env.total_changes.get().saturating_sub(n));
            env.finish(false);
            let _ = self.conn.pager.rollback().await;
            self.conn.explicit_txn = false;
            return Err(Error::Schema {
                kind: SchemaKind::ForeignKeyViolation,
            });
        }
        Ok(step)
    }

    /// Serve one buffered RETURNING row (v0.7), query-style.
    #[cfg(feature = "sql")]
    fn serve_returning(&mut self) -> Step {
        if self.ret_pos >= self.ret_rows.len() {
            self.phase = Phase::Done;
            self.current_rowid = None;
            return Step::Done;
        }
        self.current = self.ret_rows.as_slice()[self.ret_pos].clone();
        self.current_rowid = self.ret_rowids.as_slice()[self.ret_pos];
        self.ret_pos += 1;
        self.phase = Phase::Running;
        Step::Row
    }

    /// Evaluate RETURNING expressions for one affected row
    /// (v0.7): subqueries execute against the row at hand via
    /// the v0.6 substitution path, exactly as in a SELECT list.
    ///
    /// v0.16 review fix: the pin runs RETURNING after each row's
    /// change, as a trigger program, so its subqueries see the
    /// table as changed so far and are never hoisted across rows:
    /// each row evaluates them afresh (`hoist` is set aside
    /// meanwhile). A shared CTE materialization is still computed
    /// once per statement, as on the pin (its `OP_Once` holds
    /// across the rows). So is an uncorrelated subquery that does
    /// not read the written table (v0.16 review fix, `triggers` /
    /// `foreign_keys`: the pin computes it once, when a row first
    /// reaches it, so the later writes of triggers or foreign-key
    /// actions to its tables do not show — `ret_hoist`).
    #[cfg(feature = "sql")]
    async fn eval_returning(
        &mut self,
        exprs: &[RExpr],
        rd: &RowData,
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let hoist = core::mem::take(&mut self.hoist);
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        {
            self.hoist = core::mem::take(&mut self.ret_hoist);
        }
        let mut out = AVec::new();
        let mut r = Ok(());
        for e in exprs {
            match self.eval_row_sub(e, rd).await {
                Ok(v) => out.push(v),
                Err(err) => {
                    r = Err(err);
                    break;
                }
            }
        }
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        {
            let root = match &self.plan {
                Plan::Insert { root, .. }
                | Plan::Update { root, .. }
                | Plan::Delete { root, .. } => Some(*root),
                // (A virtual table's sources have root 0.)
                #[cfg(feature = "vtab")]
                Plan::Vtab(_) => Some(0),
                _ => None,
            };
            let mut per_row = AVec::new();
            if let Some(root) = root {
                for e in exprs {
                    crate::query::subs_reading(e, root, &mut per_row);
                }
            }
            // (A view written through INSTEAD OF triggers has no
            // root: its RETURNING subqueries are all cached.)
            let cached = core::mem::take(&mut self.hoist);
            let mut kept = AVec::new();
            for (k, v) in cached.iter() {
                if !per_row.iter().any(|p| *p == k.0) {
                    kept.push((*k, v.clone()));
                }
            }
            self.ret_hoist = kept;
        }
        self.hoist = hoist;
        r.map(|()| out)
    }

    /// Delete one row and every index entry it owns (v0.7):
    /// the shared tail of OR REPLACE and upsert conflict
    /// handling. A rowid that is already gone is a no-op.
    #[cfg(feature = "foreign_keys")]
    async fn delete_row_completely(
        &mut self,
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: &[OwnedValue],
        rowid: i64,
        whole: bool,
    ) -> Result<(), S::Error> {
        // v0.16 (`foreign_keys`): a REPLACE victim's keys, as a
        // DELETE's (the pin deletes it through `GenerateRowDelete`).
        let fk_main = match self.fk_del.clone() {
            Some(d) => self.fk.replace(d),
            None => self.fk.clone(),
        };
        let r = self
            .delete_victim(root, rowid_alias, ncols, defaults, rowid, whole)
            .await;
        self.fk = fk_main;
        r
    }

    /// `delete_row_completely` with the victim's foreign keys
    /// (v0.16, `foreign_keys`).
    #[cfg(feature = "foreign_keys")]
    async fn delete_victim(
        &mut self,
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: &[OwnedValue],
        rowid: i64,
        whole: bool,
    ) -> Result<(), S::Error> {
        let fk_old = if self.fk_active() {
            let Some(r) = self.reload_write_row(root, ncols, defaults, rowid).await? else {
                return Ok(());
            };
            let affs = self.plan_affs();
            let lrow = self.fk_row(r.rec.as_slice(), rowid, affs.as_slice());
            self.fk_old_row(lrow.as_slice(), rowid, None).await?;
            Some(lrow)
        } else {
            None
        };
        self.delete_row_raw(root, rowid_alias, ncols, defaults, rowid, whole)
            .await?;
        if let Some(lrow) = &fk_old {
            self.fk_actions(lrow.as_slice(), None, None).await?;
        }
        Ok(())
    }

    // The row deletion itself: `delete_row_completely` without
    // `foreign_keys` (as it always was), its `delete_row_raw` with.
    row_delete_fn!(
        #[cfg(feature = "foreign_keys")]
        delete_row_raw
    );
    row_delete_fn!(
        #[cfg(all(feature = "sql", not(feature = "foreign_keys")))]
        delete_row_completely
    );

    /// The Stage 3 probe (ADR 0005, unit `s3_probe`; build-only,
    /// never run): B-tree writes stay async in Stage 3, so the VM's
    /// write opcodes (Insert, Delete, NewRowid, IdxInsert, IdxDelete)
    /// still call today's B-tree write primitives. The probe cuts the
    /// write executors that call them today, so this keeps every
    /// primitive they call reachable (its operands read from the
    /// statement, so LTO cannot fold it away): only the executors'
    /// own row loops are measured as deletable. Its glue (a few
    /// hundred bytes) stays in the probe, a pessimistic error.
    #[cfg(all(feature = "vm", any(hipp_s3_probe, hipp_s3_probe = "writes")))]
    async fn s3_write_primitives(&mut self) -> Result<Step, S::Error> {
        let root = self.conn.cfg.cache_pages as u32;
        let rec = copy_vec(handle_bytes(&self.arena, self.sql_text));
        let pager = &mut self.conn.pager;
        let rowid = btree::new_rowid(pager, root).await?;
        btree::btree_insert(pager, root, rowid, rec.as_slice()).await?;
        #[cfg(feature = "wal")]
        btree::btree_overwrite(pager, root, rowid, rec.as_slice()).await?;
        btree::btree_delete(pager, root, rowid).await?;
        #[cfg(feature = "indexes")]
        {
            let desc = [crate::record::KeyOrder::default()];
            btree::index_insert(pager, root, rec.as_slice(), &desc).await?;
            btree::index_delete(pager, root, rec.as_slice(), &desc).await?;
        }
        Err(Error::VmFallback)
    }

    async fn step_insert(&mut self) -> Result<Step, S::Error> {
        // The Stage 3 probe (ADR 0005, unit `s3_probe`; build-only,
        // never run: `cargo xtask flip-probe --s3`): with writes compiled to
        // VM programs, today's INSERT executor (VALUES, SELECT, upsert,
        // RETURNING, OR-conflict handling, its trigger and FK firing) is cut off here,
        // so LTO drops what only it reaches (DDL keeps what it calls);
        // the B-tree write primitives a VM write opcode calls stay
        // (`s3_write_primitives`).
        #[cfg(all(feature = "vm", any(hipp_s3_probe, hipp_s3_probe = "writes")))]
        return self.s3_write_primitives().await;
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        #[cfg(feature = "sql")]
        if self.has_returning() && !self.ret_loaded {
            match self.exec_insert().await {
                Ok(()) => {
                    self.ret_loaded = true;
                    self.ret_pos = 0;
                }
                Err(e) => return Err(self.write_failed(e).await),
            }
        }
        #[cfg(feature = "sql")]
        if self.has_returning() {
            return self.serve_returning_fk().await;
        }
        let r = self.exec_insert().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            // Same abort rule as CREATE (see step_create), but for
            // OR FAIL (`write_failed`).
            #[cfg(feature = "write")]
            Err(e) => Err(self.write_failed(e).await),
            // No OR FAIL without v0.5 / v0.7: the abort rule alone
            // (inline, as the tiny profile has always built it).
            #[cfg(not(feature = "write"))]
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    /// The end of an INSERT / UPDATE that failed with `e`: the
    /// transaction is rolled back (the abort rule of
    /// `step_create`) — except that under OR FAIL a constraint
    /// violation keeps the rows the statement already changed, as
    /// on the pin (v0.16 review fix, ungated: hipp treated FAIL as
    /// ABORT, so `INSERT OR FAIL INTO t VALUES (2,'b'), (3,'a')`
    /// over a UNIQUE 'a' lost row 2). Conflicts are found before a
    /// row is written, so no partial row is kept. In autocommit the
    /// kept rows are committed; an explicit transaction stays open.
    /// `changes()` counts the kept rows.
    /// (OR FAIL parses only with UPDATE (v0.5) / INSERT OR (v0.7).)
    #[cfg(feature = "write")]
    async fn write_failed(
        &mut self,
        #[allow(unused_mut)] mut e: Error<S::Error>,
    ) -> Error<S::Error> {
        // (The statement kept what it wrote: `exec_fts5_write`.)
        #[cfg(feature = "fts5")]
        if self.fts_kept {
            self.conn.env.finish(false);
            return e;
        }
        #[cfg(feature = "triggers")]
        if self.trigger_failed(&mut e).await {
            return e;
        }
        let conflict = match &self.plan {
            Plan::Insert { conflict, .. } | Plan::Update { conflict, .. } => *conflict,
            #[cfg(any(feature = "rtree", feature = "fts5"))]
            Plan::Vtab(p) => match &**p {
                #[cfg(feature = "rtree")]
                vtab::VtPlan::Write(w) => w.conflict,
                // An fts5 write's OR clause (v0.17 review fix: OR FAIL
                // and OR ROLLBACK acted as ABORT).
                #[cfg(feature = "fts5")]
                vtab::VtPlan::Fts5Write(w) => w.conflict,
                _ => ConflictAction::Abort,
            },
            _ => ConflictAction::Abort,
        };
        // v0.16: the failing constraint's own action, when it has one.
        #[cfg(feature = "sql")]
        let conflict = self.fail_act.get().unwrap_or(conflict);
        match self.fail_in_place(conflict, &e).await {
            Ok(true) => return e,
            Ok(false) => {}
            Err(ce) => return ce,
        }
        #[cfg(feature = "sql")]
        self.conn.env.finish(false);
        abort_write!(self, &e);
        e
    }

    /// The OR FAIL half of `write_failed` (v0.5+): whether the
    /// statement's changes were kept (committed in autocommit), or
    /// the commit's own error (the transaction then rolled back).
    #[cfg(feature = "write")]
    async fn fail_in_place(
        &mut self,
        conflict: ConflictAction,
        e: &Error<S::Error>,
    ) -> core::result::Result<bool, Error<S::Error>> {
        let keep = conflict == ConflictAction::Fail
            && (matches!(
                e,
                Error::Schema {
                    kind: SchemaKind::UniqueViolation
                        | SchemaKind::DuplicateRowid
                        | SchemaKind::NotNullViolation
                        | SchemaKind::CheckViolation
                }
            ) || {
                // An R*Tree's constraint (v0.16, `rtree`).
                #[cfg(feature = "rtree")]
                {
                    matches!(
                        e,
                        Error::Schema {
                            kind: SchemaKind::RtreeConstraint
                        }
                    )
                }
                #[cfg(not(feature = "rtree"))]
                {
                    false
                }
            });
        if keep {
            // v0.16 (`foreign_keys`): an action program's failure
            // aborts the statement whatever its clause says; and the
            // pin's OR FAIL halt still checks the statement's
            // foreign-key violations (in autocommit the
            // transaction's too), undoing it when there are any.
            #[cfg(feature = "foreign_keys")]
            {
                if self.conn.fk.abort {
                    return Ok(false);
                }
                if let Err(fe) = self.fk_end() {
                    self.conn.env.finish(false);
                    abort_write!(self, &fe);
                    return Err(fe);
                }
            }
            let committed = if self.conn.explicit_txn {
                Ok(())
            } else {
                auto_commit_all!(self.conn)
            };
            return match committed {
                Ok(()) => {
                    // A failed statement of a trigger program counts
                    // nothing (the pin's count is taken when a
                    // program's statement completes).
                    #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
                    let kept = !self.conn.in_program();
                    #[cfg(not(any(feature = "triggers", feature = "foreign_keys")))]
                    let kept = true;
                    #[cfg(feature = "sql")]
                    self.conn.env.finish(kept);
                    let _ = kept;
                    #[cfg(feature = "sql")]
                    self.keep_stmt();
                    Ok(true)
                }
                Err(ce) => {
                    #[cfg(feature = "sql")]
                    self.conn.env.finish(false);
                    abort_write!(self, &ce);
                    Err(ce)
                }
            };
        }
        Ok(false)
    }

    /// `abort_write!`'s work, once for its many callers.
    #[cfg(feature = "sql")]
    async fn abort_stmt(&mut self, e: &Error<S::Error>) {
        // A statement of a trigger program (v0.16, `triggers`) undoes
        // nothing itself: the statement that fired the trigger does,
        // as the failure's resolution says (`session::trigger`).
        // (A foreign-key action program's statements likewise.)
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        if self.conn.in_program() {
            return;
        }
        if !self.stmt_rollback(e).await {
            let _ = self.conn.pager.rollback().await;
            self.conn.explicit_txn = false;
        }
    }

    async fn exec_insert(&mut self) -> Result<(), S::Error> {
        #[cfg(feature = "sql")]
        self.conn.env.pending.set(0);
        #[cfg(feature = "triggers")]
        self.load_triggers()?;
        // A copy between tables of one shape makes no rows (`session::xfer`).
        #[cfg(all(feature = "sql", feature = "indexes"))]
        let copy = self.conn.copy_plan(&self.ast, &self.plan, &self.arena);
        #[cfg(all(feature = "triggers", feature = "indexes"))]
        let copy = copy.filter(|_| !self.insert_fires());
        #[cfg(feature = "foreign_keys")]
        {
            let multi = self.insert_multi();
            let r = self.fk_load(fkey::Event::Insert, multi);
            let free = self.conn.fk_free(&self.plan);
            #[cfg(feature = "triggers")]
            let free = free && !self.insert_fires();
            if free || copy.as_ref().is_some_and(|x| !x.empty) {
                self.fk = None;
            } else {
                r?;
            }
        }
        #[cfg(feature = "sql")]
        self.autoinc_begin().await?;
        // v0.16: VALUES rows that read last_insert_rowid() evaluate
        // one at a time, each just before its own insert — on the
        // pin each row sees the rowid the row before it inserted.
        // (v0.16 review fix, `triggers`: not when the target has
        // INSERT triggers — the pin then computes every VALUES row
        // into a temporary table first, so a RAISE(FAIL) in a later
        // row of a trigger program's INSERT keeps none.)
        #[cfg(feature = "triggers")]
        let staged = self.fires(
            crate::sql::ast::TrigTime::Before,
            crate::sql::ast::TrigEvent::Insert,
        ) || self.fires(
            crate::sql::ast::TrigTime::After,
            crate::sql::ast::TrigEvent::Insert,
        );
        #[cfg(all(feature = "sql", not(feature = "triggers")))]
        let staged = false;
        #[cfg(feature = "sql")]
        {
            #[cfg(feature = "indexes")]
            let copied = self.transfer(copy).await?;
            #[cfg(not(feature = "indexes"))]
            let copied = false;
            let mut src = self.insert_rows(staged);
            while !copied && let Some(values) = self.insert_next(&mut src).await? {
                self.exec_insert_row(values).await?;
            }
            self.autoinc_end().await?;
            // The rows a trigger program's INSERT ... SELECT streamed
            // before its SELECT failed stay (`insert_prefix`).
            #[cfg(feature = "triggers")]
            if let Some(e) = src.failed {
                return Err(self.failed_part_way(e));
            }
        }
        #[cfg(not(feature = "sql"))]
        let rows = self.insert_source_rows().await?;
        #[cfg(not(feature = "sql"))]
        for values in rows.iter() {
            self.exec_insert_row(values.clone()).await?;
        }
        #[cfg(feature = "foreign_keys")]
        self.fk_end_commit().await?;
        #[cfg(not(feature = "foreign_keys"))]
        if !self.conn.explicit_txn {
            auto_commit_all!(self.conn)?;
        }
        #[cfg(feature = "sql")]
        self.conn.env.finish(true);
        Ok(())
    }

    /// Read the target's `sqlite_sequence` row when the INSERT's
    /// table is AUTOINCREMENT (v0.16, `sql`; see `Autoinc`).
    #[cfg(feature = "sql")]
    async fn autoinc_begin(&mut self) -> Result<(), S::Error> {
        self.autoinc = None;
        let name = match &self.plan {
            Plan::Insert {
                autoinc: Some(n), ..
            } => n.clone(),
            _ => return Ok(()),
        };
        let seq_root = self
            .conn
            .catalog
            .find(&self.conn.catalog_arena, b"sqlite_sequence")
            .ok_or(Error::Schema {
                kind: SchemaKind::UnknownTable,
            })?
            .root;
        let mut ai = Autoinc {
            name,
            seq_root,
            seq_rowid: None,
            counter: 0,
            orig: None,
        };
        let mut cursor = ScanCursor::new(seq_root);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 2)?;
            if !matches!(values.as_slice().first(), Some(Value::Text(n)) if *n == ai.name.as_slice())
            {
                continue;
            }
            let seq = values
                .as_slice()
                .get(1)
                .map(|v| OwnedValue::from_value(*v))
                .unwrap_or(OwnedValue::Null);
            ai.counter = match crate::query::cast_value(&seq, crate::record::Affinity::Integer) {
                OwnedValue::Integer(i) => i,
                _ => 0,
            };
            ai.seq_rowid = Some(rowid);
            ai.orig = Some(ai.counter);
            break;
        }
        self.autoinc = Some(ai);
        Ok(())
    }

    /// Write the AUTOINCREMENT counter back to `sqlite_sequence`
    /// at the end of a successful INSERT (v0.16, `sql`): a new row
    /// (next rowid) when the table had none, else its row rewritten
    /// in place when the counter grew.
    #[cfg(feature = "sql")]
    async fn autoinc_end(&mut self) -> Result<(), S::Error> {
        let Some(ai) = self.autoinc.take() else {
            return Ok(());
        };
        if ai.orig.is_some_and(|o| ai.counter <= o) {
            return Ok(());
        }
        let pager = &mut self.conn.pager;
        let rowid = match ai.seq_rowid {
            Some(r) => r,
            None => btree::new_rowid(pager, ai.seq_root).await?,
        };
        let mut vals: AVec<Value<'_>> = AVec::new();
        vals.push(Value::Text(ai.name.as_slice()));
        vals.push(Value::Integer(ai.counter));
        let mut rec = AVec::new();
        encode_record(vals.as_slice(), &mut rec);
        btree::btree_replace(pager, ai.seq_root, rowid, rec.as_slice()).await
    }

    /// Every row an INSERT without `sql` inserts, as raw value rows
    /// parallel to the plan's `targets`: folded at plan time.
    #[cfg(not(feature = "sql"))]
    async fn insert_source_rows(&mut self) -> Result<AVec<AVec<OwnedValue>>, S::Error> {
        match &self.plan {
            Plan::Insert { rows_v, .. } => Ok(rows_v.clone()),
            _ => unreachable!(),
        }
    }

    async fn exec_insert_row(&mut self, values: AVec<OwnedValue>) -> Result<(), S::Error> {
        let Plan::Insert {
            rowid_alias,
            cols,
            targets,
            ..
        } = &self.plan
        else {
            unreachable!()
        };
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        let ncols = cols.len();
        // This row's defaults: a connection-state DEFAULT is
        // evaluated now, for this row (v0.16 review fix, `sql`).
        #[cfg(feature = "sql")]
        let row_defaults: AVec<OwnedValue> = {
            let mut out = AVec::new();
            for c in cols.iter() {
                out.push(match &c.per_row {
                    Some((r, crow)) => {
                        crate::rules::eval_prepared_default::<S::Error>(
                            r,
                            crow,
                            Some(&self.conn.env),
                        )?
                        .0
                    }
                    None => c.default.clone(),
                });
            }
            out
        };
        let mut row: AVec<OwnedValue> = AVec::new();
        // An omitted column's default is a stored value like any
        // other: the column's affinity applies (v0.10; the pin
        // stores DEFAULT '7' in an INT column as the integer 7).
        #[cfg(feature = "sql")]
        for (c, d) in cols.iter().zip(row_defaults.iter()) {
            row.push(apply_affinity(d.clone(), c.affinity));
        }
        #[cfg(not(feature = "sql"))]
        for c in cols.iter() {
            row.push(apply_affinity(c.default.clone(), c.affinity));
        }
        let mut explicit_rowid: Option<i64> = None;
        // The new row's values that have the JSON subtype.
        #[cfg(feature = "query")]
        #[cfg_attr(not(feature = "json"), allow(unused_mut))]
        let mut subs = crate::query::Subs::default();
        #[cfg(feature = "json")]
        for (i, c) in cols.iter().enumerate() {
            subs.set(i, c.json);
        }
        #[cfg(feature = "json")]
        let marked = match &self.plan {
            Plan::Insert { marked, .. } => marked,
            _ => unreachable!(),
        };
        #[cfg(feature = "json")]
        let mut marks = (0..).map(|k| marked.has(k));
        for (target, v) in targets.iter().zip(values.iter()) {
            #[cfg_attr(not(feature = "json"), allow(unused_mut))]
            let mut v = v.clone();
            #[cfg(feature = "json")]
            let sub = marks.next() == Some(true) && crate::jsub::unmark(&mut v);
            let i = match target {
                Target::Rowid => None,
                Target::Col(i) if Some(*i) == *rowid_alias => None,
                Target::Col(i) => Some(*i),
            };
            match i {
                // The rowid (or its alias, whose record field
                // stays NULL): the pin's MustBeInt — NUMERIC
                // affinity, then a lossless integer (v0.16: `'8'`,
                // `9.0` and `' 10 '` are rowids 8, 9, 10; they
                // used to be a datatype mismatch). NULL assigns.
                None => match apply_affinity(v, crate::record::Affinity::Integer) {
                    OwnedValue::Integer(x) => explicit_rowid = Some(x),
                    OwnedValue::Null => {}
                    _ => {
                        return Err(Error::Schema {
                            kind: SchemaKind::DatatypeMismatch,
                        });
                    }
                },
                Some(i) => {
                    // (A NULL may yet take the default: OR REPLACE.)
                    #[cfg(feature = "json")]
                    subs.set(
                        i,
                        sub || matches!(v, OwnedValue::Null) && cols.as_slice()[i].json,
                    );
                    row.as_mut_slice()[i] = apply_affinity(v, cols.as_slice()[i].affinity);
                }
            }
        }
        // BEFORE INSERT triggers see the row with its generated
        // columns, and rowid -1 while it is still to be chosen; the
        // rowid is chosen (and the constraints checked) after them.
        #[cfg(feature = "triggers")]
        if self.fires(
            crate::sql::ast::TrigTime::Before,
            crate::sql::ast::TrigEvent::Insert,
        ) {
            let mut nrow = row.clone();
            let nrowid = explicit_rowid.unwrap_or(-1);
            #[allow(unused_mut)]
            let mut before = subs.clone();
            if let Some(g) = self.plan_rules().and_then(|r| r.gcols) {
                g.fill_subs::<S::Error>(nrow.as_mut_slice(), nrowid, false, &mut before)?;
            }
            self.subs = before;
            if !self
                .fire(
                    crate::sql::ast::TrigTime::Before,
                    crate::sql::ast::TrigEvent::Insert,
                    None,
                    None,
                    Some((nrow.as_slice(), nrowid)),
                )
                .await?
            {
                return Ok(());
            }
        }
        let Plan::Insert {
            root,
            rowid_alias,
            cols,
            ..
        } = &self.plan
        else {
            unreachable!()
        };
        let rowid = {
            let pager = &mut self.conn.pager;
            match explicit_rowid {
                Some(r) => r,
                #[cfg(feature = "sql")]
                None if self.autoinc.is_some() => {
                    // AUTOINCREMENT: one past both the largest rowid
                    // and the largest ever handed out; nothing past
                    // i64::MAX ("database or disk is full").
                    let max = btree::seek_max_rowid(pager, *root).await?;
                    let counter = self.autoinc.as_ref().map_or(0, |a| a.counter);
                    let full = Error::Schema {
                        kind: SchemaKind::DatabaseFull,
                    };
                    let next = match max {
                        Some(m) => m.checked_add(1).ok_or(full)?,
                        None => 1,
                    };
                    next.max(counter.checked_add(1).ok_or(Error::Schema {
                        kind: SchemaKind::DatabaseFull,
                    })?)
                }
                #[cfg(feature = "sql")]
                None => match self.kept.pop() {
                    Some(r) => r,
                    None => btree::new_rowid(pager, *root).await?,
                },
                #[cfg(not(feature = "sql"))]
                None => match btree::seek_max_rowid(pager, *root).await? {
                    Some(m) => m.checked_add(1).ok_or(Error::Schema {
                        kind: SchemaKind::DatatypeMismatch,
                    })?,
                    None => 1,
                },
            }
        };
        #[cfg(feature = "sql")]
        if let Some(ai) = self.autoinc.as_mut() {
            ai.counter = ai.counter.max(rowid);
        }
        // v0.10 NOT NULL: the proposed row is resolved under
        // the statement's conflict action before any uniqueness
        // check (the pin's order) — and, for an upsert, before
        // arbitration: a violating proposal under OR IGNORE is
        // skipped wholesale (its DO UPDATE never runs), under OR
        // REPLACE it is substituted and then arbitrated. v0.16:
        // after the rowid is known (generated columns and CHECK
        // constraints read it), and with the table's rules —
        // generated columns, STRICT types, CHECK — in the pin's
        // order (see `rules`).
        {
            let action = match &self.plan {
                Plan::Insert { conflict, .. } => *conflict,
                _ => unreachable!(),
            };
            let mut nn_flags = AVec::new();
            let mut nn_defaults = AVec::new();
            let mut nn_affs = AVec::new();
            #[cfg(feature = "sql")]
            let mut acts = AVec::new();
            #[cfg(feature = "sql")]
            for c in cols.iter() {
                acts.push(c.nn_act);
            }
            #[cfg(feature = "sql")]
            let nn = NnActs {
                acts: acts.as_slice(),
                failed: &self.fail_act,
            };
            #[cfg(feature = "sql")]
            for (c, d) in cols.iter().zip(row_defaults.iter()) {
                nn_flags.push(c.not_null);
                nn_defaults.push(d.clone());
                nn_affs.push(c.affinity);
            }
            #[cfg(not(feature = "sql"))]
            for c in cols.iter() {
                nn_flags.push(c.not_null);
                nn_defaults.push(c.default.clone());
                nn_affs.push(c.affinity);
            }
            #[cfg(feature = "query")]
            let proceed = match &self.plan {
                Plan::Insert { rules: Some(r), .. } => r.resolve::<S::Error>(
                    row.as_mut_slice(),
                    &mut subs,
                    rowid,
                    nn_flags.as_slice(),
                    nn_defaults.as_slice(),
                    nn_affs.as_slice(),
                    *rowid_alias,
                    action,
                    #[cfg(feature = "sql")]
                    nn,
                    None,
                    Some(&self.conn.env),
                ),
                _ => resolve_not_null::<S::Error>(
                    row.as_mut_slice(),
                    nn_flags.as_slice(),
                    nn_defaults.as_slice(),
                    nn_affs.as_slice(),
                    *rowid_alias,
                    action,
                    #[cfg(feature = "sql")]
                    nn,
                ),
            };
            // The pin's message names the column (v0.17, #54).
            #[cfg(feature = "sql")]
            let proceed = match proceed {
                Err(Error::Schema {
                    kind: SchemaKind::NotNullViolation,
                }) => {
                    return Err(
                        match errname::not_null_column(
                            row.as_slice(),
                            nn_flags.as_slice(),
                            nn_defaults.as_slice(),
                            *rowid_alias,
                            acts.as_slice(),
                            action,
                        ) {
                            Some(i) => self.conn.not_null_failed(&self.arena, *root, i),
                            None => Error::Schema {
                                kind: SchemaKind::NotNullViolation,
                            },
                        },
                    );
                }
                r => r?,
            };
            #[cfg(all(feature = "query", not(feature = "sql")))]
            let proceed = proceed?;
            #[cfg(not(feature = "query"))]
            let proceed = resolve_not_null::<S::Error>(
                row.as_mut_slice(),
                nn_flags.as_slice(),
                nn_defaults.as_slice(),
                nn_affs.as_slice(),
                *rowid_alias,
                action,
            )?;
            if !proceed {
                return Ok(()); // OR IGNORE: skip this row.
            }
        }
        #[cfg(feature = "sql")]
        {
            self.subs = subs;
        }
        // v0.7: a non-default conflict clause or an upsert clause
        // routes the row through the conflict-aware path, which
        // finds the conflicting rows first and then replaces,
        // skips, or updates instead of failing.
        #[cfg(feature = "sql")]
        {
            // v0.16: so does a constraint whose own clause resolves
            // it other than ABORT.
            let routed = match &self.plan {
                Plan::Insert {
                    conflict,
                    upsert,
                    ipk_act,
                    ..
                } => {
                    !conflict.aborts() || upsert.is_some() || *ipk_act != ConflictAction::Abort || {
                        #[cfg(feature = "indexes")]
                        let other = indexes
                            .iter()
                            .any(|ix| ix.unique && ix.act != ConflictAction::Abort);
                        #[cfg(not(feature = "indexes"))]
                        let other = false;
                        other
                    }
                }
                _ => unreachable!(),
            };
            if routed {
                return self.exec_insert_row_v07(row, rowid).await;
            }
        }
        #[cfg(feature = "query")]
        let virt: Option<AVec<bool>> = match &self.plan {
            Plan::Insert { rules: Some(r), .. } => r.virt().map(|m| {
                let mut v = AVec::new();
                v.extend_from_slice(m);
                v
            }),
            _ => None,
        };
        #[cfg(feature = "foreign_keys")]
        let fk_affs = ins_affs(cols.as_slice());
        let pager = &mut self.conn.pager;
        let mut vals: AVec<Value<'_>> = AVec::new();
        for (i, v) in row.iter().enumerate() {
            // A VIRTUAL generated column is not stored (v0.16).
            #[cfg(feature = "query")]
            if virt
                .as_ref()
                .is_some_and(|m| m.as_slice().get(i).copied().unwrap_or(false))
            {
                continue;
            }
            if Some(i) == *rowid_alias {
                vals.push(Value::Null);
            } else {
                vals.push(v.as_value());
            }
        }
        let _ = ncols;
        // v0.3 index work, part 1: UNIQUE pre-checks against the
        // row's keys (a key containing NULL never conflicts).
        #[cfg(feature = "indexes")]
        let mut pending_keys: AVec<(u32, AVec<crate::record::KeyOrder>, AVec<OwnedValue>)> =
            AVec::new();
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            let Some(key) = ix_key::<S::Error>(
                ix,
                row.as_slice(),
                rowid,
                *rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            if ix.unique
                && key_has_no_null(key.as_slice())
                && btree::index_first_with_prefix(
                    pager,
                    ix.root,
                    ix.desc.as_slice(),
                    key.as_slice(),
                )
                .await?
                .is_some()
            {
                #[cfg(feature = "sql")]
                return Err(self.conn.unique_failed(
                    &self.arena,
                    ix.root,
                    SchemaKind::UniqueViolation,
                ));
                #[cfg(not(feature = "sql"))]
                return Err(Error::Schema {
                    kind: SchemaKind::UniqueViolation,
                });
            }
            pending_keys.push((ix.root, ix.desc.clone(), key));
        }
        let mut rec = AVec::new();
        encode_record(vals.as_slice(), &mut rec);
        // v0.16 (`foreign_keys`): the row's keys, after its other
        // constraints and before it is stored (the pin's order).
        #[cfg(feature = "foreign_keys")]
        let (pager, root) = {
            let root = *root;
            drop(vals);
            if self.fk_active() {
                // The pin finds a rowid conflict among the row's
                // constraints, before its keys: a single-row INSERT
                // halts on a violated key at once, so the conflict
                // must win (v0.16 review fix — OR ROLLBACK then ends
                // the transaction).
                if btree::seek_rowid(&mut self.conn.pager, root, rowid)
                    .await?
                    .is_some()
                {
                    return Err(self.conn.rowid_failed(&self.arena, root));
                }
                let lrow = self.fk_row(row.as_slice(), rowid, fk_affs.as_slice());
                self.fk_new_row(lrow.as_slice(), rowid, None, None).await?;
            }
            (&mut self.conn.pager, root)
        };
        #[cfg(feature = "foreign_keys")]
        let ins = btree::row_slot(pager, root, rowid, rec.as_slice(), false).await;
        #[cfg(not(feature = "foreign_keys"))]
        let ins = btree::row_slot(pager, *root, rowid, rec.as_slice(), false).await;
        // The pin's message names the rowid's column (v0.17, #54).
        #[cfg(feature = "sql")]
        if let Err(Error::Schema {
            kind: SchemaKind::DuplicateRowid,
        }) = ins
        {
            #[cfg(feature = "foreign_keys")]
            return Err(self.conn.rowid_failed(&self.arena, root));
            #[cfg(not(feature = "foreign_keys"))]
            return Err(self.conn.rowid_failed(&self.arena, *root));
        }
        #[cfg_attr(not(feature = "without_rowid"), allow(unused_mut))]
        let mut slot = ins?;
        #[cfg(any(feature = "foreign_keys", feature = "sql"))]
        let pager = &mut self.conn.pager;
        #[cfg(all(feature = "without_rowid", feature = "foreign_keys"))]
        let table_root = root;
        #[cfg(all(feature = "without_rowid", not(feature = "foreign_keys")))]
        let table_root = *root;
        // v0.3 index work, part 2: maintain every index.
        #[cfg(feature = "indexes")]
        for (ix_root, desc, key) in pending_keys.iter() {
            #[cfg(feature = "without_rowid")]
            btree::store_in_turn(pager, table_root, *ix_root, rec.as_slice(), &mut slot).await?;
            let payload = encode_index_payload(key.as_slice(), rowid);
            btree::index_insert(pager, *ix_root, payload.as_slice(), desc.as_slice()).await?;
        }
        // The row goes in after its index entries, as on the pin: the
        // order decides which pages each tree gets.
        #[cfg(feature = "foreign_keys")]
        btree::store_row(pager, root, rowid, rec.as_slice(), slot).await?;
        #[cfg(not(feature = "foreign_keys"))]
        btree::store_row(pager, *root, rowid, rec.as_slice(), slot).await?;
        #[cfg(feature = "foreign_keys")]
        self.conn.note_insert(root, rowid);
        #[cfg(all(feature = "sql", not(feature = "foreign_keys")))]
        self.conn.note_insert(*root, rowid);
        #[cfg(feature = "temp_triggers")]
        if !self.insert_ahead(row.as_slice(), rowid).await? {
            return Ok(());
        }
        #[cfg(feature = "sql")]
        self.push_insert_returning(row.as_slice(), rowid).await?;
        #[cfg(feature = "triggers")]
        self.after_insert(row.as_slice(), rowid).await?;
        Ok(())
    }

    /// AFTER INSERT triggers of one inserted row (v0.16,
    /// `triggers`): they see the row as stored, generated columns
    /// computed.
    #[cfg(feature = "triggers")]
    async fn after_insert(&mut self, row: &[OwnedValue], rowid: i64) -> Result<(), S::Error> {
        use crate::sql::ast::{TrigEvent, TrigTime};
        if !self.fires(TrigTime::After, TrigEvent::Insert) {
            return Ok(());
        }
        let mut nrow = AVec::new();
        nrow.extend_from_slice(row);
        if let Some(g) = self.plan_rules().and_then(|r| r.gcols) {
            g.fill_subs::<S::Error>(nrow.as_mut_slice(), rowid, true, &mut self.subs)?;
        }
        self.fire(
            TrigTime::After,
            TrigEvent::Insert,
            None,
            None,
            Some((nrow.as_slice(), rowid)),
        )
        .await?;
        Ok(())
    }

    /// `after_insert`'s part before the row's RETURNING values
    /// (`fire_ahead`).
    #[cfg(feature = "temp_triggers")]
    async fn insert_ahead(&mut self, row: &[OwnedValue], rowid: i64) -> Result<bool, S::Error> {
        use crate::sql::ast::{TrigEvent, TrigTime};
        if !self.has_returning() || !self.fires(TrigTime::After, TrigEvent::Insert) {
            return Ok(true);
        }
        let mut nrow = AVec::new();
        nrow.extend_from_slice(row);
        if let Some(g) = self.plan_rules().and_then(|r| r.gcols) {
            g.fill_subs::<S::Error>(nrow.as_mut_slice(), rowid, true, &mut self.subs)?;
        }
        let new = Some((nrow.as_slice(), rowid));
        self.fire_ahead(TrigEvent::Insert, None, None, new, false)
            .await
    }

    /// Buffer one inserted (or upsert-updated) row's RETURNING
    /// values (v0.7): the expressions read the row as stored,
    /// through the same row shape a scan would produce.
    #[cfg(feature = "sql")]
    async fn push_insert_returning(
        &mut self,
        rec: &[OwnedValue],
        rowid: i64,
    ) -> Result<(), S::Error> {
        let (returning, rowid_alias, affs) = match &self.plan {
            Plan::Insert {
                returning,
                rowid_alias,
                cols,
                ..
            } => {
                let mut affs = AVec::new();
                for c in cols.iter() {
                    affs.push(c.affinity);
                }
                (returning.clone(), *rowid_alias, affs)
            }
            _ => unreachable!(),
        };
        if returning.is_empty() {
            return Ok(());
        }
        let mut rd = row_data_for(rowid_alias, affs.as_slice(), rec, rowid);
        rd.subs = self.subs.clone();
        let vals = self.eval_returning(returning.as_slice(), &rd).await?;
        self.ret_rows.push(vals);
        self.ret_rowids.push(Some(rowid));
        Ok(())
    }

    /// Whether a row REPLACE finds in the new row's way is overwritten
    /// rather than deleted first: the row at its rowid (`at_rowid`), or
    /// at the key of a WITHOUT ROWID table with no other index. Foreign
    /// keys need it deleted.
    #[cfg(feature = "sql")]
    fn overwrites(&self, root: u32, at_rowid: bool) -> bool {
        #[cfg(feature = "foreign_keys")]
        if self.fk_active() {
            return false;
        }
        #[cfg(feature = "without_rowid")]
        if self.conn.pager.wr.table_of(root).is_some() {
            return match &self.plan {
                Plan::Insert { indexes, .. } | Plan::Update { indexes, .. } => indexes.len() == 1,
                _ => false,
            };
        }
        let _ = root;
        at_rowid
    }

    /// Insert one fully-built row with no conflict handling
    /// (v0.7): record encode, B-tree insert, index maintenance.
    /// Callers have already resolved every conflict.
    #[cfg(feature = "sql")]
    async fn insert_row_raw(&mut self, row: &[OwnedValue], rowid: i64) -> Result<(), S::Error> {
        let (root, rowid_alias) = match &self.plan {
            Plan::Insert {
                root, rowid_alias, ..
            } => (*root, *rowid_alias),
            _ => unreachable!(),
        };
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        let rules = self.plan_rules();
        let rec = crate::rules::encode_rec(row, rowid_alias, rules.as_ref().and_then(|r| r.virt()));
        #[cfg_attr(not(feature = "without_rowid"), allow(unused_mut))]
        let mut slot =
            btree::row_slot(&mut self.conn.pager, root, rowid, rec.as_slice(), true).await?;
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            #[cfg(feature = "without_rowid")]
            btree::store_in_turn(
                &mut self.conn.pager,
                root,
                ix.root,
                rec.as_slice(),
                &mut slot,
            )
            .await?;
            let Some(key) = ix_key::<S::Error>(
                ix,
                row,
                rowid,
                rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            let payload = encode_index_payload(key.as_slice(), rowid);
            btree::index_insert(
                &mut self.conn.pager,
                ix.root,
                payload.as_slice(),
                ix.desc.as_slice(),
            )
            .await?;
        }
        btree::store_row(&mut self.conn.pager, root, rowid, rec.as_slice(), slot).await?;
        #[cfg(feature = "sql")]
        self.conn.note_insert(root, rowid);
        Ok(())
    }

    /// Rewrite one stored row in place: old index entries out,
    /// old row out, new row in, new index entries in — the apply
    /// tail shared by UPDATE (v0.5) and upsert DO UPDATE (v0.7).
    #[cfg(feature = "write")]
    #[allow(clippy::too_many_arguments)]
    async fn rewrite_stored_row(
        &mut self,
        root: u32,
        rowid_alias: Option<usize>,
        old_rec: &[OwnedValue],
        old_rowid: i64,
        new_rec: &[OwnedValue],
        new_rowid: i64,
        changed: (&[bool], bool),
    ) -> Result<(), S::Error> {
        #[cfg(not(feature = "indexes"))]
        let _ = old_rec;
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } => indexes.clone(),
            Plan::Update { indexes, .. } => indexes.clone(),
            Plan::Delete { indexes, .. } => indexes.clone(),
            _ => AVec::new(),
        };
        let rules = self.plan_rules();
        // v0.16 (`wal`): the pages the pin leaves clean, so a WAL
        // log holds its frames and no more (probed page by page).
        // An index no changed column, generated column or rowid
        // reaches is left alone; one with an expression (or VIRTUAL
        // generated) key part is rewritten only when its entry
        // differs; a plain one the change reaches is rewritten. The
        // row itself is rewritten only when its record differs or
        // its key (rowid, WITHOUT ROWID primary key) is assigned;
        // a record of the same size is overwritten in place, only
        // its pages whose bytes differ written (`btree_overwrite`).
        #[cfg(feature = "wal")]
        let (eff, key_set, wr_key) = {
            let eff = match rules.as_ref() {
                Some(r) => r.changed_cols(changed.0, changed.1),
                None => {
                    let mut m = AVec::new();
                    m.extend_from_slice(changed.0);
                    m
                }
            };
            // A WITHOUT ROWID table: whether its key is assigned, and
            // whether its value changes (its index entries end in the
            // key, not in the handle the payloads carry).
            #[cfg(feature = "without_rowid")]
            let (pk, pk_moved) = self
                .conn
                .pager
                .wr
                .table_of(root)
                .and_then(|t| self.conn.pager.wr.tables.as_slice().get(t))
                .map_or((false, false), |t| {
                    (
                        t.pk_cols
                            .iter()
                            .any(|c| eff.as_slice().get(*c).copied().unwrap_or(false)),
                        t.pk_cols.iter().any(|c| old_rec.get(*c) != new_rec.get(*c)),
                    )
                });
            #[cfg(not(feature = "without_rowid"))]
            let (pk, pk_moved) = (false, false);
            (eff, changed.1 || pk, pk_moved)
        };
        #[cfg(all(feature = "wal", not(feature = "indexes")))]
        let _ = (&eff, wr_key);
        #[cfg(all(feature = "wal", feature = "indexes"))]
        let virt = rules.as_ref().and_then(|r| r.virt());
        #[cfg(all(feature = "wal", feature = "indexes"))]
        let mut keep: AVec<bool> = AVec::new();
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            let Some(old_key) = ix_key::<S::Error>(
                ix,
                old_rec,
                old_rowid,
                rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                #[cfg(feature = "wal")]
                keep.push(false);
                continue;
            };
            let payload = encode_index_payload(old_key.as_slice(), old_rowid);
            #[cfg(feature = "wal")]
            {
                let reach = |c: Option<usize>| match c {
                    Some(c) => eff.as_slice().get(c).copied().unwrap_or(false),
                    None => key_set,
                };
                let is_virt = |c: Option<usize>| {
                    c.is_some_and(|c| virt.is_some_and(|v| v.get(c) == Some(&true)))
                };
                let (mut touched, mut compare) = (key_set, false);
                for (_i, c) in ix.cols.iter().enumerate() {
                    #[cfg(feature = "expr_index")]
                    if let Some(Some(e)) = ix.ext.as_ref().and_then(|x| x.exprs.as_slice().get(_i))
                    {
                        touched |= crate::rules::reads_any(e, eff.as_slice(), key_set);
                        compare = true;
                        continue;
                    }
                    touched |= reach(c.col);
                    compare |= is_virt(c.col);
                }
                #[cfg(feature = "expr_index")]
                if let Some(p) = ix.ext.as_ref().and_then(|x| x.pred.as_ref()) {
                    touched |= crate::rules::reads_any(p, eff.as_slice(), key_set);
                }
                // A WITHOUT ROWID row's entries end in its key, not
                // the handle the payload carries: a changed key is
                // always a rewrite.
                let same = touched
                    && compare
                    && !wr_key
                    && ix_key::<S::Error>(
                        ix,
                        new_rec,
                        new_rowid,
                        rowid_alias,
                        #[cfg(feature = "expr_index")]
                        &self.conn.env,
                    )?
                    .is_some_and(|k| {
                        encode_index_payload(k.as_slice(), new_rowid).as_slice()
                            == payload.as_slice()
                    });
                keep.push(!touched || same);
                if !touched || same {
                    continue;
                }
            }
            btree::index_delete(
                &mut self.conn.pager,
                ix.root,
                payload.as_slice(),
                ix.desc.as_slice(),
            )
            .await?;
        }
        // A row whose key is assigned leaves the table before the new
        // index entries go in, and comes back after them; any other is
        // replaced where it is (the pin's `sqlite3Update`).
        #[cfg(not(feature = "wal"))]
        let key_set = changed.1;
        if key_set || new_rowid != old_rowid {
            btree::btree_delete(&mut self.conn.pager, root, old_rowid).await?;
        }
        let rec =
            crate::rules::encode_rec(new_rec, rowid_alias, rules.as_ref().and_then(|r| r.virt()));
        let pager = &mut self.conn.pager;
        #[cfg_attr(not(feature = "without_rowid"), allow(unused_mut))]
        let mut slot = btree::row_slot(pager, root, new_rowid, rec.as_slice(), true).await?;
        #[cfg(feature = "indexes")]
        for (i, ix) in indexes.iter().enumerate() {
            #[cfg(feature = "without_rowid")]
            btree::store_in_turn(
                &mut self.conn.pager,
                root,
                ix.root,
                rec.as_slice(),
                &mut slot,
            )
            .await?;
            #[cfg(feature = "wal")]
            if keep.as_slice().get(i).copied().unwrap_or(false) {
                continue;
            }
            #[cfg(not(feature = "wal"))]
            let _ = i;
            let Some(key) = ix_key::<S::Error>(
                ix,
                new_rec,
                new_rowid,
                rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            let payload = encode_index_payload(key.as_slice(), new_rowid);
            btree::index_insert(
                &mut self.conn.pager,
                ix.root,
                payload.as_slice(),
                ix.desc.as_slice(),
            )
            .await?;
        }
        btree::store_row(&mut self.conn.pager, root, new_rowid, rec.as_slice(), slot).await
    }

    /// One INSERT row under a non-default conflict clause or an
    /// upsert clause (v0.7). `row` is the proposed record
    /// (defaults applied, column affinities applied, the alias
    /// slot holding its default) and `rowid` its proposed rowid.
    #[cfg(feature = "sql")]
    async fn exec_insert_row_v07(
        &mut self,
        row: AVec<OwnedValue>,
        rowid: i64,
    ) -> Result<(), S::Error> {
        let (root, rowid_alias, defaults, affs, not_nulls, conflict_action, upsert, ipk_act) =
            match &self.plan {
                Plan::Insert {
                    root,
                    rowid_alias,
                    cols,
                    conflict,
                    upsert,
                    ipk_act,
                    ..
                } => {
                    let mut defaults = AVec::new();
                    let mut affs = AVec::new();
                    let mut not_nulls = AVec::new();
                    for c in cols.iter() {
                        defaults.push(c.default.clone());
                        affs.push(c.affinity);
                        not_nulls.push(c.not_null);
                    }
                    (
                        *root,
                        *rowid_alias,
                        defaults,
                        affs,
                        not_nulls,
                        *conflict,
                        upsert.clone(),
                        *ipk_act,
                    )
                }
                _ => unreachable!(),
            };
        let ncols = defaults.len();
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        // Find every conflict: (conflicting rowid, conflict is on
        // the rowid itself, the index's canonical key-target set
        // when the conflict is index-borne).
        let mut conflicts: AVec<(i64, bool, Option<KeySet>)> = AVec::new();
        // Each conflict's resolution (v0.16): the rowid's or the
        // index's action under the statement's.
        let mut acts: AVec<ConflictAction> = AVec::new();
        // The index each conflict is on (v0.16, `expr_index`: an
        // expression or partial index arbitrates by identity).
        #[cfg(any(feature = "expr_index", feature = "error_text"))]
        let mut conflict_roots: AVec<u32> = AVec::new();
        if btree::seek_rowid(&mut self.conn.pager, root, rowid)
            .await?
            .is_some()
        {
            conflicts.push((rowid, true, None));
            acts.push(ipk_act);
            #[cfg(any(feature = "expr_index", feature = "error_text"))]
            conflict_roots.push(0);
        }
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            if !ix.unique {
                continue;
            }
            let Some(key) = ix_key::<S::Error>(
                ix,
                row.as_slice(),
                rowid,
                rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            if key_has_no_null(key.as_slice())
                && let Some(other) = btree::index_first_with_prefix(
                    &mut self.conn.pager,
                    ix.root,
                    ix.desc.as_slice(),
                    key.as_slice(),
                )
                .await?
            {
                conflicts.push((other, false, Some(index_keyset(ix, rowid_alias))));
                acts.push(ix.act);
                #[cfg(any(feature = "expr_index", feature = "error_text"))]
                conflict_roots.push(ix.root);
            }
        }
        if conflicts.is_empty() {
            #[cfg(feature = "foreign_keys")]
            if self.fk_active() {
                let lrow = self.fk_row(row.as_slice(), rowid, affs.as_slice());
                self.fk_new_row(lrow.as_slice(), rowid, None, None).await?;
            }
            self.insert_row_raw(row.as_slice(), rowid).await?;
            #[cfg(feature = "temp_triggers")]
            if !self.insert_ahead(row.as_slice(), rowid).await? {
                return Ok(());
            }
            self.push_insert_returning(row.as_slice(), rowid).await?;
            #[cfg(feature = "triggers")]
            self.after_insert(row.as_slice(), rowid).await?;
            return Ok(());
        }
        // Upsert arbitration (v0.17, #45: a chain of clauses): the
        // conflicts in the pin's check order, the first one with a
        // clause of its own (or a non-REPLACE action) decides.
        if let Some(up) = &upsert {
            let clauses: AVec<&UpsertPlan> = up.chain().collect();
            #[cfg(any(feature = "expr_index", feature = "error_text"))]
            let roots = conflict_roots.as_slice();
            #[cfg(not(any(feature = "expr_index", feature = "error_text")))]
            let roots: &[u32] = &[];
            let order = upsert_check_order(clauses.as_slice(), conflicts.as_slice(), roots);
            for &i in order.iter() {
                let c = &conflicts.as_slice()[i];
                let croot = roots.get(i).copied().unwrap_or(0);
                if let Some(clause) = clauses
                    .iter()
                    .find(|u| upsert_clause_matches(u, c.1, &c.2, croot))
                {
                    let crowid = c.0;
                    if !clause.do_update {
                        return Ok(()); // DO NOTHING: skip the row.
                    }
                    let r = self
                        .exec_upsert_update(
                            clause,
                            row.as_slice(),
                            rowid,
                            crowid,
                            root,
                            rowid_alias,
                            defaults.as_slice(),
                            affs.as_slice(),
                            not_nulls.as_slice(),
                        )
                        .await;
                    // Its conflicts resolve by ABORT, whatever the OR
                    // clause or the constraints say (the pin's nested
                    // UPDATE runs under an explicit OE_Abort; v0.16 fix:
                    // INSERT OR FAIL kept the rows before it).
                    if r.is_err() {
                        self.upsert_failed = true;
                        self.fail_act.set(Some(ConflictAction::Abort));
                    }
                    return r;
                }
                // A conflict no clause arbitrates resolves by the
                // statement's own action (Abort by default — the
                // oracle's behaviour, probed in v0.7), in check order.
                match acts.as_slice()[i] {
                    ConflictAction::Replace => {}
                    ConflictAction::Ignore => return Ok(()),
                    a => {
                        self.fail_act.set(Some(a));
                        return Err(conflict_failed!(self, c.1, root, croot));
                    }
                }
            }
        }
        // v0.16: in the pin's order (the rowid, then the indexes with
        // every REPLACE one last), the first conflict that does not
        // resolve by REPLACE decides: IGNORE skips the row, the rest
        // fail the statement. Only when every conflict is REPLACE are
        // the conflicting rows deleted.
        let _ = conflict_action;
        let decides = conflicts
            .iter()
            .zip(acts.iter())
            .find(|(_, a)| **a != ConflictAction::Replace);
        #[cfg(feature = "error_text")]
        let droot = acts
            .iter()
            .position(|a| *a != ConflictAction::Replace)
            .and_then(|i| conflict_roots.as_slice().get(i).copied())
            .unwrap_or(0);
        match decides {
            Some((_, ConflictAction::Ignore)) => Ok(()),
            None => {
                // A rowid REPLACE runs after the index checks unless
                // the statement itself says REPLACE (the pin's
                // "defer IPK REPLACE until last").
                #[cfg(feature = "indexes")]
                let defer = conflict_action != ConflictAction::Replace && !indexes.is_empty();
                #[cfg(not(feature = "indexes"))]
                let defer = false;
                // An overwritten row only gives up its index entries.
                let mut victims: AVec<(i64, bool)> = AVec::new();
                for pass in [false, true] {
                    for c in conflicts.iter() {
                        if (c.1 && defer) == pass && !victims.iter().any(|v| v.0 == c.0) {
                            victims.push((c.0, !self.overwrites(root, c.1)));
                        }
                    }
                }
                #[cfg(feature = "triggers")]
                let mut triggered = false;
                for (v, whole) in victims.iter() {
                    #[cfg(feature = "triggers")]
                    {
                        let kind = if conflicts.iter().any(|c| c.0 == *v && c.1) {
                            SchemaKind::DuplicateRowid
                        } else {
                            SchemaKind::UniqueViolation
                        };
                        if self.replace_victim(*v, kind).await? {
                            triggered = true;
                            continue;
                        }
                    }
                    self.delete_row_completely(
                        root,
                        rowid_alias,
                        ncols,
                        defaults.as_slice(),
                        *v,
                        *whole,
                    )
                    .await?;
                }
                // DELETE triggers may have written the table: the pin
                // checks the row again, under ABORT.
                #[cfg(feature = "triggers")]
                if triggered
                    && let Some(kind) = self
                        .insert_conflict(root, row.as_slice(), rowid, None)
                        .await?
                {
                    return Err(Error::Schema { kind });
                }
                #[cfg(feature = "foreign_keys")]
                if self.fk_active() {
                    let lrow = self.fk_row(row.as_slice(), rowid, affs.as_slice());
                    self.fk_new_row(lrow.as_slice(), rowid, None, None).await?;
                }
                self.insert_row_raw(row.as_slice(), rowid).await?;
                #[cfg(feature = "temp_triggers")]
                if !self.insert_ahead(row.as_slice(), rowid).await? {
                    return Ok(());
                }
                self.push_insert_returning(row.as_slice(), rowid).await?;
                #[cfg(feature = "triggers")]
                self.after_insert(row.as_slice(), rowid).await?;
                Ok(())
            }
            // ABORT, FAIL, ROLLBACK: the statement fails.
            Some((c, a)) => {
                self.fail_act.set(Some(*a));
                Err(conflict_failed!(self, c.1, root, droot))
            }
        }
    }

    /// Whether inserting `row` at `rowid` would conflict (v0.16,
    /// `triggers`): the kind of the first conflict (the rowid, then
    /// each UNIQUE index in order).
    /// `own`: the rowid the row is stored at now (an UPDATE's), which
    /// is no conflict.
    #[cfg(feature = "triggers")]
    async fn insert_conflict(
        &mut self,
        root: u32,
        row: &[OwnedValue],
        rowid: i64,
        own: Option<i64>,
    ) -> Result<Option<SchemaKind>, S::Error> {
        if own != Some(rowid)
            && btree::seek_rowid(&mut self.conn.pager, root, rowid)
                .await?
                .is_some()
        {
            #[cfg(feature = "error_text")]
            let _ = self.conn.rowid_failed::<S::Error>(&self.arena, root);
            return Ok(Some(SchemaKind::DuplicateRowid));
        }
        #[cfg(not(feature = "indexes"))]
        let _ = row;
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } | Plan::Update { indexes, .. } => indexes.clone(),
            _ => AVec::new(),
        };
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            if !ix.unique {
                continue;
            }
            let alias = match &self.plan {
                Plan::Insert { rowid_alias, .. } | Plan::Update { rowid_alias, .. } => *rowid_alias,
                _ => None,
            };
            let Some(key) = ix_key::<S::Error>(
                ix,
                row,
                rowid,
                alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            if key_has_no_null(key.as_slice())
                && let Some(other) = btree::index_first_with_prefix(
                    &mut self.conn.pager,
                    ix.root,
                    ix.desc.as_slice(),
                    key.as_slice(),
                )
                .await?
                && own != Some(other)
            {
                #[cfg(feature = "error_text")]
                let _ = self.conn.unique_failed::<S::Error>(
                    &self.arena,
                    ix.root,
                    SchemaKind::UniqueViolation,
                );
                return Ok(Some(SchemaKind::UniqueViolation));
            }
        }
        Ok(None)
    }

    /// The DO UPDATE half of an upsert (v0.7): transform the
    /// insert into an update of the conflicting row `crowid`.
    /// SET expressions evaluate against (original ++ excluded);
    /// a false WHERE skips the row entirely.
    #[cfg(feature = "sql")]
    #[allow(clippy::too_many_arguments)]
    async fn exec_upsert_update(
        &mut self,
        up: &UpsertPlan,
        row: &[OwnedValue],
        rowid: i64,
        crowid: i64,
        root: u32,
        rowid_alias: Option<usize>,
        defaults: &[OwnedValue],
        affs: &[crate::record::Affinity],
        not_nulls: &[bool],
    ) -> Result<(), S::Error> {
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Insert { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        // Load the conflicting row in record form.
        let Some(payload) = btree::seek_rowid(&mut self.conn.pager, root, crowid).await? else {
            // The conflicting row vanished mid-statement (it was
            // an earlier victim of this same statement's REPLACE
            // handling); nothing to update.
            return Ok(());
        };
        let rules = self.plan_rules();
        let gcols = rules.as_ref().and_then(|r| r.gcols.as_ref());
        let mut orec = crate::rules::decode_rec::<S::Error>(
            payload.as_slice(),
            defaults.len(),
            defaults,
            gcols.map(|g| g.virt.as_slice()),
        )?;
        if let Some(g) = gcols {
            g.fill::<S::Error>(orec.as_mut_slice(), crowid, true)?;
        }
        // The row as stored when it is rewritten (read again after
        // BEFORE UPDATE triggers); `orec` stays the OLD row.
        #[allow(unused_mut)]
        let mut stored = orec.clone();
        // Combined evaluation row: original ++ excluded.
        let orig_rd = row_data_for(rowid_alias, affs, orec.as_slice(), crowid);
        let prop_rd = row_data_for(rowid_alias, affs, row, rowid);
        let mut combined = orig_rd.clone();
        #[cfg(feature = "json")]
        combined.subs.add(&self.subs, orig_rd.vals.len());
        for v in prop_rd.vals.iter() {
            combined.vals.push(v.clone());
        }
        for r in prop_rd.rowids.iter() {
            combined.rowids.push(*r);
        }
        if let Some(f) = &up.filter
            && !self.cond_row_sub(f, &combined).await?
        {
            return Ok(()); // WHERE false: neither insert nor update.
        }
        let mut evaluated: AVec<(Target, OwnedValue)> = AVec::new();
        for (target, e) in up.sets.iter() {
            let v = self.eval_row_sub(e, &combined).await?;
            evaluated.push((*target, v));
        }
        let mut new_rec: AVec<OwnedValue> = orec.clone();
        let mut new_rowid = crowid;
        let mut subs = crate::query::Subs::default();
        take_marks(up.sets.as_slice(), &mut evaluated, &mut subs);
        self.subs = subs.clone();
        for (target, v) in evaluated.iter() {
            match target {
                Target::Col(i) if Some(*i) != rowid_alias => {
                    new_rec.as_mut_slice()[*i] = apply_affinity(v.clone(), affs[*i]);
                }
                _ => new_rowid = update_rowid::<S::Error>(v)?,
            }
        }
        // v0.16 (`triggers`): DO UPDATE fires the UPDATE triggers.
        #[cfg(feature = "triggers")]
        let (up_assigned, up_rowid_set) =
            assigned_columns(up.sets.as_slice(), defaults.len(), rowid_alias);
        #[cfg(feature = "triggers")]
        if self.fires(
            crate::sql::ast::TrigTime::Before,
            crate::sql::ast::TrigEvent::Update,
        ) {
            let mut nrec = new_rec.clone();
            if let Some(g) = gcols {
                for (i, v) in nrec.as_mut_slice().iter_mut().enumerate() {
                    if g.is_gen(i) {
                        *v = OwnedValue::Null;
                    }
                }
            }
            if !self
                .fire_as(
                    crate::sql::ast::TrigTime::Before,
                    crate::sql::ast::TrigEvent::Update,
                    Some((up_assigned.as_slice(), up_rowid_set)),
                    Some((orec.as_slice(), crowid)),
                    Some((nrec.as_slice(), new_rowid)),
                    Some(ConflictAction::Abort),
                )
                .await?
            {
                return Ok(());
            }
            // Then the row is read again, as an UPDATE's (v0.16 review
            // fix: the upsert used the row from before its triggers):
            // gone — deleted by a trigger, or by a foreign-key cascade
            // one ran — it is skipped; the columns DO UPDATE does not
            // assign take their current values.
            let Some(now) = self
                .reload_write_row(root, defaults.len(), defaults, crowid)
                .await?
            else {
                return Ok(());
            };
            for (i, v) in new_rec.as_mut_slice().iter_mut().enumerate() {
                if !up_assigned.as_slice().get(i).copied().unwrap_or(false) {
                    *v = now
                        .rec
                        .as_slice()
                        .get(i)
                        .cloned()
                        .unwrap_or(OwnedValue::Null);
                }
            }
            stored = now.rec;
        }
        // v0.10 NOT NULL: the DO UPDATE result row is checked
        // with ABORT semantics unconditionally (probed on the
        // pin: no default substitution and no skip, whatever
        // the statement's own conflict action — even OR
        // REPLACE), and before its uniqueness checks, matching
        // the pin's error precedence. A WHERE that skipped the
        // update returned above, before any assignment ran.
        // v0.16: with the table's rules (generated columns
        // recomputed, STRICT, CHECK) — also ABORT unconditionally
        // (probed: a failing CHECK errors even under OR IGNORE).
        // v0.16: like an UPDATE, only the assigned columns are
        // checked for NOT NULL / CHECK (see `TableRules::resolve`).
        let (assigned, rowid_set) =
            assigned_columns(up.sets.as_slice(), defaults.len(), rowid_alias);
        match &rules {
            Some(r) => {
                r.resolve::<S::Error>(
                    new_rec.as_mut_slice(),
                    &mut subs,
                    new_rowid,
                    not_nulls,
                    defaults,
                    affs,
                    rowid_alias,
                    ConflictAction::Abort,
                    NnActs {
                        acts: &[],
                        failed: &self.fail_act,
                    },
                    Some((assigned.as_slice(), rowid_set)),
                    Some(&self.conn.env),
                )?;
            }
            None => {
                let mut nn = AVec::new();
                for (i, f) in not_nulls.iter().enumerate() {
                    nn.push(*f && assigned.as_slice().get(i).copied().unwrap_or(false));
                }
                resolve_not_null::<S::Error>(
                    new_rec.as_mut_slice(),
                    nn.as_slice(),
                    defaults,
                    affs,
                    rowid_alias,
                    ConflictAction::Abort,
                    NnActs {
                        acts: &[],
                        failed: &self.fail_act,
                    },
                )
                .inspect_err(|_| {
                    #[cfg(feature = "error_text")]
                    if let Some(c) = errname::not_null_column(
                        new_rec.as_slice(),
                        nn.as_slice(),
                        defaults,
                        rowid_alias,
                        &[],
                        ConflictAction::Abort,
                    ) {
                        let _: Error<S::Error> = self.conn.not_null_failed(&self.arena, root, c);
                    }
                })?;
            }
        }
        self.subs = subs;
        // The update itself must not collide with a third row.
        if new_rowid != crowid
            && btree::seek_rowid(&mut self.conn.pager, root, new_rowid)
                .await?
                .is_some()
        {
            return Err(conflict_failed!(self, true, root, 0));
        }
        #[cfg(feature = "indexes")]
        for ix in indexes.iter() {
            if !ix.unique {
                continue;
            }
            let Some(key) = ix_key::<S::Error>(
                ix,
                new_rec.as_slice(),
                new_rowid,
                rowid_alias,
                #[cfg(feature = "expr_index")]
                &self.conn.env,
            )?
            else {
                continue;
            };
            if key_has_no_null(key.as_slice())
                && let Some(other) = btree::index_first_with_prefix(
                    &mut self.conn.pager,
                    ix.root,
                    ix.desc.as_slice(),
                    key.as_slice(),
                )
                .await?
                && other != crowid
            {
                return Err(conflict_failed!(self, false, root, ix.root));
            }
        }
        // v0.16 (`foreign_keys`): the update's keys, as an UPDATE's.
        #[cfg(feature = "foreign_keys")]
        let fk_rows = if self.fk_active() {
            let lold = self.fk_row(orec.as_slice(), crowid, affs);
            let lnew = self.fk_row(new_rec.as_slice(), new_rowid, affs);
            let ch = Some((assigned.as_slice(), rowid_set));
            self.fk_old_row(lold.as_slice(), crowid, ch).await?;
            self.fk_new_row(lnew.as_slice(), new_rowid, Some(crowid), ch)
                .await?;
            Some((lold, lnew))
        } else {
            None
        };
        self.rewrite_stored_row(
            root,
            rowid_alias,
            stored.as_slice(),
            crowid,
            new_rec.as_slice(),
            new_rowid,
            (assigned.as_slice(), rowid_set),
        )
        .await?;
        #[cfg(feature = "foreign_keys")]
        if let Some((lold, lnew)) = &fk_rows {
            self.fk_actions(
                lold.as_slice(),
                Some(lnew.as_slice()),
                Some((assigned.as_slice(), rowid_set)),
            )
            .await?;
        }
        #[cfg(feature = "sql")]
        // (The pin's `count_changes` leaves an upsert's updates out.)
        #[cfg(feature = "pragma_settings")]
        {
            self.count.0 -= 1;
        }
        self.conn.env.note_change();
        #[cfg(feature = "temp_triggers")]
        if !self
            .fire_ahead(
                crate::sql::ast::TrigEvent::Update,
                Some((up_assigned.as_slice(), up_rowid_set)),
                Some((orec.as_slice(), crowid)),
                Some((new_rec.as_slice(), new_rowid)),
                true,
            )
            .await?
        {
            return Ok(());
        }
        self.push_insert_returning(new_rec.as_slice(), new_rowid)
            .await?;
        #[cfg(feature = "triggers")]
        if self.fires(
            crate::sql::ast::TrigTime::After,
            crate::sql::ast::TrigEvent::Update,
        ) {
            self.fire_as(
                crate::sql::ast::TrigTime::After,
                crate::sql::ast::TrigEvent::Update,
                Some((up_assigned.as_slice(), up_rowid_set)),
                Some((orec.as_slice(), crowid)),
                Some((new_rec.as_slice(), new_rowid)),
                Some(ConflictAction::Abort),
            )
            .await?;
        }
        Ok(())
    }

    // ---------------- v0.5 write-side execution ----------------

    /// The combinations of an UPDATE ... FROM planned as a join
    /// (v0.17 review fix, `planner`): the join run in its order,
    /// and per target rowid (ascending) the index of the last
    /// combination that gives it.
    #[cfg(feature = "planner")]
    #[allow(clippy::type_complexity)]
    async fn update_from_rows(
        &mut self,
        j: &FromJoin,
    ) -> Result<(AVec<RowData>, AVec<(i64, usize)>), S::Error> {
        let mut joined: AVec<RowData> = AVec::new();
        self.join_rows(
            j.sources.as_slice(),
            j.filter.as_ref(),
            &RowData::empty(),
            None,
            &mut joined,
        )
        .await?;
        let mut last: AVec<(i64, usize)> = AVec::new();
        for (k, c) in joined.iter().enumerate() {
            if let OwnedValue::Integer(r) = self.eval_row_sub(&j.rowid, c).await? {
                last.push((r, k));
            }
        }
        crate::arena::sort_by(last.as_mut_slice(), &mut |a, b| a.cmp(b));
        let mut keep: AVec<(i64, usize)> = AVec::new();
        for (r, k) in last.iter() {
            match keep.as_mut_slice().last_mut() {
                Some(x) if x.0 == *r => x.1 = *k,
                _ => keep.push((*r, *k)),
            }
        }
        Ok((joined, keep))
    }

    #[cfg(feature = "write")]
    async fn step_update(&mut self) -> Result<Step, S::Error> {
        // The Stage 3 probe (ADR 0005, unit `s3_probe`; build-only,
        // never run: `cargo xtask flip-probe --s3`): with writes compiled to
        // VM programs, today's UPDATE executor (incl. FROM, RETURNING,
        // OR-conflict handling, its trigger and FK firing) is cut off here,
        // so LTO drops what only it reaches (DDL keeps what it calls).
        #[cfg(all(feature = "vm", any(hipp_s3_probe, hipp_s3_probe = "writes")))]
        return Err(Error::VmFallback);
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        #[cfg(feature = "sql")]
        if self.has_returning() {
            if !self.ret_loaded {
                match self.exec_update().await {
                    Ok(()) => {
                        self.ret_loaded = true;
                        self.ret_pos = 0;
                    }
                    Err(e) => return Err(self.write_failed(e).await),
                }
            }
            return self.serve_returning_fk().await;
        }
        let r = self.exec_update().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            // Same abort rule as INSERT (see `write_failed`).
            Err(e) => Err(self.write_failed(e).await),
        }
    }

    #[cfg(feature = "write")]
    async fn step_delete(&mut self) -> Result<Step, S::Error> {
        // The Stage 3 probe (ADR 0005, unit `s3_probe`; build-only,
        // never run: `cargo xtask flip-probe --s3`): with writes compiled to
        // VM programs, today's DELETE executor (RETURNING, its trigger
        // and FK firing) is cut off here,
        // so LTO drops what only it reaches (DDL keeps what it calls).
        #[cfg(all(feature = "vm", any(hipp_s3_probe, hipp_s3_probe = "writes")))]
        return Err(Error::VmFallback);
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        #[cfg(feature = "sql")]
        if self.has_returning() {
            if !self.ret_loaded {
                match self.exec_delete().await {
                    Ok(()) => {
                        self.ret_loaded = true;
                        self.ret_pos = 0;
                    }
                    #[allow(unused_mut)]
                    Err(mut e) => {
                        #[cfg(feature = "triggers")]
                        if self.trigger_failed(&mut e).await {
                            return Err(e);
                        }
                        self.conn.env.finish(false);
                        abort_write!(self, &e);
                        return Err(e);
                    }
                }
            }
            return self.serve_returning_fk().await;
        }
        let r = self.exec_delete().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            #[allow(unused_mut)]
            Err(mut e) => {
                #[cfg(feature = "triggers")]
                if self.trigger_failed(&mut e).await {
                    return Err(e);
                }
                #[cfg(feature = "sql")]
                self.conn.env.finish(false);
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "write")]
    async fn step_drop_table(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_drop_table().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                #[cfg(feature = "foreign_keys")]
                if core::mem::take(&mut self.conn.fk.drop_counted) {
                    self.conn.env.finish(false);
                }
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    /// Materialise the rows an UPDATE/DELETE touches (v0.5):
    /// full scan, decode each record (short records materialise
    /// defaults), keep the rows the filter accepts. Collecting
    /// before mutating is what keeps the statement's row set
    /// stable while it rewrites the B-tree underneath itself —
    /// and what makes statement atomicity a rollback away. On a
    /// failure, the rows the scan passed before it are in `out`
    /// (v0.16 review fix, `triggers`: a trigger program's one-pass
    /// write keeps them — `one_pass`).
    #[cfg(feature = "write")]
    #[allow(clippy::too_many_arguments)]
    async fn scan_write_rows_into(
        &mut self,
        root: u32,
        rowid_alias: Option<usize>,
        ncols: usize,
        defaults: &[OwnedValue],
        affs: &[crate::record::Affinity],
        filter: &Option<RExpr>,
        out: &mut AVec<WriteRow>,
    ) -> Result<(), S::Error> {
        // The WHERE clause's constant terms, once, first (v0.16
        // review fix): false, and no row is written.
        if let Some(f) = filter
            && !crate::query::constant_terms_hold::<S::Error>(
                f,
                &Ctx::of(&RowData::empty()).with(&self.conn.env),
            )?
        {
            return Ok(());
        }
        let mut cursor = ScanCursor::new(root);
        let mut buf = AVec::new();
        // v0.16: VIRTUAL generated columns are computed per row.
        let rules = self.plan_rules();
        let gcols = rules.as_ref().and_then(|r| r.gcols.as_ref());
        // v0.16 (`expr_index`): the rows an index finds — in rowid
        // order, as the pin's two-pass write visits them, unless
        // the pin's one-pass loop keeps the index's order.
        #[cfg(feature = "expr_index")]
        let mut found: Option<(AVec<i64>, usize)> = match &self.plan {
            Plan::Update {
                access: Some(acc), ..
            }
            | Plan::Delete {
                access: Some(acc), ..
            } => {
                let acc = acc.clone();
                // The probes evaluate on a NULL row of the table's
                // width, where a subquery in them finds its own slots
                // (v0.16 review fix).
                let mut padded = RowData::empty();
                for _ in 0..ncols {
                    padded.vals.push(OwnedValue::Null);
                }
                padded.rowids.push(None);
                let mut ids = self.access_rowids(root, &acc, &padded).await?;
                if !acc.one_pass {
                    crate::arena::sort_by(ids.as_mut_slice(), &mut |a, b| a.cmp(b));
                    // A WITHOUT ROWID table's two-pass write visits
                    // its rows in key order (v0.16).
                    #[cfg(feature = "without_rowid")]
                    {
                        let enc = self.conn.pager.text_enc();
                        self.conn.pager.wr.sort_handles(root, &mut ids, enc);
                    }
                    let mut d: AVec<i64> = AVec::new();
                    for r in ids.iter() {
                        if d.as_slice().last() != Some(r) {
                            d.push(*r);
                        }
                    }
                    ids = d;
                }
                Some((ids, 0))
            }
            _ => None,
        };
        loop {
            #[cfg(feature = "expr_index")]
            let next = match found.as_mut() {
                Some((ids, at)) => {
                    let Some(&r) = ids.as_slice().get(*at) else {
                        break;
                    };
                    *at += 1;
                    match btree::seek_rowid(&mut self.conn.pager, root, r).await? {
                        Some(p) => {
                            buf = p;
                            Some(r)
                        }
                        None => continue,
                    }
                }
                None => cursor.next_row_into(&mut self.conn.pager, &mut buf).await?,
            };
            #[cfg(not(feature = "expr_index"))]
            let next = cursor.next_row_into(&mut self.conn.pager, &mut buf).await?;
            let Some(rowid) = next else { break };
            let mut rec = crate::rules::decode_rec::<S::Error>(
                buf.as_slice(),
                ncols,
                defaults,
                gcols.map(|g| g.virt.as_slice()),
            )?;
            if let Some(g) = gcols {
                g.fill::<S::Error>(rec.as_mut_slice(), rowid, true)?;
            }
            if let Some(f) = filter {
                let rd = row_data_for(rowid_alias, affs, rec.as_slice(), rowid);
                #[cfg(feature = "sql")]
                let keep = self.where_row_sub(f, &rd).await?;
                #[cfg(not(feature = "sql"))]
                let keep = crate::query::cond::<S::Error>(f, &Ctx::of(&rd).with(&self.conn.env))?;
                if !keep {
                    continue;
                }
            }
            out.push(WriteRow { rowid, rec });
        }
        Ok(())
    }

    /// Re-read one row of an UPDATE's target by rowid (v0.16),
    /// decoded as `scan_write_rows_into` decodes it; `None` when the
    /// row is gone (an OR REPLACE earlier in the statement
    /// deleted it).
    #[cfg(feature = "write")]
    async fn reload_write_row(
        &mut self,
        root: u32,
        ncols: usize,
        defaults: &[OwnedValue],
        rowid: i64,
    ) -> Result<Option<WriteRow>, S::Error> {
        let Some(payload) = btree::seek_rowid(&mut self.conn.pager, root, rowid).await? else {
            return Ok(None);
        };
        let rules = self.plan_rules();
        let gcols = rules.as_ref().and_then(|r| r.gcols.as_ref());
        let mut rec = crate::rules::decode_rec::<S::Error>(
            payload.as_slice(),
            ncols,
            defaults,
            gcols.map(|g| g.virt.as_slice()),
        )?;
        if let Some(g) = gcols {
            g.fill::<S::Error>(rec.as_mut_slice(), rowid, true)?;
        }
        Ok(Some(WriteRow { rowid, rec }))
    }

    #[cfg(feature = "write")]
    async fn exec_update(&mut self) -> Result<(), S::Error> {
        #[cfg(feature = "sql")]
        self.conn.env.pending.set(0);
        #[cfg(feature = "triggers")]
        self.load_triggers()?;
        let (root, rowid_alias, ncols, defaults, affs, not_null, sets, filter, conflict_action) =
            match &self.plan {
                Plan::Update {
                    root,
                    rowid_alias,
                    ncols,
                    defaults,
                    affs,
                    not_null,
                    sets,
                    filter,
                    conflict,
                    ..
                } => (
                    *root,
                    *rowid_alias,
                    *ncols,
                    defaults.clone(),
                    affs.clone(),
                    not_null.clone(),
                    sets.clone(),
                    filter.clone(),
                    *conflict,
                ),
                _ => unreachable!(),
            };
        // Per-constraint actions (v0.16, `sql`).
        #[cfg(feature = "sql")]
        let (nn_acts, ipk_act) = match &self.plan {
            Plan::Update {
                nn_acts, ipk_act, ..
            } => (nn_acts.clone(), *ipk_act),
            _ => unreachable!(),
        };
        #[cfg(not(feature = "sql"))]
        let ipk_act = conflict_action;
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Update { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        // v0.7 FROM: materialise the FROM sources once; the
        // filter then applies per (target row, FROM combination)
        // pair instead of per target row, so the scan runs
        // unfiltered.
        #[cfg(feature = "sql")]
        let (from_sources, returning) = match &self.plan {
            Plan::Update {
                from_sources,
                returning,
                ..
            } => (from_sources.clone(), returning.clone()),
            _ => unreachable!(),
        };
        // v0.17 (`planner`): the target and the FROM sources joined
        // in the pin's order once, before any row changes, each
        // target rowid keeping the last combination that order gives
        // it (the pin's UPDATE ... FROM, which collects them keyed by
        // rowid first).
        #[cfg(feature = "planner")]
        let from_join = match &self.plan {
            Plan::Update { from_join, .. } => from_join.clone(),
            _ => None,
        };
        #[cfg(feature = "planner")]
        let (joined_from, last_from) = match from_join.as_deref() {
            None => (AVec::new(), AVec::new()),
            // (Boxed: the join's futures stay off the stack of every
            // UPDATE, trigger programs' included.)
            Some(j) => Box::pin(self.update_from_rows(j)).await?,
        };
        #[cfg(feature = "planner")]
        let eff_sets: AVec<(Target, RExpr)> = match from_join.as_deref() {
            Some(j) => sets
                .iter()
                .zip(j.sets.iter())
                .map(|((t, _), e)| (*t, e.clone()))
                .collect(),
            None => sets.clone(),
        };
        #[cfg(not(feature = "planner"))]
        let eff_sets = sets.clone();
        #[cfg(feature = "planner")]
        let joined_plan = from_join.is_some();
        #[cfg(all(feature = "sql", not(feature = "planner")))]
        let joined_plan = false;
        #[cfg(feature = "sql")]
        let from_rows = if from_sources.is_empty() || joined_plan {
            None
        } else {
            Some(
                self.materialise_sources_sub(from_sources.as_slice(), &RowData::empty(), None)
                    .await?,
            )
        };
        #[cfg(feature = "sql")]
        let scan_filter = if !from_sources.is_empty() {
            &None
        } else {
            &filter
        };
        #[cfg(not(feature = "sql"))]
        let scan_filter = &filter;
        let mut rows = AVec::new();
        let scanned = self
            .scan_write_rows_into(
                root,
                rowid_alias,
                ncols,
                defaults.as_slice(),
                affs.as_slice(),
                scan_filter,
                &mut rows,
            )
            .await;
        #[cfg(not(feature = "triggers"))]
        scanned?;
        let rules = self.plan_rules();
        // v0.16: the statement's change set — NOT NULL and CHECK
        // apply to assigned columns only, as on the pin.
        let (assigned, rowid_set) = assigned_columns(sets.as_slice(), ncols, rowid_alias);
        // Whether any constraint resolves by REPLACE (v0.16: OR
        // REPLACE, or a constraint's own clause).
        #[cfg(feature = "indexes")]
        let any_replace = ipk_act == ConflictAction::Replace || {
            #[cfg(feature = "sql")]
            let r = indexes.iter().any(|ix| ix.act == ConflictAction::Replace);
            #[cfg(not(feature = "sql"))]
            let r = conflict_action == ConflictAction::Replace;
            r
        };
        #[cfg(not(feature = "indexes"))]
        let any_replace = ipk_act == ConflictAction::Replace;
        let _ = any_replace;
        #[cfg(feature = "foreign_keys")]
        self.fk_load(fkey::Event::Update(assigned.as_slice(), rowid_set), true)?;
        // A trigger program's one-pass UPDATE keeps the rows its
        // WHERE passed before failing (`one_pass`).
        #[cfg(feature = "triggers")]
        let failed = match scanned {
            Ok(()) => None,
            Err(e)
                if from_sources.is_empty()
                    && self.one_pass(
                        crate::sql::ast::TrigEvent::Update,
                        Some((assigned.as_slice(), rowid_set)),
                        filter.as_ref(),
                        any_replace,
                    ) =>
            {
                Some(e)
            }
            Err(e) => return Err(e),
        };
        // (The pin deletes REPLACE victims only where the update can
        // conflict: a new rowid, or a UNIQUE index it changes.)
        #[cfg(feature = "foreign_keys")]
        {
            let replace = any_replace && self.fk_update_replace(assigned.as_slice(), rowid_set);
            if replace {
                self.fk_load_victims()?;
            }
        }
        let mut nn_assigned = AVec::new();
        for (i, f) in not_null.iter().enumerate() {
            nn_assigned.push(*f && assigned.as_slice().get(i).copied().unwrap_or(false));
        }
        // Set once an OR REPLACE deletion or a rowid change has
        // rewritten rows other than the one being updated: from
        // then on each collected rowid is re-read before it is
        // updated. The pin collects rowids first and re-reads
        // each one, so a row an earlier REPLACE deleted is never
        // visited, and a rowid another row moved into is updated
        // from its current content (probed: UPDATE OR REPLACE t
        // SET id=id+1, v=v||'x' over ids 1,2 leaves 3|axx).
        let mut stale = false;
        // v0.16 (`triggers`): with triggers each row is read again
        // when its turn comes, as on the pin (a trigger may have
        // changed or deleted it).
        #[cfg(feature = "triggers")]
        let triggered = self.trig.is_some();
        #[cfg(not(feature = "triggers"))]
        let triggered = false;
        // v0.16 (`foreign_keys`): an action may change rows too.
        #[cfg(feature = "foreign_keys")]
        let triggered = triggered || self.fk_active();
        for snap_row in rows.iter() {
            let reloaded;
            let wrow = if stale || triggered {
                match self
                    .reload_write_row(root, ncols, defaults.as_slice(), snap_row.rowid)
                    .await?
                {
                    Some(r) => {
                        reloaded = r;
                        &reloaded
                    }
                    None => continue,
                }
            } else {
                snap_row
            };
            let base_rd = row_data_for(
                rowid_alias,
                affs.as_slice(),
                wrow.rec.as_slice(),
                wrow.rowid,
            );
            // The (target, FROM) combinations this row updates
            // through (v0.7): exactly one without FROM; with FROM,
            // one per joined combination the filter accepts.
            let mut combos: AVec<RowData> = AVec::new();
            #[cfg(feature = "planner")]
            if joined_plan
                && let Ok(p) = last_from
                    .as_slice()
                    .binary_search_by_key(&wrow.rowid, |x| x.0)
                && let Some(c) = last_from
                    .as_slice()
                    .get(p)
                    .and_then(|x| joined_from.as_slice().get(x.1))
            {
                combos.push(c.clone());
            }
            #[cfg(feature = "sql")]
            if let Some(fr) = from_rows.as_ref().filter(|_| !joined_plan) {
                let mut joined: AVec<RowData> = AVec::new();
                self.join_sources(
                    from_sources.as_slice(),
                    None,
                    fr.as_slice(),
                    &base_rd,
                    &mut joined,
                )
                .await?;
                // v0.16: only the LAST matching combination
                // updates the row. The pin materialises the
                // join keyed by target rowid, so a later
                // combination overwrites an earlier one before
                // any is applied — probed: with SET v = s.x over
                // s = (5, 50, 6) and CHECK (v < 10), the row
                // becomes 6 and no CHECK fires; a NULL in an
                // earlier combination of a NOT NULL column
                // likewise never errors. (hipp used to apply
                // every combination in turn: the same final
                // value, but constraint checks on the earlier
                // ones.)
                let mut last: Option<RowData> = None;
                for c in joined.iter() {
                    let keep = match &filter {
                        None => true,
                        Some(f) => self.where_row_sub(f, c).await?,
                    };
                    if keep {
                        last = Some(c.clone());
                    }
                }
                if let Some(c) = last {
                    combos.push(c);
                }
            } else if !joined_plan {
                combos.push(base_rd);
            }
            #[cfg(not(feature = "sql"))]
            combos.push(base_rd);
            // The row as currently stored. `combos` holds at most
            // one combination (v0.16: the last matching one —
            // the v0.7 probes saw the last combination's value,
            // computed from the ORIGINAL v, remain), so the row
            // is rewritten at most once.
            let mut cur_rec: AVec<OwnedValue> = wrow.rec.clone();
            let mut cur_rowid = wrow.rowid;
            let mut applied = false;
            for rd in combos.iter() {
                // SET expressions evaluate against the ORIGINAL
                // row (oracle-verified: `SET b=1, b=b+100` adds
                // 100 to the old b); applying them in order makes
                // the last assignment to a column win.
                let mut evaluated: AVec<(Target, OwnedValue)> = AVec::new();
                for (target, e) in eff_sets.iter() {
                    #[cfg(feature = "sql")]
                    let v = self.eval_row_sub(e, rd).await?;
                    #[cfg(not(feature = "sql"))]
                    let v = crate::query::eval::<S::Error>(e, &Ctx::of(rd).with(&self.conn.env))?;
                    evaluated.push((*target, v));
                }
                let mut new_rec: AVec<OwnedValue> = wrow.rec.clone();
                let mut new_rowid = wrow.rowid;
                #[cfg(feature = "query")]
                #[allow(unused_mut)]
                let mut subs = crate::query::Subs::default();
                #[cfg(feature = "json")]
                take_marks(eff_sets.as_slice(), &mut evaluated, &mut subs);
                for (target, v) in evaluated.iter() {
                    match target {
                        Target::Col(i) if Some(*i) != rowid_alias => {
                            new_rec.as_mut_slice()[*i] =
                                apply_affinity(v.clone(), affs.as_slice()[*i]);
                        }
                        // The rowid / its alias (whose record field
                        // stays NULL — the rowid carries it).
                        _ => new_rowid = update_rowid::<S::Error>(v)?,
                    }
                }
                // v0.16 (`triggers`): BEFORE UPDATE triggers (NEW's
                // generated columns computed as on the pin); then the row
                // is read again — gone, it is skipped; the columns the
                // statement does not assign take their current values.
                #[cfg(feature = "triggers")]
                if self.fires(
                    crate::sql::ast::TrigTime::Before,
                    crate::sql::ast::TrigEvent::Update,
                ) {
                    let mut nrec = new_rec.clone();
                    self.subs = subs.clone();
                    if let Some(g) = rules.as_ref().and_then(|r| r.gcols.as_ref()) {
                        // v0.16 review fix: the pin computes them from
                        // the assigned columns and those a trigger
                        // reads as NEW.x; the rest count as NULL.
                        let loaded = self.before_update_loaded(assigned.as_slice(), rowid_set);
                        for (i, v) in nrec.as_mut_slice().iter_mut().enumerate() {
                            if Some(i) != rowid_alias
                                && !g.is_gen(i)
                                && !loaded.as_slice().get(i).copied().unwrap_or(true)
                            {
                                *v = OwnedValue::Null;
                            }
                        }
                        g.fill_subs::<S::Error>(
                            nrec.as_mut_slice(),
                            new_rowid,
                            false,
                            &mut self.subs,
                        )?;
                        for (i, v) in nrec.as_mut_slice().iter_mut().enumerate() {
                            if !g.is_gen(i) {
                                *v = new_rec
                                    .as_slice()
                                    .get(i)
                                    .cloned()
                                    .unwrap_or(OwnedValue::Null);
                            }
                        }
                    }
                    if !self
                        .fire(
                            crate::sql::ast::TrigTime::Before,
                            crate::sql::ast::TrigEvent::Update,
                            Some((assigned.as_slice(), rowid_set)),
                            Some((wrow.rec.as_slice(), wrow.rowid)),
                            Some((nrec.as_slice(), new_rowid)),
                        )
                        .await?
                    {
                        continue;
                    }
                    let Some(now) = self
                        .reload_write_row(root, ncols, defaults.as_slice(), cur_rowid)
                        .await?
                    else {
                        continue;
                    };
                    for (i, v) in new_rec.as_mut_slice().iter_mut().enumerate() {
                        if !assigned.as_slice().get(i).copied().unwrap_or(false) {
                            *v = now
                                .rec
                                .as_slice()
                                .get(i)
                                .cloned()
                                .unwrap_or(OwnedValue::Null);
                        }
                    }
                    cur_rec = now.rec;
                }
                // v0.10 NOT NULL: the combination's result row
                // is resolved under the statement's conflict
                // action before uniqueness is considered (the
                // pin's order — NOT NULL wins precedence, and
                // an OR REPLACE substitution is what the
                // uniqueness check then sees). OR IGNORE skips
                // this combination; later combinations of the
                // same row still get their turn.
                // v0.16: with the table's rules — generated
                // columns recomputed from the new values, STRICT
                // types, CHECK (OR IGNORE skips the row).
                let proceed = match &rules {
                    Some(r) => r.resolve::<S::Error>(
                        new_rec.as_mut_slice(),
                        &mut subs,
                        new_rowid,
                        not_null.as_slice(),
                        defaults.as_slice(),
                        affs.as_slice(),
                        rowid_alias,
                        conflict_action,
                        #[cfg(feature = "sql")]
                        NnActs {
                            acts: nn_acts.as_slice(),
                            failed: &self.fail_act,
                        },
                        Some((assigned.as_slice(), rowid_set)),
                        Some(&self.conn.env),
                    ),
                    None => resolve_not_null::<S::Error>(
                        new_rec.as_mut_slice(),
                        nn_assigned.as_slice(),
                        defaults.as_slice(),
                        affs.as_slice(),
                        rowid_alias,
                        conflict_action,
                        #[cfg(feature = "sql")]
                        NnActs {
                            acts: nn_acts.as_slice(),
                            failed: &self.fail_act,
                        },
                    ),
                };
                // The pin's message names the column (v0.17, #54).
                #[cfg(feature = "sql")]
                let proceed = match proceed {
                    Err(Error::Schema {
                        kind: SchemaKind::NotNullViolation,
                    }) => {
                        let flags = if rules.is_some() {
                            not_null.as_slice()
                        } else {
                            nn_assigned.as_slice()
                        };
                        return Err(
                            match errname::not_null_column(
                                new_rec.as_slice(),
                                flags,
                                defaults.as_slice(),
                                rowid_alias,
                                nn_acts.as_slice(),
                                conflict_action,
                            ) {
                                Some(i) => self.conn.not_null_failed(&self.arena, root, i),
                                None => Error::Schema {
                                    kind: SchemaKind::NotNullViolation,
                                },
                            },
                        );
                    }
                    r => r?,
                };
                #[cfg(not(feature = "sql"))]
                let proceed = proceed?;
                if !proceed {
                    continue;
                }
                #[cfg(feature = "sql")]
                {
                    self.subs = subs;
                }
                // Conflicts of the new values against OTHER rows
                // (the row as currently stored is `cur_rowid`):
                // collect every conflicting rowid, then let the
                // statement's conflict action decide.
                let mut conflict_rows: AVec<i64> = AVec::new();
                // Every violated constraint in the pin's order, with
                // its action (v0.16): (is the rowid, action).
                let mut violated: AVec<(bool, ConflictAction, u32)> = AVec::new();
                // A rowid REPLACE runs after the index checks unless
                // the statement itself says REPLACE (as for INSERT).
                #[cfg(feature = "indexes")]
                let defer = ipk_act == ConflictAction::Replace
                    && conflict_action != ConflictAction::Replace
                    && !indexes.is_empty();
                #[cfg(not(feature = "indexes"))]
                let defer = false;
                let mut rowid_victim = None;
                if new_rowid != cur_rowid
                    && btree::seek_rowid(&mut self.conn.pager, root, new_rowid)
                        .await?
                        .is_some()
                {
                    if defer {
                        rowid_victim = Some(new_rowid);
                    } else {
                        conflict_rows.push(new_rowid);
                    }
                    violated.push((true, ipk_act, root));
                }
                #[cfg(feature = "indexes")]
                for ix in indexes.iter() {
                    let Some(key) = ix_key::<S::Error>(
                        ix,
                        new_rec.as_slice(),
                        new_rowid,
                        rowid_alias,
                        #[cfg(feature = "expr_index")]
                        &self.conn.env,
                    )?
                    else {
                        continue;
                    };
                    if ix.unique
                        && key_has_no_null(key.as_slice())
                        && let Some(other) = btree::index_first_with_prefix(
                            &mut self.conn.pager,
                            ix.root,
                            ix.desc.as_slice(),
                            key.as_slice(),
                        )
                        .await?
                        && other != cur_rowid
                    {
                        #[cfg(feature = "sql")]
                        violated.push((false, ix.act, ix.root));
                        #[cfg(not(feature = "sql"))]
                        violated.push((false, conflict_action, ix.root));
                        if !conflict_rows.iter().any(|r| *r == other) {
                            conflict_rows.push(other);
                        }
                    }
                }
                // The row at the new rowid is overwritten, unless an
                // index conflict deleted it before the rowid's turn.
                #[cfg(feature = "sql")]
                let mut over = true;
                if let Some(v) = rowid_victim {
                    if !conflict_rows.iter().any(|r| *r == v) {
                        conflict_rows.push(v);
                    } else {
                        #[cfg(feature = "sql")]
                        {
                            over = false;
                        }
                    }
                }
                let first_err = violated.as_slice().first().map(|(r, _, _)| {
                    if *r {
                        SchemaKind::DuplicateRowid
                    } else {
                        SchemaKind::UniqueViolation
                    }
                });
                // The first violated constraint that does not resolve
                // by REPLACE decides (v0.16; see `exec_insert_row_v07`).
                let decides = violated
                    .iter()
                    .find(|(_, a, _)| *a != ConflictAction::Replace)
                    .copied();
                let _ = first_err;
                if !conflict_rows.is_empty() {
                    match decides.map(|d| d.1) {
                        Some(ConflictAction::Ignore) => continue,
                        None => {
                            #[cfg(feature = "sql")]
                            {
                                stale = true;
                                #[cfg(feature = "triggers")]
                                let mut triggered = false;
                                for v in conflict_rows.iter() {
                                    #[cfg(feature = "triggers")]
                                    if self
                                        .replace_victim(
                                            *v,
                                            first_err.unwrap_or(SchemaKind::UniqueViolation),
                                        )
                                        .await?
                                    {
                                        triggered = true;
                                        continue;
                                    }
                                    self.delete_row_completely(
                                        root,
                                        rowid_alias,
                                        ncols,
                                        defaults.as_slice(),
                                        *v,
                                        !(over && self.overwrites(root, *v == new_rowid)),
                                    )
                                    .await?;
                                }
                                // DELETE triggers may have written the
                                // table: checked again, under ABORT.
                                #[cfg(feature = "triggers")]
                                if triggered
                                    && let Some(kind) = self
                                        .insert_conflict(
                                            root,
                                            new_rec.as_slice(),
                                            new_rowid,
                                            Some(cur_rowid),
                                        )
                                        .await?
                                {
                                    return Err(Error::Schema { kind });
                                }
                            }
                            #[cfg(not(feature = "sql"))]
                            {
                                return Err(Error::Schema {
                                    kind: first_err.unwrap_or(SchemaKind::UniqueViolation),
                                });
                            }
                        }
                        // ABORT, FAIL, ROLLBACK: the statement fails.
                        Some(a) => {
                            #[cfg(feature = "sql")]
                            self.fail_act.set(Some(a));
                            let _ = a;
                            // The pin's message names the key (v0.17, #54).
                            #[cfg(feature = "sql")]
                            return Err(match decides {
                                Some((true, _, _)) => self.conn.rowid_failed(&self.arena, root),
                                Some((false, _, r)) => self.conn.unique_failed(
                                    &self.arena,
                                    r,
                                    SchemaKind::UniqueViolation,
                                ),
                                None => Error::Schema {
                                    kind: SchemaKind::UniqueViolation,
                                },
                            });
                            #[cfg(not(feature = "sql"))]
                            {
                                let kind = match decides {
                                    Some((true, _, _)) => SchemaKind::DuplicateRowid,
                                    _ => SchemaKind::UniqueViolation,
                                };
                                return Err(Error::Schema { kind });
                            }
                        }
                    }
                }
                // v0.16 (`foreign_keys`): the old row's keys while it is
                // stored, the new row's as if it were gone (the pin
                // deletes it in between).
                #[cfg(feature = "foreign_keys")]
                let fk_rows = if self.fk_active() {
                    let lold = self.fk_row(wrow.rec.as_slice(), wrow.rowid, affs.as_slice());
                    let lnew = self.fk_row(new_rec.as_slice(), new_rowid, affs.as_slice());
                    let ch = Some((assigned.as_slice(), rowid_set));
                    self.fk_old_row(lold.as_slice(), wrow.rowid, ch).await?;
                    self.fk_new_row(lnew.as_slice(), new_rowid, Some(cur_rowid), ch)
                        .await?;
                    Some((lold, lnew))
                } else {
                    None
                };
                // Apply against the row as currently stored.
                self.rewrite_stored_row(
                    root,
                    rowid_alias,
                    cur_rec.as_slice(),
                    cur_rowid,
                    new_rec.as_slice(),
                    new_rowid,
                    (assigned.as_slice(), rowid_set),
                )
                .await?;
                // (Counted before its AFTER triggers: a RAISE(FAIL) of
                // theirs keeps the row, as on the pin.)
                #[cfg(feature = "sql")]
                if !applied {
                    self.conn.env.note_change();
                }
                applied = true;
                stale |= new_rowid != cur_rowid;
                #[cfg(feature = "foreign_keys")]
                if let Some((lold, lnew)) = &fk_rows {
                    self.fk_actions(
                        lold.as_slice(),
                        Some(lnew.as_slice()),
                        Some((assigned.as_slice(), rowid_set)),
                    )
                    .await?;
                    stale = true;
                }
                // RETURNING reads the row before the table's own AFTER
                // triggers run (v0.16 review fix: the pin's RETURNING
                // program comes before them, as for INSERT and
                // DELETE), and after the TEMP database's.
                #[cfg(feature = "temp_triggers")]
                if !self
                    .fire_ahead(
                        crate::sql::ast::TrigEvent::Update,
                        Some((assigned.as_slice(), rowid_set)),
                        Some((wrow.rec.as_slice(), wrow.rowid)),
                        Some((new_rec.as_slice(), new_rowid)),
                        false,
                    )
                    .await?
                {
                    cur_rec = new_rec;
                    cur_rowid = new_rowid;
                    continue;
                }
                #[cfg(feature = "sql")]
                if !returning.is_empty() {
                    let mut rd =
                        row_data_for(rowid_alias, affs.as_slice(), new_rec.as_slice(), new_rowid);
                    rd.subs = self.subs.clone();
                    let vals = self.eval_returning(returning.as_slice(), &rd).await?;
                    self.ret_rows.push(vals);
                    self.ret_rowids.push(Some(new_rowid));
                }
                #[cfg(feature = "triggers")]
                if self.fires(
                    crate::sql::ast::TrigTime::After,
                    crate::sql::ast::TrigEvent::Update,
                ) {
                    self.fire(
                        crate::sql::ast::TrigTime::After,
                        crate::sql::ast::TrigEvent::Update,
                        Some((assigned.as_slice(), rowid_set)),
                        Some((wrow.rec.as_slice(), wrow.rowid)),
                        Some((new_rec.as_slice(), new_rowid)),
                    )
                    .await?;
                }
                cur_rec = new_rec;
                cur_rowid = new_rowid;
            }
            let _ = applied;
        }
        #[cfg(feature = "triggers")]
        if let Some(e) = failed {
            return Err(self.failed_part_way(e));
        }
        #[cfg(feature = "foreign_keys")]
        self.fk_end_commit().await?;
        #[cfg(not(feature = "foreign_keys"))]
        if !self.conn.explicit_txn {
            auto_commit_all!(self.conn)?;
        }
        #[cfg(feature = "sql")]
        self.conn.env.finish(true);
        Ok(())
    }

    #[cfg(feature = "write")]
    async fn exec_delete(&mut self) -> Result<(), S::Error> {
        #[cfg(feature = "sql")]
        self.conn.env.pending.set(0);
        #[cfg(feature = "triggers")]
        self.load_triggers()?;
        let (root, rowid_alias, ncols, defaults, affs, filter) = match &self.plan {
            Plan::Delete {
                root,
                rowid_alias,
                ncols,
                defaults,
                affs,
                filter,
                ..
            } => (
                *root,
                *rowid_alias,
                *ncols,
                defaults.clone(),
                affs.clone(),
                filter.clone(),
            ),
            _ => unreachable!(),
        };
        #[cfg(feature = "indexes")]
        let indexes: AVec<IndexPlan> = match &self.plan {
            Plan::Delete { indexes, .. } => indexes.clone(),
            _ => unreachable!(),
        };
        #[cfg(feature = "foreign_keys")]
        self.fk_load(fkey::Event::Delete, true)?;
        // Every row, with nothing to do for each: the trees are emptied
        // whole (the pin's truncate optimization).
        let each = filter.is_some();
        #[cfg(feature = "sql")]
        let each = each || self.has_returning();
        #[cfg(feature = "triggers")]
        let each = each || self.trig.is_some();
        #[cfg(feature = "foreign_keys")]
        let each = each || self.fk_active();
        let mut rows = AVec::new();
        let scanned = if each {
            self.scan_write_rows_into(
                root,
                rowid_alias,
                ncols,
                defaults.as_slice(),
                affs.as_slice(),
                &filter,
                &mut rows,
            )
            .await
        } else {
            let n = self
                .clear_table(
                    root,
                    #[cfg(feature = "indexes")]
                    indexes.as_slice(),
                )
                .await?;
            #[cfg(feature = "sql")]
            self.conn.env.pending.set(n);
            let _ = n;
            Ok(())
        };
        #[cfg(not(feature = "triggers"))]
        scanned?;
        #[cfg(feature = "sql")]
        let returning = match &self.plan {
            Plan::Delete { returning, .. } => returning.clone(),
            _ => unreachable!(),
        };
        // A trigger program's one-pass DELETE keeps the rows its
        // WHERE passed before failing (`one_pass`).
        #[cfg(feature = "triggers")]
        let failed = match scanned {
            Ok(()) => None,
            Err(e)
                if self.one_pass(
                    crate::sql::ast::TrigEvent::Delete,
                    None,
                    filter.as_ref(),
                    false,
                ) =>
            {
                Some(e)
            }
            Err(e) => return Err(e),
        };
        // The index a one-pass DELETE walks gives up a row's entry last,
        // after the row itself (the pin's `iIdxNoSeek`).
        #[cfg(feature = "expr_index")]
        let walked = match &self.plan {
            Plan::Delete {
                access: Some(a), ..
            } if a.one_pass => a.root,
            _ => 0,
        };
        #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
        let walked = 0;
        for snap_row in rows.iter() {
            // v0.16 (`triggers`): with triggers each row is read again
            // when its turn comes (gone: skipped), BEFORE DELETE
            // triggers see it, and it is read once more after them;
            // AFTER DELETE triggers see the row as first read.
            #[cfg(feature = "triggers")]
            let (old_row, cur_row);
            #[cfg(feature = "triggers")]
            let wrow = if self.trig.is_some() {
                let Some(r) = self
                    .reload_write_row(root, ncols, defaults.as_slice(), snap_row.rowid)
                    .await?
                else {
                    continue;
                };
                old_row = Some(r);
                let Some(old_row) = &old_row else {
                    continue;
                };
                if self.fires(
                    crate::sql::ast::TrigTime::Before,
                    crate::sql::ast::TrigEvent::Delete,
                ) {
                    if !self
                        .fire(
                            crate::sql::ast::TrigTime::Before,
                            crate::sql::ast::TrigEvent::Delete,
                            None,
                            Some((old_row.rec.as_slice(), old_row.rowid)),
                            None,
                        )
                        .await?
                    {
                        continue;
                    }
                    let Some(r) = self
                        .reload_write_row(root, ncols, defaults.as_slice(), snap_row.rowid)
                        .await?
                    else {
                        continue;
                    };
                    cur_row = r;
                    &cur_row
                } else {
                    old_row
                }
            } else {
                old_row = None;
                snap_row
            };
            #[cfg(not(feature = "triggers"))]
            let wrow = snap_row;
            // v0.16 (`foreign_keys`): an earlier row's actions may have
            // deleted or changed this one; its keys are checked while
            // it is stored, its actions run once it is gone.
            #[cfg(feature = "foreign_keys")]
            let fk_now;
            #[cfg(feature = "foreign_keys")]
            let (wrow, fk_old) = if self.fk_active() {
                let Some(r) = self
                    .reload_write_row(root, ncols, defaults.as_slice(), wrow.rowid)
                    .await?
                else {
                    continue;
                };
                fk_now = r;
                let lrow = self.fk_row(fk_now.rec.as_slice(), fk_now.rowid, affs.as_slice());
                self.fk_old_row(lrow.as_slice(), fk_now.rowid, None).await?;
                (&fk_now, Some(lrow))
            } else {
                (wrow, None)
            };
            #[cfg(feature = "indexes")]
            let mut held: Option<(&IndexPlan, AVec<u8>)> = None;
            #[cfg(feature = "indexes")]
            for ix in indexes.iter() {
                let Some(key) = ix_key::<S::Error>(
                    ix,
                    wrow.rec.as_slice(),
                    wrow.rowid,
                    rowid_alias,
                    #[cfg(feature = "expr_index")]
                    &self.conn.env,
                )?
                else {
                    continue;
                };
                let payload = encode_index_payload(key.as_slice(), wrow.rowid);
                if ix.root == walked {
                    held = Some((ix, payload));
                    continue;
                }
                btree::index_delete(
                    &mut self.conn.pager,
                    ix.root,
                    payload.as_slice(),
                    ix.desc.as_slice(),
                )
                .await?;
            }
            btree::btree_delete(&mut self.conn.pager, root, wrow.rowid).await?;
            #[cfg(feature = "indexes")]
            if let Some((ix, payload)) = held {
                btree::index_delete(
                    &mut self.conn.pager,
                    ix.root,
                    payload.as_slice(),
                    ix.desc.as_slice(),
                )
                .await?;
            }
            #[cfg(feature = "sql")]
            self.conn.env.note_change();
            #[cfg(feature = "foreign_keys")]
            if let Some(lrow) = &fk_old {
                self.fk_actions(lrow.as_slice(), None, None).await?;
            }
            // RETURNING reads the row's pre-delete values, its
            // subqueries the table with this row (and every
            // earlier one) gone — the pin evaluates it after the
            // row's delete (v0.16 review fix: it ran before).
            // (The row the BEFORE triggers were given, whatever they
            // did to it: the pin does not read it again.)
            #[cfg(feature = "triggers")]
            let wrow = old_row.as_ref().unwrap_or(wrow);
            #[cfg(feature = "temp_triggers")]
            if let Some(o) = &old_row {
                let old = Some((o.rec.as_slice(), o.rowid));
                if !self
                    .fire_ahead(crate::sql::ast::TrigEvent::Delete, None, old, None, false)
                    .await?
                {
                    continue;
                }
            }
            #[cfg(feature = "sql")]
            if !returning.is_empty() {
                let rd = row_data_for(
                    rowid_alias,
                    affs.as_slice(),
                    wrow.rec.as_slice(),
                    wrow.rowid,
                );
                let vals = self.eval_returning(returning.as_slice(), &rd).await?;
                self.ret_rows.push(vals);
                self.ret_rowids.push(Some(wrow.rowid));
            }
            #[cfg(feature = "triggers")]
            if let Some(o) = &old_row
                && self.fires(
                    crate::sql::ast::TrigTime::After,
                    crate::sql::ast::TrigEvent::Delete,
                )
            {
                self.fire(
                    crate::sql::ast::TrigTime::After,
                    crate::sql::ast::TrigEvent::Delete,
                    None,
                    Some((o.rec.as_slice(), o.rowid)),
                    None,
                )
                .await?;
            }
        }
        #[cfg(feature = "triggers")]
        if let Some(e) = failed {
            return Err(self.failed_part_way(e));
        }
        #[cfg(feature = "foreign_keys")]
        self.fk_end_commit().await?;
        #[cfg(not(feature = "foreign_keys"))]
        if !self.conn.explicit_txn {
            auto_commit_all!(self.conn)?;
        }
        // (`PRAGMA count_changes` counts the rows the WHERE found.)
        #[cfg(feature = "pragma_settings")]
        if each {
            self.count.0 = rows.len() as i64 - self.conn.env.pending.get();
        }
        #[cfg(feature = "sql")]
        self.conn.env.finish(true);
        Ok(())
    }

    /// Empty the table rooted at `root` and its indexes, in the pin's
    /// order; how many rows it held.
    #[cfg(feature = "write")]
    async fn clear_table(
        &mut self,
        root: u32,
        #[cfg(feature = "indexes")] indexes: &[IndexPlan],
    ) -> Result<i64, S::Error> {
        let pager = &mut self.conn.pager;
        let mut n = 0;
        // A WITHOUT ROWID table (v0.16) is one of its own indexes.
        #[cfg(feature = "without_rowid")]
        let rows = pager.wr.table_of(root).is_none() || !indexes.iter().any(|ix| ix.root == root);
        #[cfg(not(feature = "without_rowid"))]
        let rows = true;
        if rows {
            n = btree::clear_tree(pager, root, false).await?;
        }
        #[cfg(feature = "indexes")]
        for ix in indexes {
            let held = btree::clear_tree(pager, ix.root, false).await?;
            if ix.root == root {
                n = held;
            }
        }
        #[cfg(feature = "without_rowid")]
        pager.wr.kill_all(root);
        Ok(n)
    }

    /// Delete the statistics rows of a dropped table (`col` 0, the
    /// `tbl` column) or index (`col` 1, `idx`) from every
    /// `sqlite_stat1` .. `sqlite_stat4` table the database has, as
    /// the pin's DROP TABLE / DROP INDEX do (v0.16 review fix,
    /// ungated: hipp left them, so a later table of the same name
    /// inherited made-up statistics). `name` is the name as stored
    /// in the schema, compared exactly, as the pin's `tbl = name`.
    #[cfg(any(feature = "write", feature = "indexes"))]
    async fn clear_stat_rows(&mut self, col: usize, name: &[u8]) -> Result<(), S::Error> {
        for stat in [
            b"sqlite_stat1",
            b"sqlite_stat2",
            b"sqlite_stat3",
            b"sqlite_stat4",
        ] {
            let Some(t) = self.conn.catalog.find(&self.conn.catalog_arena, stat) else {
                continue;
            };
            let root = t.root;
            self.delete_stats(root, col, name).await?;
        }
        Ok(())
    }

    /// Delete the rows of the statistics table at `root` whose column
    /// `col` is exactly `name`.
    #[cfg(any(feature = "write", feature = "indexes"))]
    async fn delete_stats(&mut self, root: u32, col: usize, name: &[u8]) -> Result<(), S::Error> {
        let mut gone = AVec::new();
        let mut cursor = ScanCursor::new(root);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), col + 1)?;
            if matches!(values.as_slice().get(col), Some(Value::Text(n)) if *n == name) {
                gone.push(rowid);
            }
        }
        for r in gone.iter() {
            btree::btree_delete(&mut self.conn.pager, root, *r).await?;
        }
        Ok(())
    }

    /// `DROP TABLE` (v0.5): free every page of the table B-tree
    /// and of each of its indexes (B-tree pages + overflow
    /// chains) to the freelist, then remove the schema rows.
    /// Collection happens before any freeing, so the traversals
    /// see intact trees.
    #[cfg(feature = "write")]
    async fn exec_drop_table(&mut self) -> Result<(), S::Error> {
        let (root, index_roots, seq) = match &self.plan {
            Plan::DropTable {
                root,
                index_roots,
                seq,
            } => (*root, index_roots.clone(), seq.clone()),
            _ => unreachable!(),
        };
        let Some(root) = root else {
            return Ok(()); // IF EXISTS no-op
        };
        let Ast::DropTable { name, .. } = &self.ast else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        // v0.16 (`foreign_keys`): the pin's implicit DELETE first.
        #[cfg(feature = "foreign_keys")]
        self.fk_drop(name_b.as_slice()).await?;
        // The TEMP triggers on it go with it too (v0.17, #57).
        #[cfg(feature = "temp_triggers")]
        self.conn.drop_foreign(name_b.as_slice()).await?;
        // Schema rowids: the table's own row plus every index
        // row it owns (explicit and implicit alike).
        let mut schema_rowids = AVec::new();
        let mut trigger_rowids = AVec::new();
        let mut stored: Option<AVec<u8>> = None;
        {
            let mut cursor = ScanCursor::new(1);
            let mut buf = AVec::new();
            while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
                if values.len() >= 3 {
                    let is_table_row = matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"table"))
                        && matches!(&values.as_slice()[1], Value::Text(n) if eq_ci(n, name_b.as_slice()));
                    if is_table_row && let Value::Text(n) = &values.as_slice()[1] {
                        stored = Some(copy_vec(n));
                    }
                    // Its indexes and (v0.16, every profile) its
                    // triggers go with it, as on the pin.
                    let is_index_row = matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"index") || eq_ci(t, b"trigger"))
                        && matches!(&values.as_slice()[2], Value::Text(n) if eq_ci(n, name_b.as_slice()));
                    // (Not a TEMP trigger on a main table of the name,
                    // v0.17, #57.)
                    #[cfg(feature = "temp_triggers")]
                    let is_index_row = is_index_row
                        && !matches!(&values.as_slice()[1], Value::Text(n) if self.conn.is_foreign_trigger(n));
                    if is_table_row || is_index_row {
                        if matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"trigger")) {
                            trigger_rowids.push(rowid);
                        } else {
                            schema_rowids.push(rowid);
                        }
                    }
                }
            }
        }
        // The pin's order: the statistics (the table may be one of
        // theirs), the triggers' schema rows, newest first, the
        // AUTOINCREMENT row, the other schema rows, then each tree,
        // largest root first.
        if let Some(n) = &stored {
            self.clear_stat_rows(0, n.as_slice()).await?;
        }
        while let Some(r) = trigger_rowids.pop() {
            btree::btree_delete(&mut self.conn.pager, 1, r).await?;
        }
        if let Some((sroot, tname)) = &seq {
            self.drop_seq_row(*sroot, tname.as_slice()).await?;
        }
        for r in schema_rowids.iter() {
            btree::btree_delete(&mut self.conn.pager, 1, *r).await?;
        }
        let mut roots: AVec<u32> = AVec::new();
        roots.push(root);
        for ir in index_roots.iter() {
            // A WITHOUT ROWID table's key is the table's tree (v0.16).
            if *ir != root {
                roots.push(*ir);
            }
        }
        crate::arena::sort_by(roots.as_mut_slice(), &mut |a, b| b.cmp(a));
        for r in roots.iter() {
            self.drop_root(*r).await?;
        }
        self.drop_table_end().await
    }

    /// Free the tree rooted at `root`. In an auto-vacuum file (v0.16,
    /// `autovacuum`) the largest root moves into its slot, its schema
    /// row following it.
    #[cfg(any(feature = "write", feature = "indexes"))]
    async fn drop_root(&mut self, root: u32) -> Result<(), S::Error> {
        let pager = &mut self.conn.pager;
        #[cfg(feature = "autovacuum")]
        {
            let moved = crate::autovac::drop_tree(pager, root).await?;
            if moved != 0 {
                crate::autovac::schema_set_root(pager, moved, root).await?;
            }
            Ok(())
        }
        #[cfg(not(feature = "autovacuum"))]
        {
            btree::clear_tree(pager, root, true).await?;
            Ok(())
        }
    }

    /// Remove a dropped AUTOINCREMENT table's `sqlite_sequence` row.
    #[cfg(feature = "write")]
    async fn drop_seq_row(&mut self, sroot: u32, tname: &[u8]) -> Result<(), S::Error> {
        let mut gone = AVec::new();
        let mut cursor = ScanCursor::new(sroot);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 1)?;
            if matches!(values.as_slice().first(), Some(Value::Text(n)) if *n == tname) {
                gone.push(rowid);
            }
        }
        for r in gone.iter() {
            btree::btree_delete(&mut self.conn.pager, sroot, *r).await?;
        }
        Ok(())
    }

    /// DROP TABLE's end: the schema cookie, then the commit.
    #[cfg(feature = "write")]
    async fn drop_table_end(&mut self) -> Result<(), S::Error> {
        self.conn.pager.bump_schema_cookie();
        #[cfg(feature = "foreign_keys")]
        {
            self.fk_end_commit().await?;
            if core::mem::take(&mut self.conn.fk.drop_counted) {
                self.conn.env.finish(true);
            }
        }
        #[cfg(not(feature = "foreign_keys"))]
        if !self.conn.explicit_txn {
            auto_commit_all!(self.conn)?;
        }
        Ok(())
    }

    /// The v0.3 secondary-index scan: resolve the lookup's
    /// rowids once, then fetch each row by rowid.
    #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
    async fn step_scan_index(&mut self) -> Result<Step, S::Error> {
        let (table_root, idx_root, desc, probe) = {
            let Plan::Scan { root, access, .. } = &self.plan else {
                unreachable!()
            };
            match access {
                Access::Index {
                    root: ir,
                    desc,
                    probe,
                } => (*root, *ir, desc.clone(), probe.clone()),
                _ => unreachable!(),
            }
        };
        if !self.index_loaded {
            let probe1 = [probe];
            self.index_rowids = btree::index_prefix_rowids(
                &mut self.conn.pager,
                idx_root,
                desc.as_slice(),
                &probe1,
            )
            .await?;
            self.index_pos = 0;
            self.index_loaded = true;
        }
        loop {
            if self.index_pos >= self.index_rowids.len() {
                self.phase = Phase::Done;
                self.current_rowid = None;
                return Ok(Step::Done);
            }
            let rowid = self.index_rowids.as_slice()[self.index_pos];
            self.index_pos += 1;
            let found = btree::seek_rowid(&mut self.conn.pager, table_root, rowid).await?;
            if let Some(payload) = found {
                self.row_buf = payload;
                self.project_current(rowid)?;
                self.phase = Phase::Running;
                return Ok(Step::Row);
            }
            // An index entry without a table row cannot occur in a
            // consistent file; skip it rather than tear.
        }
    }

    async fn step_scan(&mut self) -> Result<Step, S::Error> {
        // The bytecode VM (ADR 0005 Stage 2).
        #[cfg(feature = "vm")]
        if let Some(r) = Box::pin(self.vm_step()).await {
            return r;
        }
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        // Per-row checkpoint rewind (§7.5.2): the previous row's
        // arena temporaries die before the next row is decoded.
        self.arena.rewind(self.row_ckpt);
        #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
        {
            let is_index = matches!(
                &self.plan,
                Plan::Scan {
                    access: Access::Index { .. },
                    ..
                }
            );
            if is_index {
                return self.step_scan_index().await;
            }
        }
        let Plan::Scan { root, access, .. } = &self.plan else {
            unreachable!()
        };
        let root = *root;
        enum SimpleAccess {
            FullScan,
            Rowid(i64),
            Empty,
        }
        let access = match access {
            Access::FullScan => SimpleAccess::FullScan,
            Access::Rowid(r) => SimpleAccess::Rowid(*r),
            Access::Empty => SimpleAccess::Empty,
            #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
            Access::Index { .. } => unreachable!(),
        };
        match access {
            SimpleAccess::Empty => {
                self.phase = Phase::Done;
                self.current_rowid = None;
                Ok(Step::Done)
            }
            SimpleAccess::Rowid(want) => {
                if self.phase == Phase::Running {
                    // The single matching row was already produced.
                    self.phase = Phase::Done;
                    self.current_rowid = None;
                    return Ok(Step::Done);
                }
                let found = btree::seek_rowid(&mut self.conn.pager, root, want).await?;
                match found {
                    None => {
                        self.phase = Phase::Done;
                        self.current_rowid = None;
                        Ok(Step::Done)
                    }
                    Some(payload) => {
                        self.row_buf = payload;
                        self.project_current(want)?;
                        self.phase = Phase::Running;
                        Ok(Step::Row)
                    }
                }
            }
            SimpleAccess::FullScan => {
                if self.cursor.is_none() {
                    self.cursor = Some(ScanCursor::new(root));
                }
                let cursor = self.cursor.as_mut().expect("just set");
                let next = cursor
                    .next_row_into(&mut self.conn.pager, &mut self.row_buf)
                    .await?;
                let Some(rowid) = next else {
                    self.phase = Phase::Done;
                    self.current_rowid = None;
                    return Ok(Step::Done);
                };
                self.project_current(rowid)?;
                self.phase = Phase::Running;
                Ok(Step::Row)
            }
        }
    }

    /// Decode `row_buf` (the payload of the row at `rowid`) into
    /// the current-row values, applying the plan's projection and
    /// read-side affinity rules. Shared by the scan and rowid-seek
    /// access paths.
    fn project_current(&mut self, rowid: i64) -> Result<(), S::Error> {
        let Plan::Scan {
            rowid_alias,
            ncols,
            out,
            aff,
            defaults,
            ..
        } = &self.plan
        else {
            unreachable!()
        };
        let mut dec: AVec<Value<'_>> = AVec::new();
        crate::record::decode_record_into::<S::Error>(self.row_buf.as_slice(), *ncols, &mut dec)?;
        self.current.clear();
        for (j, idx) in out.iter().enumerate() {
            if *idx == ROWID_COL || Some(*idx) == *rowid_alias {
                self.current.push(OwnedValue::Integer(rowid));
                continue;
            }
            let mut v = if *idx < dec.len() {
                OwnedValue::from_value(dec.as_slice()[*idx])
            } else {
                defaults.as_slice()[*idx].clone()
            };
            // Read-side affinity forcing (§5.5): REAL columns
            // yield reals even when the record stores an integer.
            if aff.as_slice()[j] == crate::record::Affinity::Real
                && let OwnedValue::Integer(i) = v
            {
                v = OwnedValue::Real(i as f64);
            }
            self.current.push(v);
        }
        self.current_rowid = Some(rowid);
        Ok(())
    }

    // ---------------- v0.4 query execution ----------------

    #[cfg(feature = "query")]
    async fn step_query(&mut self) -> Result<Step, S::Error> {
        // The bytecode VM (ADR 0005 Stage 2): a program's `Host`
        // hands the step back here.
        #[cfg(feature = "vm")]
        if let Some(r) = Box::pin(self.vm_step()).await {
            return r;
        }
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        // The flip probe (ADR 0005 Stage 2, unit `vm_shrink`;
        // build-only, never run: `cargo xtask flip-probe`): with the VM the
        // only SELECT path, today's read executor is cut off here, so
        // LTO drops it. Rows a statement loaded itself (PRAGMA,
        // EXPLAIN QUERY PLAN, plain EXPLAIN) are still served below.
        #[cfg(all(feature = "vm", any(hipp_flip_probe, hipp_s3_probe)))]
        if !self.query_loaded {
            return Err(Error::VmFallback);
        }
        // A plan that streams (v0.17, `sql`) returns each row as its
        // join makes it; a blocking one's rows land in `query_rows`.
        #[cfg(all(
            feature = "sql",
            not(all(feature = "vm", any(hipp_flip_probe, hipp_s3_probe)))
        ))]
        if !self.query_loaded {
            // Boxed: the step future (re-entered once per trigger
            // level) stays small.
            if self.stream.is_none() {
                self.stream = Box::pin(self.stream_open()).await?;
            }
            if let Some(mut s) = self.stream.take() {
                match Box::pin(self.stream_step(&mut s)).await {
                    Ok(true) => {
                        self.stream = Some(s);
                        self.phase = Phase::Running;
                        return Ok(Step::Row);
                    }
                    Ok(false) => {
                        self.conn.stream_left = None;
                        self.query_loaded = true;
                        self.query_pos = 0;
                    }
                    Err(e) => {
                        // Stepped again, the statement starts over.
                        self.conn.stream_left = None;
                        self.phase = Phase::Fresh;
                        return Err(e);
                    }
                }
            }
        }
        #[cfg(not(all(feature = "vm", any(hipp_flip_probe, hipp_s3_probe))))]
        if !self.query_loaded {
            self.run_query().await?;
            self.query_loaded = true;
            self.query_pos = 0;
        }
        // (The error after a compound merge's rows, #58: stepped
        // again, the statement starts over.)
        #[cfg(feature = "sql")]
        if self.query_pos >= self.query_rows.len()
            && let Some(e) = self.query_err.take()
        {
            self.query_rows.clear();
            self.query_rowids.clear();
            self.query_pos = 0;
            self.query_loaded = false;
            self.phase = Phase::Fresh;
            return Err(e);
        }
        if self.query_pos >= self.query_rows.len() {
            self.phase = Phase::Done;
            self.current_rowid = None;
            return Ok(Step::Done);
        }
        self.current = self.query_rows.as_slice()[self.query_pos].clone();
        self.current_rowid = self.query_rowids.as_slice()[self.query_pos];
        self.query_pos += 1;
        self.phase = Phase::Running;
        Ok(Step::Row)
    }

    /// Materialise a v0.4 query end to end (SPEC §5.7's
    /// tree-walking executor, materialising flavour): scan every
    /// source, nested-loop join, filter, group/project, distinct,
    /// sort, limit. The plan's fast paths keep the common
    /// single-table scans off this code entirely.
    #[cfg(feature = "query")]
    async fn run_query(&mut self) -> Result<(), S::Error> {
        let Plan::Query(qp) = &self.plan else {
            unreachable!()
        };
        // The plan is shared, not deep-copied, per execution.
        let qp = alloc::rc::Rc::clone(qp);
        #[cfg(feature = "sql")]
        if !qp.compound.is_empty() || !qp.values.is_empty() {
            return self.run_query_compound(&qp).await;
        }
        // v0.17 (`sql`): one executor, the async one (the streamed
        // plans and their blocking modes use it too); the synchronous
        // v0.4 executor below serves the builds without `sql`.
        #[cfg(feature = "sql")]
        {
            self.run_query_sub(&qp).await
        }
        #[cfg(not(feature = "sql"))]
        {
            // LIMIT / OFFSET first: the pin computes them before
            // the scan, so a bad one errors even over no rows.
            let window = self.limit_window(&qp.limit, &qp.offset).await?;
            let src_rows = self
                .materialise_query_sources(qp.sources.as_slice())
                .await?;
            // Nested-loop join + WHERE, then group / project: the
            // synchronous v0.4 executor (no subqueries in the plan).
            let mut rows: AVec<RowData> = AVec::new();
            join_all::<S::Error>(&self.conn.env, &qp, src_rows.as_slice(), &mut rows)?;
            let produced = project_rows::<S::Error>(
                &self.conn.env,
                &qp,
                rows.as_slice(),
                // (`project_rows` keeps a DISTINCT's duplicates.)
                group_cap(
                    qp.group_by.as_slice(),
                    qp.order_by.as_slice(),
                    qp.sources.as_slice(),
                    window,
                    0,
                )
                .filter(|_| !qp.distinct),
                pre_skip(
                    qp.items.as_slice(),
                    qp.group_by.as_slice(),
                    qp.order_by.as_slice(),
                    qp.sources.as_slice(),
                    (qp.distinct, qp.has_agg),
                    (0, 0),
                    (window.0, window.0.saturating_add(window.1)),
                ),
                self.conn.pager.text_enc(),
            )?;
            self.finish_produced(&qp, produced, window);
            Ok(())
        }
    }

    /// Evaluate a plan's LIMIT / OFFSET (v0.16) into the row
    /// window `(skip, take)`: each expression evaluates once,
    /// against the empty row (it was planned against an empty
    /// scope), and must pass the pin's `MustBeInt` conversion
    /// (`query::limit_int`). A negative LIMIT means no limit and
    /// a negative OFFSET means none; counts beyond the address
    /// space saturate rather than wrap on 32-bit targets.
    #[cfg(feature = "query")]
    async fn limit_window(
        &mut self,
        limit: &Option<RExpr>,
        offset: &Option<RExpr>,
    ) -> Result<(usize, usize), S::Error> {
        let mut vals = [None, None];
        for (i, (slot, e)) in vals.iter_mut().zip([limit, offset]).enumerate() {
            let Some(e) = e else { continue };
            #[cfg(feature = "sql")]
            let v = self.eval_row_sub(e, &RowData::empty()).await?;
            #[cfg(not(feature = "sql"))]
            let v = crate::query::eval::<S::Error>(
                e,
                &Ctx::of(&RowData::empty()).with(&self.conn.env),
            )?;
            let n = crate::query::limit_int::<S::Error>(v)?;
            // LIMIT 0 ends the statement before its OFFSET is
            // computed (the pin's `OP_IfNot` on the limit register;
            // v0.17 fix: `LIMIT 0 OFFSET <failing>` failed).
            if n == 0 && i == 0 {
                return Ok((0, 0));
            }
            *slot = Some(n);
        }
        let [lim, off] = vals;
        let take = match lim {
            Some(l) if l >= 0 => usize::try_from(l).unwrap_or(usize::MAX),
            _ => usize::MAX,
        };
        let skip = match off {
            Some(o) if o > 0 => usize::try_from(o).unwrap_or(usize::MAX),
            _ => 0,
        };
        Ok((skip, take))
    }

    /// Scan one query source's rows into memory (v0.4 executor
    /// step 1, shared by the subquery path): decoded values with
    /// defaults materialised and read-side REAL forcing (§5.5).
    #[cfg(all(feature = "query", not(feature = "sql")))]
    async fn materialise_query_sources(
        &mut self,
        sources: &[SourcePlan],
    ) -> Result<AVec<AVec<(AVec<OwnedValue>, Option<i64>)>>, S::Error> {
        let mut src_rows: AVec<AVec<(AVec<OwnedValue>, Option<i64>)>> = AVec::new();
        for sp in sources.iter() {
            // Derived sources execute through the subquery
            // path (materialise_sources_sub); reaching one here
            // is a dispatch bug, refused rather than misread.
            if sp.derived.is_some() {
                return Err(Error::Unsupported);
            }
            #[cfg(feature = "sql")]
            if sp.rec != 0 {
                return Err(Error::Unsupported);
            }
            // v0.16: a TEMP table read by a main statement.
            #[cfg(feature = "sql")]
            if sp.temp {
                let rows = self.scan_temp(sp).await?;
                src_rows.push(rows);
                continue;
            }
            // v0.16 (`expr_index`): the rows an index finds.
            #[cfg(feature = "expr_index")]
            if let Some(acc) = &sp.access {
                let rows = self.access_rows(sp, acc, &RowData::empty()).await?;
                src_rows.push(rows);
                continue;
            }
            src_rows.push(self.scan_source(sp).await?);
        }
        Ok(src_rows)
    }

    /// Every row of the plain table source `sp`, in rowid order
    /// (`decode_source_row` each).
    #[cfg(feature = "query")]
    async fn scan_source(
        &mut self,
        sp: &SourcePlan,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // A table of another database planned as main's (v0.17,
        // `attach`: an OR branch's or an automatic index's scan).
        #[cfg(all(feature = "attach", feature = "expr_index"))]
        if sp.temp {
            return Box::pin(self.scan_temp(sp)).await;
        }
        let mut rows = AVec::new();
        let mut cursor = ScanCursor::new(sp.root);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let mut vals = AVec::new();
            decode_source_row::<S::Error>(sp, buf.as_slice(), rowid, &mut vals)?;
            rows.push((vals, Some(rowid)));
        }
        Ok(rows)
    }

    /// Materialise query sources for the async paths (v0.9):
    /// like `materialise_query_sources`, but a derived source
    /// executes its subplan against `outer` (the empty row at
    /// statement level) and contributes rowid-less rows.
    #[cfg(feature = "sql")]
    async fn materialise_sources_sub(
        &mut self,
        sources: &[SourcePlan],
        outer: &RowData,
        need: Option<usize>,
    ) -> Result<AVec<AVec<(AVec<OwnedValue>, Option<i64>)>>, S::Error> {
        #[cfg(not(feature = "sql"))]
        let _ = (outer, need);
        let mut src_rows: AVec<AVec<(AVec<OwnedValue>, Option<i64>)>> = AVec::new();
        for sp in sources.iter() {
            // v0.16 (`json`): a JSON table-valued function's rows —
            // computed in the join when its arguments read a source
            // to its left (`join_step`).
            #[cfg(any(feature = "json", feature = "vtab"))]
            if sp.tvf != 0 {
                if sp.tvf & crate::query::TVF_LATERAL != 0 {
                    src_rows.push(AVec::new());
                    continue;
                }
                let mut padded = outer.clone();
                pad_sources(&mut padded, sources);
                let need = if src_rows.is_empty() { need } else { None };
                let rows = self.json_tvf_rows(sp, &padded, need).await?;
                src_rows.push(rows);
                continue;
            }
            // v0.16: a recursive reference's one row.
            #[cfg(feature = "sql")]
            if sp.rec != 0 {
                let mut rows = AVec::new();
                if let Some((_, r)) = self.rec_rows.iter().rev().find(|(id, _)| *id == sp.rec) {
                    rows.push((r.clone(), None));
                }
                src_rows.push(rows);
                continue;
            }
            // v0.17 (`planner`): a FROM subquery of constant rows read
            // through an automatic index: its rows in the index's order.
            #[cfg(feature = "planner")]
            if sp.derived.is_some()
                && join::sub_rows(sp).is_some()
                && let Some(ai) = sp.access.as_deref().and_then(|a| a.auto.as_deref())
            {
                src_rows.push(alloc::boxed::Box::pin(self.auto_rows(sp, ai, outer)).await?);
                continue;
            }
            #[cfg(feature = "sql")]
            {
                if let Some(d) = &sp.derived {
                    // `need` bounds the first source only (the outer
                    // loop the reader stops early).
                    let need = if src_rows.is_empty() { need } else { None };
                    #[cfg(feature = "planner")]
                    let back = d.backwards;
                    #[cfg(not(feature = "planner"))]
                    let back = false;
                    #[cfg(feature = "pragma_settings")]
                    let back = back || xindex::flipped(sp);
                    let need = if back { None } else { need };
                    let inner = if d.mat != 0 {
                        self.shared_rows(d, outer, need).await?
                    } else {
                        self.exec_subplan_need(d, outer, need).await?
                    };
                    let mut rows = AVec::new();
                    for r in inner.iter() {
                        let mut r = r.clone();
                        crate::rules::real_row(r.as_mut_slice(), d.real_cols.as_slice());
                        rows.push((r, None));
                    }
                    if back {
                        rows.as_mut_slice().reverse();
                    }
                    src_rows.push(rows);
                    continue;
                }
            }
            // v0.16: a TEMP table read by a main statement (v0.17,
            // `attach`: one with an access path reads through it).
            #[cfg(feature = "sql")]
            if sp.temp && !planned_foreign(sp) {
                let rows = self.scan_temp(sp).await?;
                src_rows.push(rows);
                continue;
            }
            // v0.17 (`planner`): an automatic index's rows, in its
            // order (probed per combination in `join_step`).
            #[cfg(feature = "planner")]
            if let Some(ai) = sp.access.as_deref().and_then(|a| a.auto.as_deref()) {
                src_rows.push(alloc::boxed::Box::pin(self.auto_rows(sp, ai, outer)).await?);
                continue;
            }
            // v0.16 (`expr_index`): the rows an index finds, for
            // the enclosing row (a lateral path's rows are found per
            // combination, in `join_step`).
            #[cfg(feature = "expr_index")]
            if let Some(acc) = &sp.access {
                let rows = if acc.lateral {
                    AVec::new()
                } else {
                    // The probes evaluate on the outer row padded to
                    // the core's width, where a subquery in them
                    // finds its own slots.
                    let mut padded = outer.clone();
                    pad_sources(&mut padded, sources);
                    self.access_rows(sp, acc, &padded).await?
                };
                src_rows.push(rows);
                continue;
            }
            src_rows.push(self.scan_source(sp).await?);
        }
        Ok(src_rows)
    }

    /// LIMIT 0 (`window`'s take): the query computes nothing and
    /// returns no row, as the pin jumps past its whole loop (v0.17
    /// fix: a FROM-less, compound or window query computed its
    /// terms and could fail).
    #[cfg(feature = "sql")]
    fn limit_zero(&mut self, window: (usize, usize)) -> bool {
        let z = window.1 == 0;
        if z {
            self.query_rows.clear();
            self.query_rowids.clear();
        }
        z
    }

    /// Execute a compound / VALUES-core top-level query (v0.9):
    /// each core's rows through the async core path, combined
    /// left to right, then the compound ORDER BY / LIMIT.
    #[cfg(feature = "sql")]
    async fn run_query_compound(&mut self, qp: &QueryPlan) -> Result<(), S::Error> {
        let window = self.limit_window(&qp.limit, &qp.offset).await?;
        if self.limit_zero(window) {
            return Ok(());
        }
        // Under a LIMIT, the pin's merge pulls each core only as far
        // as it needs (#58: `session::merge`).
        if let Some(t) = self.merge_tree(qp, window) {
            return self.run_merge(qp, t).await;
        }
        // The OFFSET skips rows before their columns are computed
        // (`pre_skip`) across a UNION ALL chain's cores.
        let chain = qp.comp_order.is_empty()
            && qp
                .compound
                .iter()
                .all(|(op, _)| *op == crate::sql::CompoundOp::UnionAll);
        let bounds = |c: &QueryPlan, seen: usize| {
            arm_bounds(
                c.items.as_slice(),
                c.group_by.as_slice(),
                c.order_by.as_slice(),
                c.sources.as_slice(),
                (c.distinct, c.has_agg, chain),
                window,
                ((0, 0), seen),
            )
        };
        // (Each core's top-N sorter: `arm_keys`.)
        let lim = window.0.saturating_add(window.1);
        let ops: AVec<crate::sql::CompoundOp> = qp.compound.iter().map(|(op, _)| *op).collect();
        let mut head = AVec::new();
        let mut seen = 0usize;
        let mut tails = AVec::new();
        let mut cores = AVec::new();
        let tail = qp.compound.iter().map(|(op, c)| (Some(*op), &**c));
        for (k, (op, core)) in core::iter::once((None, qp)).chain(tail).enumerate() {
            let (cap, pre) = bounds(core, seen);
            let sorted = arm_keys(
                core.items.as_slice(),
                !core.distinct,
                qp.comp_order.as_slice(),
                ops.as_slice(),
                (k, lim),
            )
            .map(|keys| {
                let mut c = core.clone();
                c.order_by = keys;
                Box::new(c)
            });
            let (run, pre) = match &sorted {
                Some(c) => (&**c, (0, usize::MAX, lim)),
                None => (core, pre),
            };
            let rows = if op.is_some() && cap == Some(0) {
                AVec::new()
            } else {
                self.exec_qp_core_values(run, cap, pre).await?
            };
            seen = seen.saturating_add(rows.len());
            cores.push(core_colls(core.items.as_slice(), core.values.as_slice()));
            match op {
                None => head = rows,
                Some(op) => tails.push((op, rows)),
            }
        }
        let rows = run_compound(
            head,
            tails.as_slice(),
            cores.as_slice(),
            qp.comp_order.as_slice(),
            self.conn.pager.text_enc(),
        );
        let rows = apply_window(rows, window);
        let mut ids: AVec<Option<i64>> = AVec::new();
        for _ in rows.iter() {
            ids.push(None);
        }
        self.query_rows = rows;
        self.query_rowids = ids;
        Ok(())
    }

    /// `merge_tree` for a compound subquery `plan` with row window
    /// `window` (its own LIMIT may be absent when its reader bounds
    /// it).
    #[cfg(feature = "sql")]
    fn sub_merge_tree(
        &self,
        plan: &crate::query::SubPlan,
        window: (usize, usize),
    ) -> Option<merge::Tree> {
        if plan.compound.is_empty()
            || plan.comp_sub
            // (Without an ORDER BY a trailing UNION ALL runs its sides
            // one after the other: no merge.)
            || (plan.comp_order.is_empty()
                && plan
                    .compound
                    .as_slice()
                    .last()
                    .is_none_or(|(op, _)| *op == crate::sql::CompoundOp::UnionAll))
            || !merge::lazy_ok(
                core::iter::once(plan)
                    .chain(plan.compound.iter().map(|(_, c)| &**c))
                    .map(|c| (c.items.as_slice(), c.filter.as_ref())),
            )
        {
            return None;
        }
        let mut cores = AVec::new();
        for c in core::iter::once(plan).chain(plan.compound.iter().map(|(_, c)| &**c)) {
            cores.push(core_colls(c.items.as_slice(), c.values.as_slice()));
        }
        let ops: AVec<crate::sql::CompoundOp> = plan.compound.iter().map(|(op, _)| *op).collect();
        let one = plan.offset.is_none()
            && matches!(plan.limit, Some(RExpr::Literal(OwnedValue::Integer(1))));
        merge::build(
            cores.as_slice(),
            ops.as_slice(),
            plan.comp_order.as_slice(),
            window,
            one,
        )
    }

    /// The lazy merge tree of top-level compound `qp` with row window
    /// `window` (v0.17, #58): under a LIMIT, when the pin merges
    /// (an ORDER BY, or an operator other than UNION ALL) and its
    /// cores may run more than once (`merge::lazy_ok`).
    #[cfg(feature = "sql")]
    fn merge_tree(&self, qp: &QueryPlan, window: (usize, usize)) -> Option<merge::Tree> {
        if window.1 == usize::MAX
            || qp.comp_sub
            // (Without an ORDER BY a trailing UNION ALL runs its sides
            // one after the other: no merge.)
            || (qp.comp_order.is_empty()
                && qp
                    .compound
                    .as_slice()
                    .last()
                    .is_none_or(|(op, _)| *op == crate::sql::CompoundOp::UnionAll))
            || !merge::lazy_ok(
                core::iter::once(qp)
                    .chain(qp.compound.iter().map(|(_, c)| &**c))
                    .map(|c| (c.items.as_slice(), c.filter.as_ref())),
            )
        {
            return None;
        }
        let mut cores = AVec::new();
        for c in core::iter::once(qp).chain(qp.compound.iter().map(|(_, c)| &**c)) {
            cores.push(core_colls(c.items.as_slice(), c.values.as_slice()));
        }
        let ops: AVec<crate::sql::CompoundOp> = qp.compound.iter().map(|(op, _)| *op).collect();
        let one =
            qp.offset.is_none() && matches!(qp.limit, Some(RExpr::Literal(OwnedValue::Integer(1))));
        merge::build(
            cores.as_slice(),
            ops.as_slice(),
            qp.comp_order.as_slice(),
            window,
            one,
        )
    }

    /// Run top-level compound `qp` through its merge tree `t`: the
    /// rows it outputs, and an error after them for the last step
    /// (`query_err`).
    #[cfg(feature = "sql")]
    async fn run_merge(&mut self, qp: &QueryPlan, mut t: merge::Tree) -> Result<(), S::Error> {
        let mut cores: AVec<&QueryPlan> = AVec::new();
        cores.push(qp);
        for (_, c) in qp.compound.iter() {
            cores.push(&**c);
        }
        let arms = merge::Arms::Top(cores.as_slice());
        let mut rows: AVec<AVec<OwnedValue>> = AVec::new();
        let root = merge::Child::Node(t.root());
        let err = loop {
            match self.merge_pull(&mut t, &arms, root).await {
                Ok(Some(r)) => rows.push(r),
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        if let Some(e) = err {
            if rows.is_empty() {
                return Err(e);
            }
            self.query_err = Some(e);
        }
        let mut ids: AVec<Option<i64>> = AVec::new();
        for _ in rows.iter() {
            ids.push(None);
        }
        self.query_rows = rows;
        self.query_rowids = ids;
        Ok(())
    }

    /// The next row of merge-tree child `c` (`merge::Tree`): a merge
    /// node steps until it outputs, pulling its sides; a core runs
    /// (again) when the rows it gave so far are used up.
    #[cfg(feature = "sql")]
    fn merge_pull<'a>(
        &'a mut self,
        t: &'a mut merge::Tree,
        arms: &'a merge::Arms<'a>,
        c: merge::Child,
    ) -> merge::Pull<'a, S::Error> {
        Box::pin(async move {
            let enc = self.conn.pager.text_enc();
            match c {
                merge::Child::Leaf(l) => loop {
                    if let Some(r) = t.leaf_next(l) {
                        return Ok(r);
                    }
                    let (wide, need) = t.leaf_bounds(l);
                    let Some(f) = t.leaves.as_slice().get(l) else {
                        return Ok(None);
                    };
                    let (core, key, limit) = (f.core, f.key.clone(), f.limit);
                    // (A wider run that fails may fail past the row
                    // the merge needs: run again at that row.)
                    let (rows, bound, whole) = match self
                        .merge_arm(arms, core, key.as_slice(), wide, limit)
                        .await
                    {
                        Ok((r, w)) => (r, wide, w),
                        Err(e) if wide <= need => return Err(e),
                        Err(_) => {
                            let (r, w) = self
                                .merge_arm(arms, core, key.as_slice(), need, limit)
                                .await?;
                            (r, need, w)
                        }
                    };
                    t.leaf_store(l, rows, bound, whole, enc);
                },
                merge::Child::Node(n) => loop {
                    match t.step(n, enc) {
                        merge::Need::Out(r) => return Ok(r),
                        merge::Need::Pull(m, side, b) => {
                            let r = self.merge_pull(t, arms, side).await?;
                            t.give(m, b, r);
                        }
                    }
                },
            }
        })
    }

    /// Core `core` of `arms`' first `bound` rows in merge key `key`'s
    /// order, under its parent's LIMIT `limit` (`merge::bounds`), and
    /// whether they are every row it gives.
    #[cfg(feature = "sql")]
    async fn merge_arm(
        &mut self,
        arms: &merge::Arms<'_>,
        core: usize,
        key: &[(usize, crate::sql::SortOrder)],
        bound: usize,
        limit: usize,
    ) -> Result<(AVec<AVec<OwnedValue>>, bool), S::Error> {
        let keyed = |items: &[RExpr]| {
            let mut o = AVec::new();
            for (i, s) in key.iter() {
                if let Some(e) = items.get(*i) {
                    o.push((e.clone(), *s));
                }
            }
            o
        };
        match arms {
            merge::Arms::Top(cores) => {
                let Some(arm) = cores.get(core).copied() else {
                    return Ok((AVec::new(), true));
                };
                if !arm.values.is_empty() {
                    let rows = self
                        .exec_qp_core_values(arm, None, (0, usize::MAX, usize::MAX))
                        .await?;
                    return Ok((rows, true));
                }
                let mut c = arm.clone();
                c.order_by = keyed(arm.items.as_slice());
                let (cap, pre, whole) = merge::bounds(
                    c.items.as_slice(),
                    c.group_by.as_slice(),
                    c.order_by.as_slice(),
                    c.sources.as_slice(),
                    (c.distinct, c.has_agg),
                    (0, 0),
                    bound,
                    limit,
                );
                let rows = self.exec_qp_core_values(&c, cap, pre).await?;
                Ok((rows, whole))
            }
            merge::Arms::Sub(cores, outer) => {
                let Some(arm) = cores.get(core).copied() else {
                    return Ok((AVec::new(), true));
                };
                let mut c = arm.clone();
                c.order_by = keyed(arm.items.as_slice());
                let (cap, pre, whole) = if arm.values.is_empty() {
                    merge::bounds(
                        c.items.as_slice(),
                        c.group_by.as_slice(),
                        c.order_by.as_slice(),
                        c.sources.as_slice(),
                        (c.distinct, c.has_agg),
                        (outer.vals.len(), outer.rowids.len()),
                        bound,
                        limit,
                    )
                } else {
                    (None, (0, usize::MAX, usize::MAX), true)
                };
                let p = self.exec_subplan_core(&c, outer, cap, None, pre).await?;
                let mut rows = AVec::new();
                for r in p.iter() {
                    rows.push(r.out.clone());
                }
                Ok((rows, whole))
            }
        }
    }

    /// One core's output rows for a compound top-level query
    /// (v0.9): a VALUES core evaluates its rows against the
    /// empty row; a SELECT core runs the async join/project
    /// path. The core's own DISTINCT applies; ORDER BY / LIMIT
    /// belong to the compound and are the caller's job.
    #[cfg(feature = "sql")]
    async fn exec_qp_core_values(
        &mut self,
        qp: &QueryPlan,
        cap: Option<usize>,
        pre: (usize, usize, usize),
    ) -> Result<AVec<AVec<OwnedValue>>, S::Error> {
        if !qp.values.is_empty() {
            let empty = RowData::empty();
            let mut out = AVec::new();
            for r in qp.values.iter() {
                #[cfg(feature = "window")]
                let rv = self.eval_values_row(r.as_slice(), &empty).await?;
                #[cfg(not(feature = "window"))]
                let rv = {
                    let mut rv = AVec::new();
                    for e in r.iter() {
                        rv.push(self.eval_row_sub(e, &empty).await?);
                    }
                    rv
                };
                out.push(rv);
            }
            return Ok(out);
        }
        let mut rows: AVec<RowData> = AVec::new();
        self.join_rows(
            qp.sources.as_slice(),
            qp.filter.as_ref(),
            &RowData::empty(),
            None,
            &mut rows,
        )
        .await?;
        let mut produced = self.project_qp_async(qp, rows.as_slice(), cap, pre).await?;
        if qp.distinct {
            produced = dedup_produced(produced, qp.items.as_slice());
        }
        let mut out: AVec<AVec<OwnedValue>> = AVec::new();
        for p in produced.iter() {
            out.push(p.out.clone());
        }
        Ok(out)
    }

    /// DISTINCT, ORDER BY, LIMIT/OFFSET over produced rows
    /// (v0.4 executor steps 4-6, shared by the subquery path;
    /// v0.16: NULLS FIRST / LAST honoured, and the row window
    /// comes evaluated from `limit_window`).
    #[cfg(feature = "query")]
    fn finish_produced(
        &mut self,
        qp: &QueryPlan,
        mut produced: AVec<Produced>,
        (skip, take): (usize, usize),
    ) {
        if qp.distinct {
            produced = dedup_produced(produced, qp.items.as_slice());
        }
        let mut kept_ids: AVec<Option<i64>> = AVec::new();
        self.query_rows = ordered_window(
            produced.as_slice(),
            qp.order_by.as_slice(),
            self.conn.pager.text_enc(),
            (skip, take),
            Some(&mut kept_ids),
        );
        self.query_rowids = kept_ids;
    }

    // ---------------- v0.6 subquery execution ----------------

    /// The v0.6 query path: like `run_query`, but ON / WHERE /
    /// projection evaluate through `eval_row_sub`, which
    /// executes each subquery node against the pager for the
    /// row at hand and substitutes its value before the
    /// synchronous evaluator runs.
    #[cfg(feature = "sql")]
    async fn run_query_sub(&mut self, qp: &QueryPlan) -> Result<(), S::Error> {
        let window = self.limit_window(&qp.limit, &qp.offset).await?;
        if self.limit_zero(window) {
            return Ok(());
        }
        // Window calls (v0.16, `window`) read every input row: no
        // bound passes into the sources.
        #[cfg(feature = "window")]
        let wins = !crate::window::calls(qp.items.as_slice(), qp.order_by.as_slice()).is_empty();
        #[cfg(not(feature = "window"))]
        #[cfg_attr(not(feature = "sql"), allow(unused_variables))]
        let wins = false;
        #[cfg(feature = "sql")]
        let need = derived_need(
            qp.sources.as_slice(),
            wins || qp.filter.is_some() || !qp.group_by.is_empty() || qp.has_agg,
            !qp.order_by.is_empty() || qp.distinct,
            window,
        );
        #[cfg(not(feature = "sql"))]
        let need = None;
        // v0.16 review fix: an endless recursive CTE read as the
        // outer loop through a WHERE or a join stops at the
        // reader's LIMIT, as the pin's co-routine does.
        #[cfg(feature = "sql")]
        let grow = !wins
            && streams_first(
                qp.sources.as_slice(),
                qp.group_by.is_empty() && !qp.has_agg && qp.order_by.is_empty() && !qp.distinct,
            )
            && (qp.filter.is_some() || qp.sources.len() > 1)
            && window.1 != usize::MAX;
        #[cfg(not(feature = "sql"))]
        let grow = false;
        let target = window.0.saturating_add(window.1);
        let mut n = if grow { target.max(1) } else { 0 };
        let mut rows: AVec<RowData> = AVec::new();
        loop {
            rows.clear();
            let first = self
                .join_rows(
                    qp.sources.as_slice(),
                    qp.filter.as_ref(),
                    &RowData::empty(),
                    if grow { Some(n) } else { need },
                    &mut rows,
                )
                .await?;
            if !grow || rows.len() >= target || first < n {
                break;
            }
            n = n.saturating_mul(2);
        }
        let produced = self
            .project_qp_async(
                qp,
                rows.as_slice(),
                group_cap(
                    qp.group_by.as_slice(),
                    qp.order_by.as_slice(),
                    qp.sources.as_slice(),
                    window,
                    0,
                ),
                pre_skip(
                    qp.items.as_slice(),
                    qp.group_by.as_slice(),
                    qp.order_by.as_slice(),
                    qp.sources.as_slice(),
                    (qp.distinct, qp.has_agg),
                    (0, 0),
                    (window.0, window.0.saturating_add(window.1)),
                ),
            )
            .await?;
        self.finish_produced(qp, produced, window);
        Ok(())
    }

    /// One VALUES row against `outer` (v0.16, `window`): its window
    /// calls run over the row alone, as the pin's one-row SELECT
    /// core it is.
    #[cfg(feature = "window")]
    async fn eval_values_row(
        &mut self,
        r: &[RExpr],
        outer: &RowData,
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let mut rv = AVec::new();
        {
            let wins = crate::window::calls(r, &[]);
            if !wins.is_empty() {
                let mut ins = AVec::new();
                for w in wins.iter() {
                    let mut v = AVec::new();
                    for k in crate::window::children(w) {
                        v.push(self.eval_row_sub(k, outer).await?);
                    }
                    ins.push(v);
                }
                let mut units = AVec::new();
                units.push(ins);
                let (_, vals) = crate::window::compute(
                    wins.as_slice(),
                    units.as_slice(),
                    self.conn.pager.text_enc(),
                    self.conn.env.calls(),
                )
                .map_err(|kind| {
                    #[cfg(feature = "error_text")]
                    crate::window::note_fault(&self.conn.env.notes, wins.as_slice(), kind);
                    Error::Schema { kind }
                })?;
                let empty = AVec::new();
                let v = vals.as_slice().first().unwrap_or(&empty);
                for e in r {
                    let mut t = crate::window::strip(e);
                    crate::window::fill(&mut t, v.as_slice());
                    rv.push(self.eval_row_sub(&t, outer).await?);
                }
                return Ok(rv);
            }
        }
        for e in r {
            rv.push(self.eval_row_sub(e, outer).await?);
        }
        Ok(rv)
    }

    /// Whether condition `e` holds for `row` (v0.16 fix, ungated):
    /// `eval_row_sub` with the pin's jump code for AND / OR / NOT
    /// (`query::cond`), so `WHERE json_valid(j) AND j ->> 'a' = 1`
    /// never evaluates the second term for a row the first rejects.
    /// A subquery runs only when its operand is reached, and an AND
    /// / OR whose left operand holds a subquery and right one does
    /// not tests the right one first (the pin's `exprEvalRhsFirst`).
    #[cfg(feature = "sql")]
    async fn cond_row_sub(&mut self, e: &RExpr, row: &RowData) -> Result<bool, S::Error> {
        self.cond_is_sub(e, row, true).await
    }

    /// `cond_row_sub` asking whether `e` is `want` (`query::cond_is`).
    #[cfg(feature = "sql")]
    fn cond_is_sub<'a>(
        &'a mut self,
        e: &'a RExpr,
        row: &'a RowData,
        want: bool,
    ) -> CondFuture<'a, S::Error> {
        Box::pin(async move {
            if !crate::query::has_sub(e) {
                return crate::query::cond_is::<S::Error>(
                    e,
                    &Ctx::of(row).with(&self.conn.env),
                    want,
                );
            }
            match e {
                RExpr::Binary(op @ (BinOp::And | BinOp::Or), l, r)
                    if crate::query::int_lit(l).is_none() && crate::query::int_lit(r).is_none() =>
                {
                    let (first, second) = if crate::query::has_sub(l) && !crate::query::has_sub(r) {
                        (&**r, &**l)
                    } else {
                        (&**l, &**r)
                    };
                    let decisive = (*op == BinOp::Or) == want;
                    let a = self.cond_is_sub(first, row, want).await?;
                    if a == decisive {
                        return Ok(a);
                    }
                    self.cond_is_sub(second, row, want).await
                }
                RExpr::Not(x) => self.cond_is_sub(x, row, !want).await,
                _ => Ok(crate::query::truthy(&self.eval_row_sub(e, row).await?) == Some(want)),
            }
        })
    }

    /// Whether WHERE clause `f` holds for `row` (v0.16 review fix,
    /// ungated): `cond_row_sub` over its AND terms in order, those
    /// holding a correlated subquery after the rest, as the pin
    /// codes them (`TERM_VARSELECT`): `WHERE EXISTS (SELECT .. FROM
    /// json_each(t.j)) AND json_valid(t.j)` never runs the subquery
    /// for a row the second term rejects.
    #[cfg(feature = "sql")]
    async fn where_row_sub(&mut self, f: &RExpr, row: &RowData) -> Result<bool, S::Error> {
        if !crate::query::has_sub(f) {
            return self.cond_row_sub(f, row).await;
        }
        // A term `x IN (SELECT ...)` is the pin's IN constraint, tested
        // in place even when correlated (probed); any other term
        // holding a correlated subquery waits.
        let late = |t: &RExpr| match t {
            RExpr::InSub(x, _, false) => crate::query::has_corr_sub(x),
            _ => crate::query::has_corr_sub(t),
        };
        let mut terms = AVec::new();
        crate::query::and_terms(f, &mut terms);
        for pass in [false, true] {
            for t in terms.iter() {
                if late(t) == pass && !self.cond_row_sub(t, row).await? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Whether HAVING condition `e` holds for a group (v0.16 review
    /// fix, ungated): AND / OR stop early (`query::cond`) when it
    /// holds no subquery.
    #[cfg(feature = "sql")]
    async fn cond_group_sub(
        &mut self,
        e: &RExpr,
        rows: &[RowData],
        rep: &RowData,
    ) -> Result<bool, S::Error> {
        if !crate::query::has_sub(e) {
            return crate::query::cond::<S::Error>(e, &Ctx::group(rows, rep).with(&self.conn.env));
        }
        Ok(crate::query::truthy(&self.eval_group_sub(e, rows, rep).await?) == Some(true))
    }

    /// Evaluate one expression for one row, executing any
    /// subquery nodes it contains first (v0.6). Expressions
    /// without subqueries take the plain synchronous path.
    #[cfg(feature = "sql")]
    async fn eval_row_sub(&mut self, e: &RExpr, row: &RowData) -> Result<OwnedValue, S::Error> {
        if !crate::query::has_sub(e) {
            return crate::query::eval::<S::Error>(e, &Ctx::of(row).with(&self.conn.env));
        }
        let values = self.compute_sub_values(e, row).await?;
        let mut pos = 0;
        let e2 = crate::query::substitute(e, values.as_slice(), &mut pos);
        crate::query::eval::<S::Error>(&e2, &Ctx::of(row).with(&self.conn.env))
    }

    /// Evaluate one expression for an aggregate group (v0.6):
    /// subqueries resolve against the group's representative
    /// row, exactly like bare columns.
    ///
    /// v0.11: a subquery inside an aggregate's arguments
    /// resolves per group row instead — the aggregate's
    /// arguments are evaluated for every row of the group
    /// (each subquery correlated to that row), the fold runs
    /// over those values, and the folded literal replaces the
    /// aggregate node before the rest of the expression
    /// evaluates against the representative row.
    #[cfg(feature = "sql")]
    async fn eval_group_sub(
        &mut self,
        e: &RExpr,
        rows: &[RowData],
        rep: &RowData,
    ) -> Result<OwnedValue, S::Error> {
        if !crate::query::has_sub(e) {
            return crate::query::eval::<S::Error>(e, &Ctx::group(rows, rep).with(&self.conn.env));
        }
        // This query's aggregates inside its subqueries (v0.16
        // fix: `(SELECT max(t.a) FROM u)` over t): fold each over
        // the group and substitute the value into the subquery
        // plan before anything executes it.
        // (v0.17: the arguments' own subqueries run per row, as those
        // of an aggregate written at this level do; refused before.)
        if crate::query::has_owned_sub_agg(e) {
            // One walk lists them, the next puts the values in: the
            // same walk, which reads access paths' copies too.
            let mut owned: AVec<RExpr> = AVec::new();
            crate::query::subst_owned_aggs::<S::Error>(&mut e.clone(), 0, &mut |a| {
                owned.push(a.clone());
                Ok(OwnedValue::Null)
            })?;
            let mut values: AVec<OwnedValue> = AVec::new();
            for a in owned.iter() {
                values.push(self.eval_agg_async(a, rows).await?);
            }
            let mut e2 = e.clone();
            let mut next = values.into_iter();
            crate::query::subst_owned_aggs::<S::Error>(&mut e2, 0, &mut |_| {
                next.next().ok_or(Error::Unsupported)
            })?;
            return Box::pin(self.eval_group_sub(&e2, rows, rep)).await;
        }
        if !crate::query::sub_in_agg_args(e) {
            let values = self.compute_sub_values(e, rep).await?;
            let mut pos = 0;
            let e2 = crate::query::substitute(e, values.as_slice(), &mut pos);
            return crate::query::eval::<S::Error>(
                &e2,
                &Ctx::group(rows, rep).with(&self.conn.env),
            );
        }
        // Per-group-row aggregate path (v0.11): fold every
        // outermost aggregate over per-row argument values,
        // substitute the outside-aggregate subqueries against
        // the representative row, then evaluate synchronously.
        let mut agg_exprs: AVec<&RExpr> = AVec::new();
        crate::query::collect_outer_aggs(e, &mut agg_exprs);
        let mut agg_values: AVec<OwnedValue> = AVec::new();
        for a in agg_exprs.iter() {
            agg_values.push(self.eval_agg_async(a, rows).await?);
        }
        let values = self.compute_sub_values_outside_agg(e, rep).await?;
        let mut pos = 0;
        let mut agg_pos = 0;
        let e2 = crate::query::substitute_group(
            e,
            values.as_slice(),
            &mut pos,
            agg_values.as_slice(),
            &mut agg_pos,
        );
        crate::query::eval::<S::Error>(&e2, &Ctx::group(rows, rep).with(&self.conn.env))
    }

    /// Fold one aggregate node over a group's rows, evaluating
    /// its arguments per row through `eval_row_sub` so any
    /// subquery in an argument is executed against that row
    /// (v0.11). The fold itself is `query::eval_agg_values`,
    /// shared with the synchronous evaluator.
    #[cfg(feature = "sql")]
    async fn eval_agg_async(
        &mut self,
        agg: &RExpr,
        rows: &[RowData],
    ) -> Result<OwnedValue, S::Error> {
        let Some(p) = crate::query::agg_parts(agg) else {
            return Err(Error::Unsupported);
        };
        let mut arg_rows: AVec<AVec<OwnedValue>> = AVec::new();
        let sub = p.end != (0, 0) && crate::query::sub_in_agg_args(agg);
        let mut long;
        for r in rows {
            let mut r = r;
            if sub {
                long = r.extended(p.end);
                r = &long;
            }
            // The FILTER first: a row it rejects is not stepped,
            // and nothing else of it is evaluated.
            if let Some(f) = p.filter
                && !self.cond_row_sub(f, r).await?
            {
                continue;
            }
            let mut vs: AVec<OwnedValue> = AVec::new();
            for a in p.inputs() {
                vs.push(self.eval_row_sub(a, r).await?);
            }
            arg_rows.push(vs);
        }
        crate::query::fold_named(&p, arg_rows, self.conn.pager.text_enc(), &self.conn.env)
    }

    /// The representative row for a top-level query's group
    /// (v0.11 wrapper over `pick_rep`): when the lone min/max
    /// aggregate's argument contains a subquery, the extremum
    /// search must execute that subquery per row, which the
    /// synchronous `pick_rep` cannot do.
    #[cfg(feature = "sql")]
    async fn pick_rep_qp_async(
        &mut self,
        qp: &QueryPlan,
        grows: &[RowData],
        empty_rep: &RowData,
    ) -> Result<RowData, S::Error> {
        if grows.is_empty() {
            return Ok(empty_rep.clone());
        }
        if let Some(m) = rep_minmax(
            qp.items.as_slice(),
            qp.having.as_ref(),
            qp.order_by.as_slice(),
        ) && m.has_sub()
        {
            return self.extremum_rep(m, grows, empty_rep).await;
        }
        pick_rep::<S::Error>(&self.conn.env, qp, grows, empty_rep)
    }

    /// The `pick_rep_qp_async` mirror for a subquery's group.
    #[cfg(feature = "sql")]
    async fn pick_rep_sub_async(
        &mut self,
        plan: &crate::query::SubPlan,
        grows: &[RowData],
        empty_rep: &RowData,
    ) -> Result<RowData, S::Error> {
        if grows.is_empty() {
            return Ok(empty_rep.clone());
        }
        if let Some(m) = rep_minmax(
            plan.items.as_slice(),
            plan.having.as_ref(),
            plan.order_by.as_slice(),
        ) && m.has_sub()
        {
            return self.extremum_rep(m, grows, empty_rep).await;
        }
        pick_rep_sub::<S::Error>(&self.conn.env, plan, grows, empty_rep)
    }

    /// The extremum row of a group under the min/max aggregate
    /// `rep_minmax` chose, whose argument is evaluated per row
    /// through `eval_row_sub` (v0.11): the synchronous
    /// `pick_rep_from` rule (`extremum_step`), with per-row
    /// subquery execution.
    #[cfg(feature = "sql")]
    async fn extremum_rep(
        &mut self,
        m: MinMaxRep<'_>,
        grows: &[RowData],
        empty_rep: &RowData,
    ) -> Result<RowData, S::Error> {
        let Some(first) = grows.first() else {
            return Ok(empty_rep.clone());
        };
        let coll = crate::query::expr_coll(m.arg).unwrap_or_default();
        let mut best: Option<OwnedValue> = None;
        let mut rep = first;
        for r in grows {
            let long = r.extended(m.end);
            if let Some(f) = m.filter
                && !self.cond_row_sub(f, &long).await?
            {
                continue;
            }
            let v = self.eval_row_sub(m.arg, &long).await?;
            if extremum_step(m.kind, coll, &mut best, v, self.conn.pager.text_enc()) {
                rep = r;
            }
        }
        Ok(rep.clone())
    }

    /// Execute every current-scope subquery node of `e` for the
    /// outer row `outer`, in `collect_subs` traversal order.
    #[cfg(feature = "sql")]
    async fn compute_sub_values(
        &mut self,
        e: &RExpr,
        outer: &RowData,
    ) -> Result<AVec<crate::query::SubValue>, S::Error> {
        use crate::query::{SubKind, SubValue, collect_subs};
        let mut kinds: AVec<SubKind<'_>> = AVec::new();
        collect_subs(e, &mut kinds);
        let mut out: AVec<SubValue> = AVec::new();
        for k in kinds.iter() {
            out.push(self.sub_value_for(k, outer).await?);
        }
        Ok(out)
    }

    /// Execute the subquery nodes of `e` that lie OUTSIDE any
    /// aggregate's arguments, for the outer row `outer`, in
    /// `collect_subs_outside_agg` traversal order (v0.11).
    #[cfg(feature = "sql")]
    async fn compute_sub_values_outside_agg(
        &mut self,
        e: &RExpr,
        outer: &RowData,
    ) -> Result<AVec<crate::query::SubValue>, S::Error> {
        use crate::query::{SubKind, SubValue, collect_subs_outside_agg};
        let mut kinds: AVec<SubKind<'_>> = AVec::new();
        collect_subs_outside_agg(e, &mut kinds);
        let mut out: AVec<SubValue> = AVec::new();
        for k in kinds.iter() {
            out.push(self.sub_value_for(k, outer).await?);
        }
        Ok(out)
    }

    /// Compute one subquery node's value for `outer` (v0.13):
    /// an uncorrelated plan is executed once per statement
    /// execution and the result is cached under its plan node
    /// id — every later row (or group row, for aggregate
    /// arguments) reuses it. The first use computes against
    /// the live database at that moment, which for a statement
    /// that writes the subquery's own table is its pre-write
    /// snapshot, matching the pin's per-statement behaviour.
    /// Correlated plans always take the per-row path.
    #[cfg(feature = "sql")]
    async fn sub_value_for(
        &mut self,
        kind: &crate::query::SubKind<'_>,
        outer: &RowData,
    ) -> Result<crate::query::SubValue, S::Error> {
        use crate::query::SubKind;
        let plan = match kind {
            SubKind::Scalar(p) => *p,
            SubKind::Exists(p) => *p,
            SubKind::In(_, p) => *p,
        };
        if plan.uncorrelated && plan.id != 0 {
            // Keyed by node id and result column: the parts of a
            // multi-column scalar subquery share their node id.
            let key = (plan.id, plan.scalar_col);
            for (k, v) in self.hoist.iter() {
                if *k == key {
                    return Ok(v.clone());
                }
            }
            let v = self.exec_sub_kind_deferred(kind, outer).await?;
            self.hoist.push((key, v.clone()));
            return Ok(v);
        }
        self.exec_sub_kind_deferred(kind, outer).await
    }

    /// `exec_sub_kind` with an evaluation error (`Error::Schema`)
    /// kept as the node's value (`SubValue::Fail`, v0.16 review
    /// fix): it is raised only if evaluation reaches the node, as
    /// on the pin, which runs a subquery only when it is read
    /// (`coalesce(1, (SELECT abs(-9223372036854775808)))` is 1).
    /// I/O, corruption and resource errors still fail at once.
    #[cfg(feature = "sql")]
    async fn exec_sub_kind_deferred(
        &mut self,
        kind: &crate::query::SubKind<'_>,
        outer: &RowData,
    ) -> Result<crate::query::SubValue, S::Error> {
        match self.exec_sub_kind(kind, outer).await {
            Err(Error::Schema { kind }) => Ok(crate::query::SubValue::Fail(kind)),
            r => r,
        }
    }

    /// Execute one subquery node for one outer row and shape
    /// its `SubValue` (v0.6; factored out in v0.13).
    #[cfg(feature = "sql")]
    async fn exec_sub_kind(
        &mut self,
        kind: &crate::query::SubKind<'_>,
        outer: &RowData,
    ) -> Result<crate::query::SubValue, S::Error> {
        use crate::query::{SubKind, SubValue};
        Ok(match kind {
            SubKind::Scalar(plan) => {
                // Only the first row is read (the pin's implicit
                // LIMIT 1, v0.16 review fix: an endless recursive
                // CTE under a scalar subquery answers).
                self.dest = DEST_MEM;
                let rows = self.exec_subplan_need(plan, outer, Some(1)).await?;
                SubValue::One(
                    match rows.as_slice().first() {
                        Some(r) => r
                            .as_slice()
                            .get(plan.scalar_col)
                            .cloned()
                            .unwrap_or(OwnedValue::Null),
                        None => OwnedValue::Null,
                    },
                    crate::query::result_affinity(plan),
                )
            }
            SubKind::Exists(plan) => {
                self.dest = DEST_EXISTS;
                let rows = self.exec_subplan_need(plan, outer, Some(1)).await?;
                SubValue::One(
                    OwnedValue::Integer(if rows.is_empty() { 0 } else { 1 }),
                    None,
                )
            }
            SubKind::In(x, plan) => {
                // The pin reads the IN operator's table in place of the
                // subquery where it can (`in_index_pick`; an index loop's
                // probes, `DEST_PROBE`, want a UNIQUE index), never
                // running its ORDER BY (v0.17).
                #[cfg(feature = "planner")]
                let bare;
                #[cfg(feature = "planner")]
                let plan: &crate::query::SubPlan = {
                    let probing = core::mem::take(&mut self.dest) == DEST_PROBE;
                    if !plan.order_by.is_empty()
                        && !plan.in_loop
                        && plan.sources.as_slice().first().is_some_and(|s| !s.temp)
                        && xindex::in_index_pick(
                            &self.conn.catalog,
                            &self.conn.catalog_arena,
                            x,
                            plan,
                            (probing, outer.vals.len(), &[]),
                        )
                        .is_some()
                    {
                        // (Boxed: the future of this recursive path
                        // stays as it was.)
                        let mut p = Box::new((*plan).clone());
                        p.order_by.clear();
                        bare = p;
                        &bare
                    } else {
                        plan
                    }
                };
                #[cfg(not(feature = "planner"))]
                let _ = x;
                let rows = self.exec_subplan(plan, outer).await?;
                // Row-major: every column of every row for a
                // row-value IN (v0.16), else the one column.
                let w = plan.width().max(1);
                let mut vs = AVec::new();
                for r in rows.iter() {
                    for c in 0..w {
                        vs.push(r.as_slice().get(c).cloned().unwrap_or(OwnedValue::Null));
                    }
                }
                SubValue::Many(vs, crate::query::result_affinity(plan))
            }
        })
    }

    /// Execute one planned subquery for one outer row (v0.6):
    /// scan its sources, nested-loop join them onto the outer
    /// row, group/project, then DISTINCT / ORDER BY / LIMIT.
    /// Returns the result rows' output values. The future is
    /// boxed: subquery execution is recursive (a subquery's
    /// expressions can contain further subqueries), and boxing
    /// this link keeps the async layout finite.
    #[cfg(feature = "sql")]
    fn exec_subplan<'x>(
        &'x mut self,
        plan: &'x crate::query::SubPlan,
        outer: &'x RowData,
    ) -> SubplanFuture<'x, S::Error> {
        self.exec_subplan_need(plan, outer, None)
    }

    /// `exec_subplan` for a derived table whose reader needs only
    /// its first `need` rows (v0.16 review fix; None: all of
    /// them). The pin runs such a FROM subquery as a coroutine
    /// (or flattens it) and stops at the reader's LIMIT, so its
    /// later groups are never finalized and their aggregates
    /// cannot error: `SELECT x FROM (SELECT k x, sum(v) FROM g
    /// GROUP BY k) LIMIT 1` answers although a later group's sum
    /// overflows.
    #[cfg(feature = "sql")]
    fn exec_subplan_need<'x>(
        &'x mut self,
        plan: &'x crate::query::SubPlan,
        outer: &'x RowData,
        need: Option<usize>,
    ) -> SubplanFuture<'x, S::Error> {
        // The flip probe (see `step_query`): the subquery executor the
        // write paths reach today is cut off too; their VM-backed
        // replacements are not counted (a best case).
        #[cfg(all(feature = "vm", any(hipp_flip_probe, hipp_s3_probe)))]
        {
            let _ = (plan, outer, need);
            alloc::boxed::Box::pin(async { Err(Error::VmFallback) })
        }
        #[cfg(not(all(feature = "vm", any(hipp_flip_probe, hipp_s3_probe))))]
        {
            self.conn.sub_execs += 1;
            alloc::boxed::Box::pin(self.exec_subplan_inner(plan, outer, need))
        }
    }

    #[cfg(feature = "sql")]
    async fn exec_subplan_inner(
        &mut self,
        plan: &crate::query::SubPlan,
        outer: &RowData,
        need: Option<usize>,
    ) -> Result<AVec<AVec<OwnedValue>>, S::Error> {
        // (A materialized subquery fills a table: no `TopN` either.)
        let dest = core::mem::take(&mut self.dest);
        let no_top = dest != 0 || plan.mat != 0;
        // An EXISTS's cores leave every row a placeholder (`pre_skip`'s
        // skipped rows: aggregates step, no column is computed).
        let none = (usize::MAX, usize::MAX, usize::MAX);
        #[cfg(feature = "sql")]
        if let Some(rec) = plan.rec {
            return self.exec_recursive(plan, rec, outer, need).await;
        }
        let window = self.limit_window(&plan.limit, &plan.offset).await?;
        // LIMIT 0: nothing is computed (`limit_zero`).
        if window.1 == 0 {
            return Ok(AVec::new());
        }
        // The rows its reader takes bound the rows it must make.
        let (skip, take) = window;
        let streamed = (skip, need.map_or(take, |n| take.min(n)));
        // Only a lone core streams its groups up to the LIMIT —
        // and not over window calls (v0.16, `window`), which read
        // every input row.
        #[cfg(feature = "sql")]
        let lone = plan.compound.is_empty();
        #[cfg(not(feature = "sql"))]
        let lone = true;
        #[cfg(feature = "window")]
        let lone = lone
            && crate::window::calls(plan.items.as_slice(), plan.order_by.as_slice()).is_empty();
        let cap = if lone {
            group_cap(
                plan.group_by.as_slice(),
                plan.order_by.as_slice(),
                plan.sources.as_slice(),
                streamed,
                outer.vals.len(),
            )
        } else {
            None
        };
        // A plain core (no aggregate, ORDER BY or DISTINCT) computes
        // only the rows its LIMIT keeps, as the pin's loop stops there
        // (v0.17 review fix, ungated: a later row's result column that
        // overflows was raised).
        // (A DISTINCT one too: `sub_project` drops its duplicates as
        // they come, v0.17.)
        // (An ORDER BY its lone table's loop delivers too: no sorter.)
        let band = (outer.vals.len(), outer.rowids.len());
        let cap = match cap {
            None if lone
                && !plan.has_agg
                && plan.group_by.is_empty()
                && (plan.order_by.is_empty()
                    || matches!(plan.sources.as_slice(), [s] if order_delivered(s, band, plan.order_by.as_slice())))
                && streamed.1 != usize::MAX =>
            {
                Some(streamed.0.saturating_add(streamed.1))
            }
            c => c,
        };
        // A lone core reading one derived table passes the bound
        // on (`derived_need`).
        #[cfg(feature = "sql")]
        let src_need = if lone {
            derived_need(
                plan.sources.as_slice(),
                plan.filter.is_some() || !plan.group_by.is_empty() || plan.has_agg,
                !plan.order_by.is_empty() || plan.distinct,
                streamed,
            )
        } else {
            None
        };
        #[cfg(not(feature = "sql"))]
        let src_need = None;
        // v0.16 review fix: an endless recursive CTE read through
        // a WHERE or a join stops at the reader's bound (see
        // `run_query_sub`).
        #[cfg(feature = "sql")]
        let grow = lone
            && plan.values.is_empty()
            && streams_first(
                plan.sources.as_slice(),
                plan.group_by.is_empty()
                    && !plan.has_agg
                    && plan.order_by.is_empty()
                    && !plan.distinct,
            )
            && (plan.filter.is_some() || plan.sources.len() > 1)
            && streamed.1 != usize::MAX;
        #[cfg(not(feature = "sql"))]
        let grow = false;
        let target = streamed.0.saturating_add(streamed.1);
        let mut n = if grow { target.max(1) } else { 0 };
        // The OFFSET skips rows before their columns are computed
        // (`pre_skip`), across a UNION ALL chain's cores too.
        #[cfg(feature = "sql")]
        let chain = plan.comp_order.is_empty()
            && plan
                .compound
                .iter()
                .all(|(op, _)| *op == crate::sql::CompoundOp::UnionAll);
        #[cfg(not(feature = "sql"))]
        let chain = true;
        let bounds = |c: &crate::query::SubPlan, seen: usize| {
            arm_bounds(
                c.items.as_slice(),
                c.group_by.as_slice(),
                c.order_by.as_slice(),
                c.sources.as_slice(),
                (c.distinct, c.has_agg, chain),
                streamed,
                (band, seen),
            )
        };
        let (head_cap, mut head_pre) = bounds(plan, 0);
        // (A sorter holds its own LIMIT's rows, whatever its reader
        // takes: the co-routine sorts before it yields.)
        // (A partly delivered ORDER BY ends its loop at that bound
        // whatever the destination: `TopN::part`.)
        let own = skip.saturating_add(take);
        let part = TopN::new(head_pre.2).part;
        head_pre.2 = if part > 0 && own < 1 << PART_SHIFT {
            part << PART_SHIFT | own
        } else if no_top || part > 0 || head_pre.2 == usize::MAX {
            usize::MAX
        } else {
            own
        };
        // (Under UNION / INTERSECT / EXCEPT the values decide: a core
        // is a placeholder only when every operator to its right is a
        // UNION ALL, as the pin's `SRT_Exists` reaches only those.)
        #[cfg(feature = "sql")]
        let unions = |k: usize| {
            dest == DEST_EXISTS
                && plan
                    .compound
                    .iter()
                    .skip(k)
                    .all(|(op, _)| *op == crate::sql::CompoundOp::UnionAll)
        };
        // Under a LIMIT (its own or its reader's), the pin's merge
        // pulls each core only as far as it needs (#58:
        // `session::merge`).
        #[cfg(feature = "sql")]
        if dest != DEST_EXISTS
            && !no_top
            && streamed.1 != usize::MAX
            && let Some(mut t) = self.sub_merge_tree(plan, window)
        {
            let mut cores: AVec<&crate::query::SubPlan> = AVec::new();
            cores.push(plan);
            for (_, c) in plan.compound.iter() {
                cores.push(&**c);
            }
            let arms = merge::Arms::Sub(cores.as_slice(), outer);
            let root = merge::Child::Node(t.root());
            let mut rows: AVec<AVec<OwnedValue>> = AVec::new();
            while rows.len() < streamed.1 {
                match self.merge_pull(&mut t, &arms, root).await? {
                    Some(r) => rows.push(r),
                    None => break,
                }
            }
            return Ok(rows);
        }
        #[cfg(feature = "sql")]
        if unions(0) {
            head_pre = none;
        }
        #[cfg(feature = "sql")]
        let cap = if plan.compound.is_empty() {
            cap
        } else {
            head_cap
        };
        // The pin's merge sorts each core by the compound ORDER BY
        // (`multiSelectOrderBy`); a core whose operators to its right
        // are all UNION ALL keeps a top-N sorter of OFFSET + LIMIT rows
        // (`TopN`, `arm_keys`).
        #[cfg(feature = "sql")]
        let lim = own;
        #[cfg(feature = "sql")]
        let ops: AVec<crate::sql::CompoundOp> = plan.compound.iter().map(|(op, _)| *op).collect();
        #[cfg(feature = "sql")]
        let sorted_arm = |c: &crate::query::SubPlan, k: usize| {
            arm_keys(
                c.items.as_slice(),
                !c.distinct,
                plan.comp_order.as_slice(),
                ops.as_slice(),
                (k, lim),
            )
            .map(|keys| {
                let mut c = c.clone();
                c.order_by = keys;
                Box::new(c)
            })
        };
        #[cfg(feature = "sql")]
        let sorted_head = sorted_arm(plan, 0);
        #[cfg(feature = "sql")]
        let (plan_h, head_pre) = match &sorted_head {
            Some(c) if !unions(0) => (&**c, (0, usize::MAX, lim)),
            _ => (plan, head_pre),
        };
        #[cfg(not(feature = "sql"))]
        let plan_h = plan;
        let produced = loop {
            let (p, first) = self
                .exec_subplan_core_n(
                    plan_h,
                    outer,
                    cap,
                    if grow { Some(n) } else { src_need },
                    head_pre,
                )
                .await?;
            if !grow || p.len() >= target || first < n {
                break p;
            }
            n = n.saturating_mul(2);
        };
        // Compound finish (v0.9): combine the core rows with
        // each tail core's rows, left to right, then the
        // compound ORDER BY / LIMIT.
        #[cfg(feature = "sql")]
        if !plan.compound.is_empty() {
            let mut head: AVec<AVec<OwnedValue>> = AVec::new();
            for p in produced.iter() {
                head.push(p.out.clone());
            }
            let mut tails = AVec::new();
            let mut cores = AVec::new();
            cores.push(core_colls(plan.items.as_slice(), plan.values.as_slice()));
            let mut seen = head.len();
            for (k, (op, tail)) in plan.compound.iter().enumerate() {
                let (tcap, tpre) = bounds(tail, seen);
                let sorted = sorted_arm(tail, k + 1);
                let (tail, tpre) = match &sorted {
                    _ if unions(k) => (&**tail, none),
                    Some(c) => (&**c, (0, usize::MAX, lim)),
                    None => (&**tail, tpre),
                };
                let tp = if tcap == Some(0) {
                    AVec::new()
                } else {
                    self.exec_subplan_core(tail, outer, tcap, None, tpre)
                        .await?
                };
                seen = seen.saturating_add(tp.len());
                let mut right: AVec<AVec<OwnedValue>> = AVec::new();
                for p in tp.iter() {
                    right.push(p.out.clone());
                }
                tails.push((*op, right));
                cores.push(core_colls(tail.items.as_slice(), tail.values.as_slice()));
            }
            let enc = self.conn.pager.text_enc();
            let rows = run_compound(
                head,
                tails.as_slice(),
                cores.as_slice(),
                plan.comp_order.as_slice(),
                enc,
            );
            return Ok(apply_window(rows, window));
        }
        Ok(ordered_window(
            produced.as_slice(),
            plan.order_by.as_slice(),
            self.conn.pager.text_enc(),
            window,
            None,
        ))
    }

    /// Execute one subquery CORE (v0.6; v0.9 split): materialise
    /// sources (derived tables execute their subplan against
    /// the outer row), join onto the outer row, project, and
    /// apply the core's own DISTINCT. ORDER BY / LIMIT are the
    /// caller's job (they belong to the whole statement, or to
    /// the compound).
    #[cfg(feature = "sql")]
    async fn exec_subplan_core(
        &mut self,
        plan: &crate::query::SubPlan,
        outer: &RowData,
        cap: Option<usize>,
        need: Option<usize>,
        pre: (usize, usize, usize),
    ) -> Result<AVec<Produced>, S::Error> {
        Ok(self
            .exec_subplan_core_n(plan, outer, cap, need, pre)
            .await?
            .0)
    }

    /// `exec_subplan_core`, also returning how many rows its first
    /// source gave (v0.16 review fix: whether a bounded first
    /// derived table ran out).
    #[cfg(feature = "sql")]
    async fn exec_subplan_core_n(
        &mut self,
        plan: &crate::query::SubPlan,
        outer: &RowData,
        cap: Option<usize>,
        need: Option<usize>,
        pre: (usize, usize, usize),
    ) -> Result<(AVec<Produced>, usize), S::Error> {
        // A VALUES core (v0.9): the rows evaluate against the
        // outer row directly.
        #[cfg(feature = "sql")]
        if !plan.values.is_empty() {
            let mut out = AVec::new();
            for r in plan.values.iter() {
                // (An EXISTS computes none of them.)
                if pre.0 == usize::MAX {
                    out.push(skipped_row());
                    continue;
                }
                #[cfg(feature = "window")]
                let rv = self.eval_values_row(r.as_slice(), outer).await?;
                #[cfg(not(feature = "window"))]
                let rv = {
                    let mut rv = AVec::new();
                    for e in r.iter() {
                        rv.push(self.eval_row_sub(e, outer).await?);
                    }
                    rv
                };
                out.push(Produced {
                    out: rv,
                    keys: AVec::new(),
                    rowid: None,
                });
            }
            let n = out.len();
            return Ok((out, n));
        }
        // Materialise the subquery's own sources (a derived
        // table's rows are its subplan's result for this outer
        // row; they carry no rowid).
        let mut joined: AVec<RowData> = AVec::new();
        let first = self
            .join_rows(
                plan.sources.as_slice(),
                plan.filter.as_ref(),
                outer,
                need,
                &mut joined,
            )
            .await?;
        let mut produced = self
            .sub_project(plan, outer, joined.as_slice(), cap, pre)
            .await?;
        // (`sub_project` dropped a plain capped core's duplicates.)
        #[cfg(feature = "window")]
        let inline = cap.is_some()
            && crate::window::calls(plan.items.as_slice(), plan.order_by.as_slice()).is_empty();
        #[cfg(not(feature = "window"))]
        let inline = cap.is_some();
        if plan.distinct && !inline {
            produced = dedup_produced(produced, plan.items.as_slice());
        }
        Ok((produced, first))
    }

    /// Read `sources` for `outer` (`need` as in
    /// `materialise_sources_sub`) and join them (`join_sources`);
    /// returns how many rows the first had. When the WHERE clause's
    /// constant terms are false no source is read, so no FROM subquery
    /// is computed (v0.17 fix, ungated: `SELECT 1 FROM (<failing
    /// subquery>) WHERE 0` raised its error; the pin has no rows).
    #[cfg(feature = "sql")]
    async fn join_rows(
        &mut self,
        sources: &[SourcePlan],
        filter: Option<&RExpr>,
        outer: &RowData,
        need: Option<usize>,
        out: &mut AVec<RowData>,
    ) -> Result<usize, S::Error> {
        if !crate::query::join_constants_hold::<S::Error>(
            filter,
            sources,
            &Ctx::of(outer).with(&self.conn.env),
        )? {
            return Ok(0);
        }
        let src_rows = Box::pin(self.materialise_sources_sub(sources, outer, need)).await?;
        self.join_sources(sources, filter, src_rows.as_slice(), outer, out)
            .await?;
        Ok(src_rows.as_slice().first().map_or(0, |r| r.len()))
    }

    /// The nested-loop join of `sources` onto `outer` (v0.6
    /// subquery joins, v0.7 UPDATE ... FROM, top-level queries
    /// with subqueries; one executor since v0.16): ON and the
    /// optional `filter` evaluate through `eval_row_sub`, so a
    /// nested subquery may be correlated to the combined row.
    /// LEFT / FULL sources NULL-pad an unmatched left
    /// combination in place. RIGHT / FULL sources (v0.16) then
    /// emit, after the whole main loop, each of their rows that
    /// no combination matched, NULL-padded on the left and
    /// joined onward through the later sources — earlier
    /// sources first, each in its own row order, exactly the
    /// pin's output order (its right-join loop runs once the
    /// left operand is exhausted).
    #[cfg(feature = "sql")]
    async fn join_sources(
        &mut self,
        sources: &[SourcePlan],
        filter: Option<&RExpr>,
        src_rows: &[AVec<(AVec<OwnedValue>, Option<i64>)>],
        outer: &RowData,
        out: &mut AVec<RowData>,
    ) -> Result<(), S::Error> {
        let mut st = JoinState {
            matched: right_match_flags(sources, src_rows),
            #[cfg(feature = "planner")]
            keys: sources
                .iter()
                .map(|sp| keyed_match(sp).then(alloc::collections::BTreeSet::new))
                .collect(),
            #[cfg(feature = "planner")]
            bloom: AVec::new(),
        };
        self.join_step(sources, filter, src_rows, 0, outer.clone(), &mut st, out)
            .await?;
        for (i, (sp, rows)) in sources.iter().zip(src_rows.iter()).enumerate() {
            if !sp.kind.pads_left() {
                continue;
            }
            // v0.17 (`planner`): read through the WHERE clause's own
            // access path, the sources before it NULL rows.
            #[cfg(feature = "planner")]
            if keyed_match(sp) {
                let rows = match sp.unmatched.as_deref() {
                    Some(a) => {
                        let mut padded = outer.clone();
                        pad_sources(&mut padded, sources);
                        self.access_rows(sp, a, &padded).await?
                    }
                    None => self.scan_source(sp).await?,
                };
                for (vals, rowid) in rows.iter() {
                    let key = row_key(vals, *rowid);
                    if st
                        .keys
                        .as_slice()
                        .get(i)
                        .and_then(Option::as_ref)
                        .is_some_and(|k| k.contains(&key))
                    {
                        continue;
                    }
                    let acc = left_padded(outer, sources, i, vals, *rowid);
                    self.join_step(sources, filter, src_rows, i + 1, acc, &mut st, out)
                        .await?;
                }
                continue;
            }
            // (A FROM subquery the join read backwards comes forwards
            // here, as every no-match loop reads.)
            #[cfg(feature = "planner")]
            let back = sp.derived.as_deref().is_some_and(|d| d.backwards);
            for (ri, row) in rows.iter().enumerate() {
                #[cfg(feature = "planner")]
                let (ri, row) = match rows.len() - 1 - ri {
                    k if back => (k, rows.as_slice().get(k).unwrap_or(row)),
                    _ => (ri, row),
                };
                let (vals, rowid) = row;
                if row_matched(&st.matched, i, ri) {
                    continue;
                }
                let acc = left_padded(outer, sources, i, vals, *rowid);
                self.join_step(sources, filter, src_rows, i + 1, acc, &mut st, out)
                    .await?;
            }
        }
        Ok(())
    }

    /// One level of `join_sources`' main loop: extend `acc`
    /// with source `idx`'s rows that pass its ON, recording the
    /// RIGHT / FULL matches in `matched`, and recurse; a
    /// complete row passes `filter` into `out`. Recursive, so
    /// the future is boxed.
    #[cfg(feature = "sql")]
    #[allow(clippy::too_many_arguments)]
    fn join_step<'x>(
        &'x mut self,
        sources: &'x [SourcePlan],
        filter: Option<&'x RExpr>,
        src_rows: &'x [AVec<(AVec<OwnedValue>, Option<i64>)>],
        idx: usize,
        acc: RowData,
        st: &'x mut JoinState,
        out: &'x mut AVec<RowData>,
    ) -> JoinFuture<'x, S::Error> {
        alloc::boxed::Box::pin(async move {
            let (Some(sp), Some(rows)) = (sources.get(idx), src_rows.get(idx)) else {
                let keep = match filter {
                    None => true,
                    Some(f) => self.where_row_sub(f, &acc).await?,
                };
                if keep {
                    out.push(acc);
                }
                return Ok(());
            };
            // A JSON table-valued function reading the sources to its
            // left (v0.16, `json`): its rows for this combination.
            #[cfg(any(feature = "json", feature = "vtab"))]
            let lateral;
            #[cfg(any(feature = "json", feature = "vtab"))]
            let mut acc = acc;
            #[cfg(any(feature = "json", feature = "vtab"))]
            let rows = if sp.tvf & crate::query::TVF_LATERAL != 0 {
                match self.lateral_rows(sources, idx, filter, &acc).await? {
                    Some(r) => {
                        lateral = r;
                        // The left values only the call read: not
                        // copied into each of its rows.
                        let here = acc.vals.len();
                        for back in sp.tvf_dead.iter() {
                            if let Some(v) = here
                                .checked_sub(*back)
                                .and_then(|s| acc.vals.as_mut_slice().get_mut(s))
                            {
                                *v = OwnedValue::Null;
                            }
                        }
                        &lateral
                    }
                    None => return Ok(()),
                }
            } else {
                rows
            };
            // v0.17 (`planner`): an automatic index — the span of
            // the source's sorted rows this combination's key finds,
            // after the Bloom filter.
            #[cfg(feature = "planner")]
            let spanned;
            #[cfg(feature = "planner")]
            let rows = match sp.access.as_deref().and_then(|a| a.auto.as_deref()) {
                Some(ai) => {
                    let mut padded = acc.clone();
                    pad_sources(&mut padded, sources.get(idx..).unwrap_or(&[]));
                    spanned = self
                        .auto_lookup(ai, rows, idx, &mut st.bloom, &padded)
                        .await?;
                    &spanned
                }
                None => rows,
            };
            // v0.16 (`expr_index`): an index lookup on the sources
            // to the left — this combination's rows.
            #[cfg(feature = "expr_index")]
            let looked;
            #[cfg(feature = "expr_index")]
            let rows = match sp.access.as_deref() {
                #[cfg(feature = "planner")]
                Some(a) if a.auto.is_some() => rows,
                Some(a) if a.lateral => {
                    let mut padded = acc.clone();
                    pad_sources(&mut padded, sources.get(idx..).unwrap_or(&[]));
                    // v0.17 (`planner`): the Bloom filter first.
                    #[cfg(feature = "planner")]
                    let pass = match &a.bloom {
                        None => true,
                        Some(keys) => {
                            while st.bloom.len() <= idx {
                                st.bloom.push(None);
                            }
                            if st.bloom.as_slice().get(idx).is_some_and(|b| b.is_none()) {
                                let bits =
                                    alloc::boxed::Box::pin(self.bloom_rows(sp, keys.as_slice()))
                                        .await?;
                                if let Some(slot) = st.bloom.as_mut_slice().get_mut(idx) {
                                    *slot = Some(bits);
                                }
                            }
                            let bits = st
                                .bloom
                                .as_slice()
                                .get(idx)
                                .and_then(|b| b.as_ref())
                                .map_or(&[][..], |b| b.as_slice());
                            alloc::boxed::Box::pin(self.bloom_pass(a, bits, &padded)).await?
                        }
                    };
                    #[cfg(not(feature = "planner"))]
                    let pass = true;
                    looked = if pass {
                        self.access_rows(sp, a, &padded).await?
                    } else {
                        AVec::new()
                    };
                    &looked
                }
                _ => rows,
            };
            let mut any = false;
            for (ri, (vals, rowid)) in rows.iter().enumerate() {
                let mut acc2 = acc.clone();
                for v in vals.iter() {
                    acc2.vals.push(v.clone());
                }
                acc2.rowids.push(*rowid);
                let on_ok = match &sp.on {
                    None => true,
                    // A subquery in this ON was planned with its
                    // own slots after EVERY source of the FROM
                    // clause, but the row holds only sources
                    // 0..=idx here: evaluate it on a copy padded
                    // with the later sources as NULLs (an ON may
                    // not read them — see `plan_on`), so the
                    // subquery's rows land where it reads them.
                    // v0.16 regression: hipp read misaligned
                    // slots (wrong rows) for such an ON.
                    Some(on) if crate::query::has_sub(on) => {
                        let mut padded = acc2.clone();
                        pad_sources(&mut padded, sources.get(idx + 1..).unwrap_or(&[]));
                        self.cond_row_sub(on, &padded).await?
                    }
                    Some(on) => self.cond_row_sub(on, &acc2).await?,
                };
                if on_ok {
                    any = true;
                    mark_matched(&mut st.matched, idx, ri);
                    #[cfg(feature = "planner")]
                    if let Some(Some(k)) = st.keys.as_mut_slice().get_mut(idx) {
                        k.insert(row_key(vals, *rowid));
                    }
                    #[cfg(feature = "planner")]
                    let before = out.len();
                    self.join_step(
                        sources,
                        filter,
                        src_rows,
                        idx + 1,
                        acc2,
                        &mut *st,
                        &mut *out,
                    )
                    .await?;
                    // A semi-join source (v0.17, `planner`): its first
                    // row that made a joined row ends its loop.
                    #[cfg(feature = "planner")]
                    if sp.exists && out.len() > before {
                        break;
                    }
                }
            }
            if sp.kind.pads_right() && !any {
                let mut acc2 = acc;
                pad_sources(&mut acc2, core::slice::from_ref(sp));
                self.join_step(
                    sources,
                    filter,
                    src_rows,
                    idx + 1,
                    acc2,
                    &mut *st,
                    &mut *out,
                )
                .await?;
            }
            Ok(())
        })
    }

    /// One row's ORDER BY key, then — unless the top-N sorter skips the
    /// row (`TopN`: `None`) — its result columns, a column the key
    /// repeats taken from it, never computed again (`key_col`; v0.17).
    /// `grp`: a group's rows and representative (else row `r` alone).
    // (Boxed: inline, its evaluators' futures grew every projection's,
    // and a debug build's step overflowed a 512 KiB stack.)
    #[cfg(feature = "sql")]
    #[allow(clippy::too_many_arguments)]
    fn keyed<'a>(
        &'a mut self,
        items: &'a [RExpr],
        order: &'a [(RExpr, crate::sql::SortOrder)],
        cols: &'a [Option<usize>],
        grp: Option<(&'a [RowData], &'a RowData)>,
        r: &'a RowData,
        top: &'a mut TopN,
        out: &'a [Produced],
    ) -> KeyedFuture<'a, S::Error> {
        Box::pin(async move {
            if top.done {
                return Ok(None);
            }
            // (Under DISTINCT the result columns come first and a
            // repeat is dropped before its key is computed, a key term
            // naming a column copied from it: the pin's `codeDistinct`
            // ahead of `pushOntoSorter`; v0.17 review fix.)
            let mut keys: AVec<OwnedValue> = AVec::new();
            let mut vals: AVec<OwnedValue> = AVec::new();
            for pass in 0..3u8 {
                match (pass, &mut top.dist) {
                    (0, None) | (2, Some(_)) => {
                        for (k, (e, _)) in order.iter().enumerate() {
                            let at = cols.get(k).copied().flatten();
                            keys.push(match at.and_then(|j| vals.as_slice().get(j)) {
                                Some(v) => v.clone(),
                                None => match grp {
                                    Some((g, rep)) => self.eval_group_sub(e, g, rep).await?,
                                    None => self.eval_row_sub(e, r).await?,
                                },
                            });
                        }
                        if top.skip(out, keys.as_slice(), order, self.conn.pager.text_enc()) {
                            return Ok(None);
                        }
                    }
                    (1, d) => {
                        for (j, it) in items.iter().enumerate() {
                            vals.push(match key_col(cols, keys.as_slice(), j) {
                                Some(v) => v,
                                None => match grp {
                                    Some((g, rep)) => self.eval_group_sub(it, g, rep).await?,
                                    None => self.eval_row_sub(it, r).await?,
                                },
                            });
                        }
                        if let Some(c) = d
                            && c.repeats(out, vals.as_slice())
                        {
                            return Ok(None);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Some((vals, keys)))
        })
    }

    /// Group / project for a top-level query whose expressions
    /// contain subqueries (v0.6): `project_rows` with per-row /
    /// per-group subquery execution.
    #[cfg(feature = "sql")]
    async fn project_qp_async(
        &mut self,
        qp: &QueryPlan,
        rows: &[RowData],
        cap: Option<usize>,
        pre: (usize, usize, usize),
    ) -> Result<AVec<Produced>, S::Error> {
        let mut out = AVec::new();
        let cols = order_cols(qp.order_by.as_slice(), qp.items.as_slice());
        let (mut top, enc, order_by) = (
            TopN::new(pre.2).distinct(qp.distinct, qp.items.as_slice()),
            self.conn.pager.text_enc(),
            qp.order_by.as_slice(),
        );
        // Window calls (v0.16, `window`; see `project_rows`).
        #[cfg(feature = "window")]
        let wins = crate::window::calls(qp.items.as_slice(), qp.order_by.as_slice());
        #[cfg(feature = "window")]
        let cap = if wins.is_empty() { cap } else { None };
        // (A DISTINCT core drops its duplicates as they come, in
        // `keyed` (`TopN::dist`), so a cap counts distinct rows.)
        #[cfg(feature = "window")]
        let mut pend: AVec<WinUnit> = AVec::new();
        if !qp.has_agg {
            #[cfg(feature = "window")]
            let mut row_at = 0usize;
            for r in rows {
                #[cfg(feature = "window")]
                if !wins.is_empty() {
                    let mut ins = AVec::new();
                    for w in wins.iter() {
                        let mut v = AVec::new();
                        for k in crate::window::children(w) {
                            v.push(self.eval_row_sub(k, r).await?);
                        }
                        ins.push(v);
                    }
                    pend.push(WinUnit {
                        at: row_at,
                        rep: None,
                        ins,
                    });
                    row_at += 1;
                    continue;
                }
                // (`cap`: a plain core's LIMIT, rows past it unseen.)
                if cap.is_some_and(|c| out.len() >= c) {
                    break;
                }
                if out.len() < pre.0 {
                    out.push(skipped_row());
                    continue;
                }
                let Some((vals, keys)) = self
                    .keyed(
                        qp.items.as_slice(),
                        order_by,
                        cols.as_slice(),
                        None,
                        r,
                        &mut top,
                        out.as_slice(),
                    )
                    .await?
                else {
                    continue;
                };
                let rowid = if qp.sources.len() == 1 {
                    r.rowids.as_slice()[0]
                } else {
                    None
                };
                out.push(Produced {
                    out: vals,
                    keys,
                    rowid,
                });
                top.push(out.as_slice(), qp.order_by.as_slice(), enc);
            }
            #[cfg(feature = "window")]
            if !wins.is_empty() {
                return self
                    .win_project_async(
                        qp.items.as_slice(),
                        qp.order_by.as_slice(),
                        qp.sources.len() == 1,
                        wins.as_slice(),
                        pend,
                        rows,
                        &[],
                        (pre, qp.distinct),
                    )
                    .await;
            }
            return Ok(out);
        }
        // Grouping, mirroring project_rows but with per-row
        // subquery execution for the keys.
        let total_width: usize = qp.sources.iter().map(|s| s.ncols).sum();
        let empty_rep = RowData {
            vals: {
                let mut v = AVec::new();
                for _ in 0..total_width {
                    v.push(OwnedValue::Null);
                }
                v
            },
            rowids: {
                let mut v = AVec::new();
                for _ in qp.sources.iter() {
                    v.push(None);
                }
                v
            },
            subs: crate::query::Subs::default(),
        };
        let mut groups: AVec<(AVec<OwnedValue>, AVec<RowData>)> = AVec::new();
        if qp.group_by.is_empty() {
            let mut all = AVec::new();
            for r in rows {
                all.push(r.clone());
            }
            groups.push((AVec::new(), all));
        } else {
            // v0.16: groups form and sort under each term's
            // collation (a NOCASE column groups 'a' with 'A').
            let gcolls = crate::query::exprs_colls(qp.group_by.as_slice());
            let gdesc = group_desc(
                qp.group_by.as_slice(),
                qp.items.as_slice(),
                qp.order_by.as_slice(),
            );
            // (Rows that arrive grouped close a group at the next key:
            // `groups_adjacent`.)
            let adj = groups_adjacent(qp.sources.as_slice(), qp.group_by.as_slice(), 0);
            for r in rows {
                let mut key = AVec::new();
                for g in qp.group_by.iter() {
                    key.push(self.eval_row_sub(g, r).await?);
                }
                let mut found = None;
                let from = if adj {
                    groups.len().saturating_sub(1)
                } else {
                    0
                };
                for (gi, (k, _)) in groups.iter().enumerate().skip(from) {
                    if k.len() == key.len()
                        && k.iter()
                            .zip(key.iter())
                            .zip(gcolls.iter())
                            .all(|((a, b), c)| crate::query::values_equal_coll(a, b, *c))
                    {
                        found = Some(gi);
                        break;
                    }
                }
                match found {
                    Some(gi) => groups.as_mut_slice()[gi].1.push(r.clone()),
                    None => {
                        let mut g = AVec::new();
                        g.push(r.clone());
                        groups.push((key, g));
                    }
                }
            }
            if !adj {
                let enc = self.conn.pager.text_enc();
                sort_groups(
                    groups.as_mut_slice(),
                    gcolls.as_slice(),
                    gdesc.as_slice(),
                    enc,
                );
            }
        }
        let lazy = lazy_aggs(qp.items.as_slice(), qp.order_by.as_slice());
        #[cfg(feature = "window")]
        let mut group_at = usize::MAX;
        for (_, grows) in groups.iter() {
            #[cfg(feature = "window")]
            {
                group_at = group_at.wrapping_add(1);
            }
            if cap.is_some_and(|c| out.len() >= c) {
                break;
            }
            let rep = self
                .pick_rep_qp_async(qp, grows.as_slice(), &empty_rep)
                .await?;
            if let Some(h) = &qp.having {
                let mut early = AVec::new();
                having_early(h, qp.group_by.as_slice(), &mut early);
                let mut pass = true;
                for c in early.iter() {
                    pass &= crate::query::truthy(
                        &self.eval_group_sub(c, grows.as_slice(), &rep).await?,
                    ) == Some(true);
                }
                if !pass {
                    continue;
                }
            }
            // Every aggregate of the group finalizes before its HAVING
            // runs, the HAVING's own included (its AND / OR then stop
            // early over the values), or before result terms that may
            // skip one (`lazy_aggs`).
            // (A group the OFFSET skips steps them too: `pre_skip`; and
            // one the top-N sorter may skip, as the pin finalizes every
            // group before its sorter sees it: `TopN`.)
            if qp.having.is_some() || lazy || out.len() < pre.0 || top.lim != usize::MAX {
                let mut aggs = group_aggs(qp.items.as_slice(), qp.order_by.as_slice());
                if let Some(h) = &qp.having {
                    crate::query::collect_outer_aggs(h, &mut aggs);
                }
                for a in aggs.iter() {
                    self.eval_group_sub(a, grows.as_slice(), &rep).await?;
                }
            }
            if let Some(h) = &qp.having
                && !self.cond_group_sub(h, grows.as_slice(), &rep).await?
            {
                continue;
            }
            #[cfg(feature = "window")]
            if !wins.is_empty() {
                let mut ins = AVec::new();
                for w in wins.iter() {
                    let mut v = AVec::new();
                    for k in crate::window::children(w) {
                        v.push(self.eval_group_sub(k, grows.as_slice(), &rep).await?);
                    }
                    ins.push(v);
                }
                pend.push(WinUnit {
                    at: group_at,
                    rep: Some(rep),
                    ins,
                });
                continue;
            }
            // A group the OFFSET skips: its aggregates have stepped,
            // its result columns are never computed (`pre_skip`).
            if out.len() < pre.0 {
                out.push(skipped_row());
                continue;
            }
            let Some((vals, keys)) = self
                .keyed(
                    qp.items.as_slice(),
                    order_by,
                    cols.as_slice(),
                    Some((grows.as_slice(), &rep)),
                    &rep,
                    &mut top,
                    out.as_slice(),
                )
                .await?
            else {
                continue;
            };
            out.push(Produced {
                out: vals,
                keys,
                rowid: None,
            });
            top.push(out.as_slice(), order_by, enc);
        }
        #[cfg(feature = "window")]
        if !wins.is_empty() {
            return self
                .win_project_async(
                    qp.items.as_slice(),
                    qp.order_by.as_slice(),
                    false,
                    wins.as_slice(),
                    pend,
                    rows,
                    groups.as_slice(),
                    (pre, qp.distinct),
                )
                .await;
        }
        Ok(out)
    }

    /// Group / project for a subquery (v0.6): `project_rows`
    /// over combined (outer ++ inner) rows; the empty-group
    /// representative keeps the outer row's values and pads the
    /// subquery's own columns with NULLs.
    #[cfg(feature = "sql")]
    async fn sub_project(
        &mut self,
        plan: &crate::query::SubPlan,
        outer: &RowData,
        rows: &[RowData],
        cap: Option<usize>,
        pre: (usize, usize, usize),
    ) -> Result<AVec<Produced>, S::Error> {
        let mut out = AVec::new();
        let cols = order_cols(plan.order_by.as_slice(), plan.items.as_slice());
        let (mut top, enc, order_by) = (
            TopN::new(pre.2).distinct(plan.distinct, plan.items.as_slice()),
            self.conn.pager.text_enc(),
            plan.order_by.as_slice(),
        );
        // Window calls (v0.16, `window`; see `project_rows`).
        #[cfg(feature = "window")]
        let wins = crate::window::calls(plan.items.as_slice(), plan.order_by.as_slice());
        #[cfg(feature = "window")]
        let cap = if wins.is_empty() { cap } else { None };
        // (A DISTINCT core drops its duplicates as they come, in
        // `keyed` (`TopN::dist`), so a cap counts distinct rows.)
        #[cfg(feature = "window")]
        let mut pend: AVec<WinUnit> = AVec::new();
        if !plan.has_agg {
            #[cfg(feature = "window")]
            let mut row_at = 0usize;
            for r in rows {
                #[cfg(feature = "window")]
                if !wins.is_empty() {
                    let mut ins = AVec::new();
                    for w in wins.iter() {
                        let mut v = AVec::new();
                        for k in crate::window::children(w) {
                            v.push(self.eval_row_sub(k, r).await?);
                        }
                        ins.push(v);
                    }
                    pend.push(WinUnit {
                        at: row_at,
                        rep: None,
                        ins,
                    });
                    row_at += 1;
                    continue;
                }
                // (`cap`: a plain core's LIMIT, rows past it unseen.)
                if cap.is_some_and(|c| out.len() >= c) {
                    break;
                }
                if out.len() < pre.0 {
                    out.push(skipped_row());
                    continue;
                }
                let Some((vals, keys)) = self
                    .keyed(
                        plan.items.as_slice(),
                        order_by,
                        cols.as_slice(),
                        None,
                        r,
                        &mut top,
                        out.as_slice(),
                    )
                    .await?
                else {
                    continue;
                };
                out.push(Produced {
                    out: vals,
                    keys,
                    rowid: None,
                });
                top.push(out.as_slice(), plan.order_by.as_slice(), enc);
            }
            #[cfg(feature = "window")]
            if !wins.is_empty() {
                return self
                    .win_project_async(
                        plan.items.as_slice(),
                        plan.order_by.as_slice(),
                        false,
                        wins.as_slice(),
                        pend,
                        rows,
                        &[],
                        (pre, plan.distinct),
                    )
                    .await;
            }
            return Ok(out);
        }
        // Grouping: keys evaluate per combined row.
        let inner_width: usize = plan.sources.iter().map(|s| s.ncols).sum();
        let empty_rep = RowData {
            vals: {
                let mut v = outer.vals.clone();
                for _ in 0..inner_width {
                    v.push(OwnedValue::Null);
                }
                v
            },
            rowids: {
                let mut v = outer.rowids.clone();
                for _ in plan.sources.iter() {
                    v.push(None);
                }
                v
            },
            subs: outer.subs.clone(),
        };
        let mut groups: AVec<(AVec<OwnedValue>, AVec<RowData>)> = AVec::new();
        if plan.group_by.is_empty() {
            let mut all = AVec::new();
            for r in rows {
                all.push(r.clone());
            }
            groups.push((AVec::new(), all));
        } else {
            // v0.16: groups form and sort under each term's
            // collation (a NOCASE column groups 'a' with 'A').
            let gcolls = crate::query::exprs_colls(plan.group_by.as_slice());
            let gdesc = group_desc(
                plan.group_by.as_slice(),
                plan.items.as_slice(),
                plan.order_by.as_slice(),
            );
            // (Rows that arrive grouped close a group at the next key:
            // `groups_adjacent`.)
            let adj = groups_adjacent(
                plan.sources.as_slice(),
                plan.group_by.as_slice(),
                outer.vals.len(),
            );
            for r in rows {
                let mut key = AVec::new();
                for g in plan.group_by.iter() {
                    key.push(self.eval_row_sub(g, r).await?);
                }
                let mut found = None;
                let from = if adj {
                    groups.len().saturating_sub(1)
                } else {
                    0
                };
                for (gi, (k, _)) in groups.iter().enumerate().skip(from) {
                    if k.len() == key.len()
                        && k.iter()
                            .zip(key.iter())
                            .zip(gcolls.iter())
                            .all(|((a, b), c)| crate::query::values_equal_coll(a, b, *c))
                    {
                        found = Some(gi);
                        break;
                    }
                }
                match found {
                    Some(gi) => groups.as_mut_slice()[gi].1.push(r.clone()),
                    None => {
                        let mut g = AVec::new();
                        g.push(r.clone());
                        groups.push((key, g));
                    }
                }
            }
            if !adj {
                let enc = self.conn.pager.text_enc();
                sort_groups(
                    groups.as_mut_slice(),
                    gcolls.as_slice(),
                    gdesc.as_slice(),
                    enc,
                );
            }
        }
        let lazy = lazy_aggs(plan.items.as_slice(), plan.order_by.as_slice());
        #[cfg(feature = "window")]
        let mut group_at = usize::MAX;
        for (_, grows) in groups.iter() {
            #[cfg(feature = "window")]
            {
                group_at = group_at.wrapping_add(1);
            }
            if cap.is_some_and(|c| out.len() >= c) {
                break;
            }
            let rep = self
                .pick_rep_sub_async(plan, grows.as_slice(), &empty_rep)
                .await?;
            if let Some(h) = &plan.having {
                let mut early = AVec::new();
                having_early(h, plan.group_by.as_slice(), &mut early);
                let mut pass = true;
                for c in early.iter() {
                    pass &= crate::query::truthy(
                        &self.eval_group_sub(c, grows.as_slice(), &rep).await?,
                    ) == Some(true);
                }
                if !pass {
                    continue;
                }
            }
            // (A group the OFFSET or the top-N sorter skips steps them
            // too: `pre_skip`, `TopN`.)
            if plan.having.is_some() || lazy || out.len() < pre.0 || top.lim != usize::MAX {
                let mut aggs = group_aggs(plan.items.as_slice(), plan.order_by.as_slice());
                if let Some(h) = &plan.having {
                    crate::query::collect_outer_aggs(h, &mut aggs);
                }
                for a in aggs.iter() {
                    self.eval_group_sub(a, grows.as_slice(), &rep).await?;
                }
            }
            if let Some(h) = &plan.having
                && !self.cond_group_sub(h, grows.as_slice(), &rep).await?
            {
                continue;
            }
            #[cfg(feature = "window")]
            if !wins.is_empty() {
                let mut ins = AVec::new();
                for w in wins.iter() {
                    let mut v = AVec::new();
                    for k in crate::window::children(w) {
                        v.push(self.eval_group_sub(k, grows.as_slice(), &rep).await?);
                    }
                    ins.push(v);
                }
                pend.push(WinUnit {
                    at: group_at,
                    rep: Some(rep),
                    ins,
                });
                continue;
            }
            // A group the OFFSET skips: its aggregates have stepped,
            // its result columns are never computed (`pre_skip`).
            if out.len() < pre.0 {
                out.push(skipped_row());
                continue;
            }
            let Some((vals, keys)) = self
                .keyed(
                    plan.items.as_slice(),
                    order_by,
                    cols.as_slice(),
                    Some((grows.as_slice(), &rep)),
                    &rep,
                    &mut top,
                    out.as_slice(),
                )
                .await?
            else {
                continue;
            };
            out.push(Produced {
                out: vals,
                keys,
                rowid: None,
            });
            top.push(out.as_slice(), order_by, enc);
        }
        #[cfg(feature = "window")]
        if !wins.is_empty() {
            return self
                .win_project_async(
                    plan.items.as_slice(),
                    plan.order_by.as_slice(),
                    false,
                    wins.as_slice(),
                    pend,
                    rows,
                    groups.as_slice(),
                    (pre, plan.distinct),
                )
                .await;
        }
        Ok(out)
    }

    /// The window path of `project_qp_async` / `sub_project`
    /// (v0.16, `window`): the projection
    /// evaluates through `eval_row_sub` / `eval_group_sub`.
    #[cfg(feature = "window")]
    #[allow(clippy::too_many_arguments)]
    async fn win_project_async(
        &mut self,
        items: &[RExpr],
        order_by: &[(RExpr, crate::sql::SortOrder)],
        single: bool,
        wins: &[&RExpr],
        mut units: AVec<WinUnit>,
        rows: &[RowData],
        groups: &[(AVec<OwnedValue>, AVec<RowData>)],
        (pre, distinct): ((usize, usize, usize), bool),
    ) -> Result<AVec<Produced>, S::Error> {
        let mut seen = RowSet::new(items);
        let res = win_results::<S::Error>(
            wins,
            &mut units,
            items,
            order_by,
            self.conn.pager.text_enc(),
            self.conn.env.calls(),
        );
        #[cfg(feature = "error_text")]
        if let Err(Error::Schema { kind }) = &res {
            crate::window::note_fault(&self.conn.env.notes, wins, *kind);
        }
        let (order, vals, ti, to) = res?;
        let empty = RowData::empty();
        let mut out = AVec::with_capacity(order.len());
        let (mut top, enc) = (TopN::new(pre.2), self.conn.pager.text_enc());
        for &u in order.iter() {
            let (Some(unit), Some(v)) = (units.as_slice().get(u), vals.as_slice().get(u)) else {
                continue;
            };
            // Rows past the LIMIT of a window query no sorter or
            // DISTINCT handles are never computed (v0.17 review fix:
            // the pin's loop over the window rewrite's rows stops
            // there).
            if out.len() >= pre.1 {
                break;
            }
            if out.len() < pre.0 {
                out.push(skipped_row());
                continue;
            }
            let mut vs = AVec::new();
            let mut keys = AVec::new();
            let mut rowid = None;
            // The ORDER BY key first: a row the top-N sorter skips has
            // no column computed (`TopN`). Under DISTINCT the columns
            // come first, a repeat computing no key (`keyed`).
            let (a, b) = if distinct { (&ti, &to) } else { (&to, &ti) };
            for (k, t) in a.iter().chain(b.iter()).enumerate() {
                if k == a.len()
                    && if distinct {
                        seen.repeats(out.as_slice(), vs.as_slice())
                    } else {
                        top.skip(out.as_slice(), keys.as_slice(), order_by, enc)
                    }
                {
                    break;
                }
                let mut e = t.clone();
                crate::window::fill(&mut e, v.as_slice());
                let x = match &unit.rep {
                    None => {
                        let r = rows.get(unit.at).unwrap_or(&empty);
                        if single {
                            rowid = r.rowids.as_slice().first().copied().flatten();
                        }
                        self.eval_row_sub(&e, r).await?
                    }
                    Some(rep) => {
                        let g = groups.get(unit.at).map(|g| g.1.as_slice()).unwrap_or(&[]);
                        self.eval_group_sub(&e, g, rep).await?
                    }
                };
                if (k < a.len()) != distinct {
                    keys.push(x);
                } else {
                    vs.push(x);
                }
            }
            if vs.len() < ti.len() || keys.len() < to.len() {
                continue;
            }
            if distinct && seen.repeats(out.as_slice(), vs.as_slice()) {
                continue;
            }
            out.push(Produced {
                out: vs,
                keys,
                rowid,
            });
            top.push(out.as_slice(), order_by, enc);
        }
        Ok(out)
    }

    // ---------------- v0.4 DDL ----------------

    #[cfg(feature = "query")]
    async fn step_alter(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_alter().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    /// `ALTER TABLE ... ADD COLUMN` (v0.4): rewrite the table's
    /// schema row with the plan-time-computed SQL text, keeping
    /// the schema rowid (creation order is schema order). The
    /// table's records are untouched — short records already
    /// materialise the new column's default on read (§5.5).
    #[cfg(feature = "query")]
    async fn exec_alter(&mut self) -> Result<(), S::Error> {
        let Plan::AlterAdd {
            root,
            table,
            new_sql,
            verify,
            empty_only,
        } = &self.plan
        else {
            unreachable!()
        };
        let (root, table, new_sql, verify, empty_only) = (
            *root,
            table.clone(),
            new_sql.clone(),
            verify.clone(),
            *empty_only,
        );
        if let Some(kind) = empty_only {
            let mut cursor = ScanCursor::new(root);
            let mut buf = AVec::new();
            if cursor
                .next_row_into(&mut self.conn.pager, &mut buf)
                .await?
                .is_some()
            {
                #[cfg(feature = "error_text")]
                if let Ast::AlterAddColumn { column: c, .. } = &self.ast
                    && kind == SchemaKind::CannotAddColumn
                {
                    let _: Error<S::Error> = says!(
                        self.arena,
                        CannotAddColumn,
                        "{}",
                        if c.generated {
                            "cannot add a STORED column"
                        } else if c.default_expr.is_some() {
                            "Cannot add a column with non-constant default"
                        } else {
                            "Cannot add a NOT NULL column with default value NULL"
                        }
                    );
                }
                return Err(Error::Schema { kind });
            }
        }
        let mut cursor = ScanCursor::new(1);
        let mut buf = AVec::new();
        let mut found = None;
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
            if values.len() >= 2
                && matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"table"))
                && matches!(&values.as_slice()[1], Value::Text(n) if eq_ci(n, table.as_slice()))
            {
                found = Some(rowid);
                break;
            }
        }
        let Some(srowid) = found else {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            });
        };
        let mut vals: AVec<Value<'_>> = AVec::new();
        vals.push(Value::Text(b"table"));
        vals.push(Value::Text(table.as_slice()));
        vals.push(Value::Text(table.as_slice()));
        vals.push(Value::Integer(i64::from(root)));
        vals.push(Value::Text(new_sql.as_slice()));
        let mut rec = AVec::new();
        encode_record(vals.as_slice(), &mut rec);
        btree::btree_replace(&mut self.conn.pager, 1, srowid, rec.as_slice()).await?;
        // v0.16: verify existing rows under the new definition
        // (NOT NULL, STRICT, CHECK — ABORT semantics, as the
        // pin's post-ADD check raises); any failure rolls the
        // whole ALTER back (step_alter).
        if let Some(v) = verify {
            let gcols = v.rules.gcols.as_ref();
            let ncols = v.defaults.len();
            let mut cursor = ScanCursor::new(root);
            let mut buf = AVec::new();
            while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let mut row = crate::rules::decode_rec::<S::Error>(
                    buf.as_slice(),
                    ncols,
                    v.defaults.as_slice(),
                    gcols.map(|g| g.virt.as_slice()),
                )?;
                v.rules.resolve::<S::Error>(
                    row.as_mut_slice(),
                    &mut crate::query::Subs::default(),
                    rowid,
                    v.not_null.as_slice(),
                    v.defaults.as_slice(),
                    v.affs.as_slice(),
                    v.rowid_alias,
                    ConflictAction::Abort,
                    #[cfg(feature = "sql")]
                    NnActs {
                        acts: &[],
                        failed: &core::cell::Cell::new(None),
                    },
                    None,
                    Some(&self.conn.env),
                )?;
            }
        }
        self.conn.pager.bump_schema_cookie();
        #[cfg(feature = "temp_triggers")]
        self.conn.alter_rebind().await?;
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    #[cfg(feature = "query")]
    async fn step_create_view(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_create_view().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    /// `CREATE VIEW` (v0.4): a schema row with type `view`, root
    /// page 0, and the statement text as issued. Inert — nothing
    /// else happens, ever (SPEC §2).
    #[cfg(feature = "query")]
    async fn exec_create_view(&mut self) -> Result<(), S::Error> {
        let Ast::CreateView {
            name,
            if_not_exists,
            ..
        } = &self.ast
        else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        // One namespace for tables, views and indexes; IF NOT EXISTS
        // excuses a table or view of the name, never an index (the
        // pin's "there is already an index named i", v0.16 review
        // fix).
        match self
            .conn
            .catalog
            .taken(&self.conn.catalog_arena, name_b.as_slice())
        {
            Some(true) => {
                return Err(crate::error::named_err!(
                    &self.arena,
                    DuplicateIndex,
                    b"there is already an index named ",
                    name_b.as_slice()
                ));
            }
            Some(false) if *if_not_exists => {
                self.phase = Phase::Done;
                return Ok(());
            }
            Some(false) => {
                return Err(crate::error::named_err!(
                    &self.arena,
                    DuplicateView,
                    if self
                        .conn
                        .catalog
                        .find_view(&self.conn.catalog_arena, name_b.as_slice())
                        .is_some()
                    {
                        b"view "
                    } else {
                        b"table "
                    },
                    as_written(&self.arena, self.sql_text, *name),
                    b" already exists"
                ));
            }
            None => {}
        }
        let raw = handle_bytes(&self.arena, self.sql_text);
        let sql_text = trimmed_sql_text::<S::Error>(raw, &self.arena)?;
        self.insert_schema_row(
            b"view",
            name_b.as_slice(),
            name_b.as_slice(),
            0,
            Some(sql_text.as_slice()),
        )
        .await?;
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    #[cfg(feature = "query")]
    async fn step_drop_view(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        let r = self.exec_drop_view().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            Err(e) => {
                abort_write!(self, &e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "query")]
    async fn exec_drop_view(&mut self) -> Result<(), S::Error> {
        let Plan::DropView { exists } = &self.plan else {
            unreachable!()
        };
        if !*exists {
            return Ok(());
        }
        let Ast::DropView { name, .. } = &self.ast else {
            unreachable!()
        };
        let name_b = copy_vec(handle_bytes(&self.arena, *name));
        // The TEMP triggers on it go with it too (v0.17, #96).
        #[cfg(feature = "temp_triggers")]
        self.conn.drop_foreign(name_b.as_slice()).await?;
        let mut cursor = ScanCursor::new(1);
        let mut buf = AVec::new();
        let mut found = None;
        // Its triggers go with it (v0.16, every profile).
        let mut trigs = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
            if values.len() >= 3
                && matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"trigger"))
                && matches!(&values.as_slice()[2], Value::Text(n) if eq_ci(n, name_b.as_slice()))
            {
                #[cfg(feature = "temp_triggers")]
                if matches!(&values.as_slice()[1], Value::Text(n) if self.conn.is_foreign_trigger(n))
                {
                    continue;
                }
                trigs.push(rowid);
            }
            if values.len() >= 2
                && found.is_none()
                && matches!(&values.as_slice()[0], Value::Text(t) if eq_ci(t, b"view"))
                && matches!(&values.as_slice()[1], Value::Text(n) if eq_ci(n, name_b.as_slice()))
            {
                found = Some(rowid);
            }
        }
        let Some(srowid) = found else {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownView,
            });
        };
        while let Some(r) = trigs.pop() {
            btree::btree_delete(&mut self.conn.pager, 1, r).await?;
        }
        btree::btree_delete(&mut self.conn.pager, 1, srowid).await?;
        self.conn.pager.bump_schema_cookie();
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// Number of result columns (0 for non-SELECT statements
    /// without a RETURNING clause). With feature `params`, a
    /// statement whose planning was deferred to its first step
    /// (see `Connection::prepare`) reports 0 until it is
    /// stepped.
    pub fn column_count(&self) -> usize {
        #[cfg(feature = "pragma_settings")]
        if self.count_label().is_some() {
            return 1;
        }
        match &self.plan {
            Plan::Scan { out, .. } => out.len(),
            #[cfg(feature = "query")]
            Plan::Query(q) => q.width,
            #[cfg(feature = "sql")]
            Plan::Pragma(p) => p.width(),
            #[cfg(feature = "sql")]
            Plan::Temp { width, .. } => *width,
            #[cfg(feature = "attach")]
            Plan::Att(a) => a.width,
            #[cfg(feature = "sql")]
            Plan::Insert { returning, .. } => returning.len(),
            #[cfg(feature = "sql")]
            Plan::Update { returning, .. } => returning.len(),
            #[cfg(feature = "sql")]
            Plan::Delete { returning, .. } => returning.len(),
            #[cfg(feature = "triggers")]
            Plan::Instead(ip) => ip.returning_width(),
            #[cfg(feature = "explain")]
            Plan::Explain(_) => 4,
            #[cfg(all(feature = "explain", feature = "vm"))]
            Plan::Bytecode(_) => 8,
            #[cfg(any(feature = "rtree", feature = "fts5"))]
            Plan::Vtab(v) => v.returns(),
            _ => 0,
        }
    }

    /// The pin's `sqlite3_stmt_isexplain`: 2 for an `EXPLAIN QUERY
    /// PLAN` statement (v0.16, `explain`), whose four result columns
    /// are `id`, `parent`, `notused` and `detail`; 1 for a plain
    /// `EXPLAIN` (with the hidden `vm` feature: `addr`, `opcode`,
    /// `p1` ... `p5`, `comment`); 0 otherwise.
    pub fn is_explain(&self) -> u8 {
        #[cfg(feature = "explain")]
        if matches!(self.plan, Plan::Explain(_)) {
            return 2;
        }
        #[cfg(all(feature = "explain", feature = "vm"))]
        if matches!(self.plan, Plan::Bytecode(_)) {
            return 1;
        }
        0
    }

    /// The name of result column `i` (0-based), the pin's
    /// `sqlite3_column_name` under its default `short_column_names`
    /// (v0.17, `sql`): an `AS` alias; an unaliased column reference's
    /// column as its table, view, subquery or CTE names it (a rowid
    /// by the INTEGER PRIMARY KEY's name, else `rowid`); `*` expanded;
    /// any other expression by its text as written; `column1`, ...
    /// for VALUES; a PRAGMA's columns; RETURNING by the same rules.
    /// `None` when `i` is not below `column_count()`.
    ///
    /// Worked out from the statement's text and the catalog on the
    /// first call (a statement that never asks pays nothing). The
    /// bytes are UTF-8 unless the database file names a column in
    /// some other encoding.
    #[cfg(feature = "sql")]
    pub fn column_name(&self, i: usize) -> Option<&[u8]> {
        self.col_meta()?
            .names
            .as_slice()
            .get(i)
            .map(|n| n.as_slice())
    }

    /// The declared type of result column `i` (0-based), the pin's
    /// `sqlite3_column_decltype` (v0.17, `sql`): for a column
    /// reference, its column's declared type as `PRAGMA table_info`
    /// shows it (`varchar(10)`, `INTEGER`, ...), followed through
    /// subqueries, views and CTEs (a compound's rightmost core); a
    /// rowid's `INTEGER`; a scalar subquery's first column's. `None`
    /// for any other expression (`b + 1`, `CAST(...)`, `x COLLATE
    /// nocase`, an aggregate), for a column declared without a type,
    /// and when `i` is not below `column_count()`.
    #[cfg(feature = "sql")]
    pub fn column_decltype(&self, i: usize) -> Option<&[u8]> {
        self.col_meta()?
            .decls
            .as_slice()
            .get(i)?
            .as_ref()
            .map(|d| d.as_slice())
    }

    /// The cached names and types; `None` while the statement has no
    /// result column (a statement whose planning waits for its first
    /// step has none yet, so nothing is cached before then).
    #[cfg(feature = "sql")]
    fn col_meta(&self) -> Option<&colnames::ColMeta> {
        let w = self.column_count();
        if w == 0 {
            return None;
        }
        Some(self.col_meta.get_or_init(|| self.compute_col_meta(w)))
    }

    /// The current row's value at `i` (valid until the next `step`).
    pub fn column_value(&self, i: usize) -> Option<Value<'_>> {
        self.current.as_slice().get(i).map(|v| v.as_value())
    }

    pub fn column_is_null(&self, i: usize) -> bool {
        matches!(
            self.current.as_slice().get(i),
            Some(OwnedValue::Null) | None
        )
    }

    pub fn column_i64(&self, i: usize) -> Option<i64> {
        match self.current.as_slice().get(i) {
            Some(OwnedValue::Integer(v)) => Some(*v),
            Some(OwnedValue::Real(f)) => Some(*f as i64),
            _ => None,
        }
    }

    pub fn column_f64(&self, i: usize) -> Option<f64> {
        match self.current.as_slice().get(i) {
            Some(OwnedValue::Real(f)) => Some(*f),
            Some(OwnedValue::Integer(v)) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn column_bytes(&self, i: usize) -> Option<&[u8]> {
        match self.current.as_slice().get(i) {
            Some(OwnedValue::Text(b)) | Some(OwnedValue::Blob(b)) => Some(b.as_slice()),
            _ => None,
        }
    }

    /// Rowid of the current scan row.
    pub fn rowid(&self) -> Option<i64> {
        self.current_rowid
    }

    /// Statement arena high-water mark (§7.5.3 stats).
    pub fn arena_high_water(&self) -> usize {
        self.arena.high_water()
    }
}

/// A boxed subquery-execution future (v0.6).
#[cfg(feature = "sql")]
type SubplanFuture<'x, E> = core::pin::Pin<
    alloc::boxed::Box<dyn core::future::Future<Output = Result<AVec<AVec<OwnedValue>>, E>> + 'x>,
>;

/// A boxed keyed-projection future (v0.17, `Statement::keyed`): a
/// row's values and ORDER BY key, `None` when the top-N sorter skips
/// it.
#[cfg(feature = "sql")]
type KeyedFuture<'x, E> = core::pin::Pin<
    alloc::boxed::Box<
        dyn core::future::Future<Output = Result<Option<(AVec<OwnedValue>, AVec<OwnedValue>)>, E>>
            + 'x,
    >,
>;

/// A boxed recursive condition future (v0.16, `cond_is_sub`).
#[cfg(feature = "sql")]
type CondFuture<'x, E> =
    core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = Result<bool, E>> + 'x>>;

/// A boxed recursive-join future (v0.6).
#[cfg(feature = "sql")]
type JoinFuture<'x, E> =
    core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = Result<(), E>> + 'x>>;

/// The result-column name of one SELECT item (v0.9): the
/// alias when written, else the column name for a direct
/// column reference, else the expression's source text (the
/// pin's naming rules, header-verified).
#[cfg(feature = "query")]
fn item_name(
    arena: &Arena,
    e: &Expr,
    alias: &Option<crate::arena::ABytes>,
    text: &crate::arena::ABytes,
) -> AVec<u8> {
    // (Under a COLLATE too, `sqlite3ColumnsFromExprList`, v0.17: `SELECT
    // x FROM (SELECT x COLLATE nocase FROM t)` had no column x.)
    #[cfg(feature = "sql")]
    let e = {
        let mut e = e;
        while let Expr::Collate(x, ..) = e {
            e = x;
        }
        e
    };
    let h = match (alias, e) {
        (Some(a), _) => *a,
        (None, Expr::Column { name, .. }) => *name,
        #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
        (None, Expr::TrigValue(.., Some(name), _)) => **name,
        _ => *text,
    };
    copy_vec(handle_bytes(arena, h))
}

/// A VALUES core's result column name (v0.9): `column1`,
/// `column2`, ... (pin-verified via the CLI header).
#[cfg(feature = "query")]
#[cfg_attr(not(feature = "sql"), allow(dead_code))]
fn values_col_name(i: usize) -> AVec<u8> {
    let mut v = AVec::new();
    v.extend_from_slice(b"column");
    crate::record::render_int((i + 1) as i64, &mut v);
    v
}

/// The pin's `countOfViewOptimization` (v0.17 review fix): `SELECT
/// count(*) FROM (a UNION ALL b ...)` — one FROM subquery that is not a
/// CTE's own body, read through any plain `SELECT ... FROM (...)` the
/// flattener merges first, no WHERE / GROUP BY / HAVING / ORDER BY, arms
/// with no WHERE, LIMIT, aggregate or DISTINCT — becomes the sum of
/// each arm's `(SELECT count(*) FROM arm)` (each optimized in turn),
/// which the pin refuses as "Expression tree is too large" once the
/// arms reach the depth limit (1000: a VALUES chain).
#[cfg(feature = "sql")]
fn count_of_view(stmt: &SelectStmt, arena: &Arena, depth: usize) -> bool {
    // A core the flattener merges whole: no clause but its FROM.
    fn plain(c: &SelectStmt) -> bool {
        c.filter.is_none()
            && c.limit.is_none()
            && !c.distinct
            && c.group_by.is_empty()
            && c.having.is_none()
            && !c.items.iter().any(|it| match it {
                SelectItem::Expr(e, ..) => {
                    crate::rules::expr_any(e, &mut |x| matches!(x, Expr::Func { .. }))
                }
                _ => false,
            })
    }
    // `SELECT count(*) FROM f` (`f` read through merged cores).
    fn deep(mut f: &crate::sql::FromSource, depth: usize) -> bool {
        loop {
            let Some(d) = f.derived.as_deref() else {
                return false;
            };
            if !d.compound.is_empty() {
                let arms = core::iter::once(d).chain(d.compound.iter().map(|(_, c)| c));
                return f.cte.as_ref().is_none_or(|c| c.view)
                    && plain(d)
                    && d.compound
                        .iter()
                        .all(|(op, c)| *op == crate::sql::CompoundOp::UnionAll && plain(c))
                    && (d.compound.len().saturating_add(1) >= depth
                        || arms.into_iter().any(|c| match c.from.as_slice() {
                            [g] => c.order_by.is_empty() && deep(g, depth),
                            _ => false,
                        }));
            }
            match d.from.as_slice() {
                [g] if plain(d) && d.values.is_empty() && d.order_by.is_empty() => f = g,
                _ => return false,
            }
        }
    }
    let call = match stmt.items.as_slice() {
        [
            SelectItem::Expr(
                Expr::Func {
                    name, star, clause, ..
                },
                ..,
            ),
        ] => *star && clause.is_none() && handle_bytes(arena, *name).eq_ignore_ascii_case(b"count"),
        _ => false,
    };
    match stmt.from.as_slice() {
        [f] if call
            && stmt.filter.is_none()
            && stmt.having.is_none()
            && stmt.group_by.is_empty()
            && stmt.order_by.is_empty() =>
        {
            deep(f, depth)
        }
        _ => false,
    }
}

/// How often the loops around a SELECT core run it (v0.17, `planner`):
/// the pin's `Parse.nQueryLoop`, to which each `sqlite3WhereBegin` adds
/// its output row estimate while its loops' bodies are coded. A
/// subquery coded there starts its own path solver at that many rows
/// (at most 28), so its automatic indexes pay sooner.
#[cfg(feature = "planner")]
#[derive(Debug, Clone, Copy)]
struct QLoop {
    /// `nQueryLoop` where the core is coded (a LogEst), or `UNKNOWN`.
    outer: i32,
    /// `nQueryLoop` inside the core's own loops.
    inner: i32,
    /// The core is planned for its row estimate: the subqueries of its
    /// expressions are planned once, their loops' count unknown.
    probe: bool,
    /// A core planned with `outer` unknown would have used it.
    sens: bool,
}

#[cfg(feature = "planner")]
impl QLoop {
    const UNKNOWN: i32 = i32::MIN;
    /// A statement's own core.
    const NONE: QLoop = QLoop {
        outer: 0,
        inner: 0,
        probe: false,
        sens: false,
    };

    /// The path solver's first row estimate.
    fn start(self) -> i32 {
        if self.outer == Self::UNKNOWN {
            0
        } else {
            self.outer.min(48)
        }
    }
}

/// Whether an expression of core `s`, or of a FROM subquery merged into
/// it, holds a subquery.
#[cfg(feature = "planner")]
fn core_has_sub(s: &SelectStmt) -> bool {
    let sub = |e: &Expr| {
        crate::rules::expr_any(e, &mut |x| {
            matches!(
                x,
                Expr::ScalarSubquery(_) | Expr::ExistsSubquery(_) | Expr::InSubquery(..)
            )
        })
    };
    s.items
        .iter()
        .any(|it| matches!(it, SelectItem::Expr(e, ..) if sub(e)))
        || s.filter.iter().chain(s.having.iter()).any(sub)
        || s.group_by.iter().any(sub)
        || s.order_by.iter().any(|(e, _)| sub(e))
        || s.from.iter().any(|f| {
            f.on.as_ref().is_some_and(sub)
                || (f.flat && f.derived.as_deref().is_some_and(core_has_sub))
        })
}

/// `SubPlan::comp_sub` for `stmt`.
#[cfg(feature = "sql")]
fn comp_sub(stmt: &SelectStmt) -> bool {
    stmt.compound
        .iter()
        .any(|(op, _)| *op != crate::sql::CompoundOp::UnionAll)
        && stmt
            .order_by
            .iter()
            .any(|(e, _)| matches!(e, Expr::Collate(..)))
}

/// Resolve a compound SELECT's ORDER BY terms (v0.9) to
/// output-column indices. The pin's rule
/// (`resolveCompoundOrderBy`): a term is an output ordinal, or
/// a name or an expression that some constituent core matches —
/// the head first, then each tail (see `CompKeys::hit`); anything
/// else fails prepare with
/// "ORDER BY term does not match any column in the result
/// set", mirrored here as `SchemaKind::UnknownColumn`.
#[cfg(feature = "sql")]
fn resolve_compound_order<E>(
    order_by: &[(Expr, crate::sql::SortOrder)],
    arena: &Arena,
    head: &CompKeys,
    tails: &[CompKeys],
    width: usize,
    enclosing: &[crate::query::ScopeGroup],
    stmt: &SelectStmt,
) -> Result<AVec<(usize, crate::sql::SortOrder)>, E> {
    // The merge key (an operator other than UNION ALL: every column)
    // and the ORDER BY's terms look their collations up (v0.17: an
    // unknown one fails there; `query::key_coll`).
    #[cfg(feature = "sql")]
    if stmt
        .compound
        .iter()
        .any(|(op, _)| *op != crate::sql::CompoundOp::UnionAll)
    {
        for i in 0..width {
            crate::query::key_coll::<E>(
                compound_col_coll(
                    core::iter::once(head).chain(tails.iter()).map(|k| &k.colls),
                    i,
                ),
                enclosing,
            )?;
        }
    }
    let mut out = AVec::new();
    for (e, desc) in order_by.iter() {
        // v0.16: `<term> COLLATE name` sorts the matched column
        // by that collation; any other term by the compound
        // column's own (the leftmost core's that has one).
        #[allow(unused_mut)]
        let (mut e, mut explicit) = (e, None);
        #[cfg(feature = "sql")]
        while let Expr::Collate(inner, c, _) = e {
            if explicit.is_none() {
                explicit = Some(*c);
            }
            e = inner;
        }
        let idx = match e {
            Expr::Literal(Literal::Integer(n)) if *n >= 1 && (*n as usize) <= width => {
                Some(*n as usize - 1)
            }
            Expr::Literal(Literal::Integer(_)) => None,
            _ => core::iter::once(head)
                .chain(tails.iter())
                .find_map(|k| k.hit::<E>(e, arena)),
        };
        match idx {
            Some(i) => {
                let mut o = *desc;
                o.coll = explicit.unwrap_or_else(|| {
                    compound_col_coll(
                        core::iter::once(head).chain(tails.iter()).map(|k| &k.colls),
                        i,
                    )
                });
                #[cfg(feature = "sql")]
                crate::query::key_coll::<E>(o.coll, enclosing)?;
                out.push((i, o));
            }
            None => {
                let fault =
                    TermFault(matches!(e, Expr::Literal(Literal::Integer(_))).then_some(width));
                #[cfg(feature = "error_text")]
                if let Some(at) = ordinal_text(arena, stmt, (false, out.len())) {
                    let n = crate::error::Nth(out.len() + 1);
                    return Err(says!(@at at; arena, UnknownColumn, "{n} ORDER BY term {fault}"));
                }
                return Err(says!(
                    arena,
                    UnknownColumn,
                    "{} ORDER BY term {fault}",
                    crate::error::Nth(out.len() + 1)
                ));
            }
        }
    }
    Ok(out)
}

/// What is wrong with a compound's ORDER BY term: a number past the
/// result's width (given), or an expression that is no result column.
#[cfg(feature = "sql")]
struct TermFault(Option<usize>);

#[cfg(feature = "sql")]
impl core::fmt::Display for TermFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(w) => write!(f, "out of range - should be between 1 and {w}"),
            None => f.write_str("does not match any column in the result set"),
        }
    }
}

/// A core's per-column collations (v0.16): each result item's
/// (`query::expr_coll`). A VALUES core follows the pin's
/// `sqlite3MultiValues`: several constant rows whose first row
/// has no affinity become a co-routine read through a FROM
/// subquery, whose columns are columns (the first row's
/// collation, else BINARY — so `VALUES ('X'), ('x') UNION
/// SELECT nocase_col` deduplicates by BINARY); otherwise the
/// rows are a UNION ALL chain of one-row cores, and the first
/// row with a collation lends it.
#[cfg(feature = "query")]
pub(crate) fn core_colls(
    items: &[RExpr],
    values: &[AVec<RExpr>],
) -> AVec<Option<crate::record::Coll>> {
    use crate::query::{expr_coll, is_constant, item_result_affinity};
    let mut out = AVec::new();
    let Some(first) = values.first() else {
        for e in items {
            out.push(expr_coll(e));
        }
        return out;
    };
    let coroutine = values.len() > 1
        && values.iter().all(|r| r.iter().all(is_constant))
        && first.iter().all(|e| item_result_affinity(e).is_none());
    for (i, e) in first.iter().enumerate() {
        out.push(if coroutine {
            Some(expr_coll(e).unwrap_or_default())
        } else {
            values
                .iter()
                .find_map(|r| r.as_slice().get(i).and_then(expr_coll))
        });
    }
    out
}

/// Fill the columns no earlier core gave a collation with the next
/// core's (`MergeSpec`; v0.17).
#[cfg(feature = "expr_index")]
fn seen_colls(
    seen: &mut AVec<Option<crate::record::Coll>>,
    items: &[RExpr],
    values: &[AVec<RExpr>],
) {
    for (i, c) in core_colls(items, values).into_iter().enumerate() {
        match seen.as_mut_slice().get_mut(i) {
            Some(s) if s.is_none() => *s = c,
            Some(_) => {}
            None => seen.push(c),
        }
    }
}

/// A compound result column's collation (v0.16, the pin's
/// `multiSelectCollSeq`): the leftmost core whose item `i` has
/// one decides; BINARY when none does.
#[cfg(feature = "sql")]
pub(crate) fn compound_col_coll<'x>(
    cores: impl Iterator<Item = &'x AVec<Option<crate::record::Coll>>>,
    i: usize,
) -> crate::record::Coll {
    for c in cores {
        if let Some(Some(x)) = c.as_slice().get(i) {
            return *x;
        }
    }
    crate::record::Coll::Binary
}

/// Row equality under per-column collations, NULLs equal
/// (v0.16; v0.9 compared raw): the pin applies NO affinity in
/// compound operations or DISTINCT (`SELECT 1 UNION SELECT
/// '1'` keeps both rows).
#[cfg(feature = "sql")]
fn compound_rows_equal(a: &[OwnedValue], b: &[OwnedValue], colls: &[crate::record::Coll]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).enumerate().all(|(i, (x, y))| {
            crate::query::values_equal_coll(x, y, colls.get(i).copied().unwrap_or_default())
        })
}

/// Compare two compound rows ascending by every column under
/// the merge key's collations (v0.16).
#[cfg(feature = "query")]
pub(crate) fn compound_key_cmp(
    a: &[OwnedValue],
    b: &[OwnedValue],
    colls: &[crate::record::Coll],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        let c = crate::record::compare_coll_in(
            &x.as_value(),
            &y.as_value(),
            colls.get(i).copied().unwrap_or_default(),
            enc,
        );
        if c != core::cmp::Ordering::Equal {
            return c;
        }
    }
    core::cmp::Ordering::Equal
}

/// One compound operator as the pin's merge (v0.16, its
/// `multiSelectOrderBy`, which 3.5x uses for every UNION /
/// INTERSECT / EXCEPT): both sides stably sorted by the merge
/// key `key`, then merged — on equal keys UNION and EXCEPT
/// advance the left side silently (so the RIGHT row survives a
/// UNION: `SELECT 1 UNION SELECT 1.0` is 1.0), INTERSECT emits
/// the left row, UNION ALL emits left before right. Every
/// emitted row of a non-ALL operator is dropped when it equals
/// the previous emitted row under `dup` (the operator's own
/// column collations, which can differ from a key pushed down
/// from an enclosing operator).
#[cfg(feature = "sql")]
fn merge_compound(
    op: crate::sql::CompoundOp,
    mut left: AVec<AVec<OwnedValue>>,
    mut right: AVec<AVec<OwnedValue>>,
    key: &[crate::record::Coll],
    dup: &[crate::record::Coll],
    enc: crate::record::TextEnc,
) -> AVec<AVec<OwnedValue>> {
    use crate::sql::CompoundOp::{Except, Intersect, Union, UnionAll};
    use core::cmp::Ordering::{Equal, Greater, Less};
    let mut by_key = |a: &AVec<OwnedValue>, b: &AVec<OwnedValue>| {
        compound_key_cmp(a.as_slice(), b.as_slice(), key, enc)
    };
    crate::arena::sort_by(left.as_mut_slice(), &mut by_key);
    crate::arena::sort_by(right.as_mut_slice(), &mut by_key);
    let (l, r) = (left.as_slice(), right.as_slice());
    let mut out: AVec<AVec<OwnedValue>> = AVec::new();
    let emit = |out: &mut AVec<AVec<OwnedValue>>, row: &AVec<OwnedValue>| {
        if op != UnionAll
            && out
                .as_slice()
                .last()
                .is_some_and(|p| compound_rows_equal(p.as_slice(), row.as_slice(), dup))
        {
            return;
        }
        out.push(row.clone());
    };
    let (mut i, mut j) = (0usize, 0usize);
    loop {
        match (l.get(i), r.get(j)) {
            (Some(a), Some(b)) => match compound_key_cmp(a.as_slice(), b.as_slice(), key, enc) {
                Less => {
                    if op != Intersect {
                        emit(&mut out, a);
                    }
                    i += 1;
                }
                Equal => {
                    if matches!(op, UnionAll | Intersect) {
                        emit(&mut out, a);
                    }
                    i += 1;
                }
                Greater => {
                    if matches!(op, Union | UnionAll) {
                        emit(&mut out, b);
                    }
                    j += 1;
                }
            },
            (Some(a), None) => {
                if op == Intersect {
                    break;
                }
                emit(&mut out, a);
                i += 1;
            }
            (None, Some(b)) => {
                if matches!(op, Intersect | Except) {
                    break;
                }
                emit(&mut out, b);
                j += 1;
            }
            (None, None) => break,
        }
    }
    out
}

/// Evaluate a compound SELECT over its cores' rows (v0.16; the
/// pin's algorithm, which collations make observable). `cores`
/// holds each core's per-column collations (head first, see
/// `core_colls`); `order` is the compound ORDER BY with each
/// term's collation resolved.
///
/// Operators up to the last non-ALL one run as `merge_compound`
/// with one merge key: the column collations over the cores up to
/// that point (the key the pin pushes down). Trailing UNION ALLs
/// past it append in order; the final stable sort by `order` below
/// is the pin's merge by the ORDER BY (and its sort afterwards for
/// an ORDER BY naming a collation other than its column's).
#[cfg(feature = "sql")]
pub(crate) fn run_compound(
    head: AVec<AVec<OwnedValue>>,
    tails: &[(crate::sql::CompoundOp, AVec<AVec<OwnedValue>>)],
    cores: &[AVec<Option<crate::record::Coll>>],
    order: &[(usize, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
) -> AVec<AVec<OwnedValue>> {
    use crate::sql::CompoundOp::UnionAll;
    let width = cores.first().map_or(0, |c| c.len());
    let prefix = |k: usize| -> AVec<crate::record::Coll> {
        let mut v = AVec::new();
        for i in 0..width {
            v.push(compound_col_coll(cores.iter().take(k + 1), i));
        }
        v
    };
    // The last operator that merges (index into `tails`); the UNION
    // ALLs past it append. Under an ORDER BY the pin merges them too,
    // by its terms alone (`multiSelectOrderBy` appends no columns for
    // TK_ALL), so equal rows keep the left core's first, each core in
    // its own order: the final stable sort below (v0.17 fix: they were
    // merged by the full-row key, which ordered ties by their other
    // columns).
    let last = tails.iter().rposition(|(op, _)| *op != UnionAll);
    let key = last.map(|h| prefix(h + 1)).unwrap_or_default();
    let mut rows = head;
    for (k, (op, right)) in tails.iter().enumerate() {
        if last.is_some_and(|h| k <= h) {
            rows = merge_compound(
                *op,
                rows,
                right.clone(),
                key.as_slice(),
                prefix(k + 1).as_slice(),
                enc,
            );
        } else {
            for r in right.iter() {
                rows.push(r.clone());
            }
        }
    }
    crate::arena::sort_by(rows.as_mut_slice(), &mut |a, b| {
        compound_order_cmp(a, b, order, enc)
    });
    rows
}

/// The merge key a compound member is read for (v0.16,
/// `expr_index`; `Connection::merge_core`): `(result column, DESC,
/// NULLS FIRST, its COLLATE)` terms, then (when the flag says so) every other
/// column ascending; per column, the collation an earlier core gave
/// it (the merge key's, the pin's `multiSelectCollSeq`; v0.17 fix:
/// the member's own was used, so a BINARY index was read for a
/// NOCASE key and UNION kept another row of a NOCASE-equal group).
#[cfg(feature = "expr_index")]
type MergeSpec = (
    AVec<(usize, bool, bool, Option<crate::record::Coll>)>,
    bool,
    AVec<Option<crate::record::Coll>>,
);

/// The merge key core `k` (0: the head) of compound `stmt` is merged
/// by (see `run_compound`), as the pin's `multiSelectOrderBy` keys
/// its members: without an ORDER BY, every column of a core at or
/// left of the last operator other than UNION ALL; under an ORDER BY
/// of result-column numbers, those columns, then the others for the
/// same cores. `None`: not merged, or an ORDER
/// BY by name or expression (planned without a key).
#[cfg(feature = "expr_index")]
fn merge_member(stmt: &SelectStmt, k: usize) -> Option<MergeSpec> {
    use crate::sql::CompoundOp::UnionAll;
    // Whether core `k` is under an operator that compares every column.
    let rest = stmt
        .compound
        .iter()
        .rposition(|(op, _)| *op != UnionAll)
        .is_some_and(|l| k <= l + 1);
    // (A COLLATE sorts another compound than a UNION ALL afterwards.)
    if stmt.order_by.is_empty() || comp_sub(stmt) {
        // (The LIMIT-1 shortcut's UNIONs are UNION ALL ones already:
        // the parser's `union_limit_one`.)
        return rest.then(|| (AVec::new(), true, AVec::new()));
    }
    let mut terms = AVec::new();
    for (e, o) in stmt.order_by.iter() {
        let (e, coll) = match e {
            Expr::Collate(x, c, _) => (&**x, Some(*c)),
            e => (e, None),
        };
        match e {
            Expr::Literal(crate::sql::Literal::Integer(n)) if *n >= 1 => {
                terms.push((usize::try_from(*n - 1).ok()?, o.desc, o.nulls_first, coll));
            }
            _ => return None,
        }
    }
    Some((terms, rest, AVec::new()))
}

/// A row window `(skip, take)` from `limit_window` over
/// finished rows (v0.9 extraction of the subquery finisher's
/// tail; v0.16 takes the evaluated window).
#[cfg(feature = "sql")]
fn apply_window(
    rows: AVec<AVec<OwnedValue>>,
    (skip, take): (usize, usize),
) -> AVec<AVec<OwnedValue>> {
    let mut out: AVec<AVec<OwnedValue>> = AVec::new();
    for r in rows.iter().skip(skip).take(take) {
        out.push(r.clone());
    }
    out
}

/// Compare two compound result rows under the compound ORDER
/// BY (v0.9; NULLS FIRST / LAST since v0.16).
#[cfg(feature = "sql")]
fn compound_order_cmp(
    a: &AVec<OwnedValue>,
    b: &AVec<OwnedValue>,
    order: &[(usize, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    for (idx, o) in order.iter() {
        if let (Some(x), Some(y)) = (a.as_slice().get(*idx), b.as_slice().get(*idx)) {
            let c = crate::query::order_cmp(x, y, *o, enc);
            if c != core::cmp::Ordering::Equal {
                return c;
            }
        }
    }
    core::cmp::Ordering::Equal
}

/// The HAVING conjuncts the pin moves into WHERE (v0.16,
/// ungated; its `havingToWhere`, run only for a GROUP BY query):
/// AND terms that pass `sqlite3ExprIsConstantOrGroupBy`
/// (`const_or_group`) and are not the literal 0 / FALSE
/// (`ExprAlwaysFalse`). A group failing one never forms there, so
/// none of its aggregates is finalized — `sum()` cannot raise
/// "integer overflow" for it. hipp evaluates them first, against
/// the group's representative row, and skips the group. Review
/// fix: any term without aggregates or subqueries used to move,
/// so `HAVING random() = 5`, `HAVING 0`, a bare column, a NOCASE
/// group column and a query without GROUP BY skipped errors the
/// pin raises.
#[cfg(feature = "query")]
pub(crate) fn having_early<'x>(h: &'x RExpr, group_by: &[RExpr], out: &mut AVec<&'x RExpr>) {
    if group_by.is_empty() || always_false(h) {
        return;
    }
    match h {
        RExpr::Binary(crate::sql::BinOp::And, a, b) => {
            having_early(a, group_by, out);
            having_early(b, group_by, out);
        }
        e if const_or_group(e, group_by) => out.push(e),
        _ => {}
    }
}

/// The pin's `ExprAlwaysFalse` after its parser's AND folding
/// (v0.16): the literal 0 (or FALSE), or an AND with such an
/// operand and no function call on either side, which
/// `sqlite3ExprAnd` turns into the literal 0 — so `HAVING k = 1
/// AND 0` moves nothing while `HAVING abs(k) = 1 AND 0` moves
/// `abs(k) = 1`. hipp's parser folds FALSE, `-0` and `+0` into
/// the literal 0, where the pin folds no AND over FALSE and
/// keeps a (movable) unary operator (STATUS.md gap).
#[cfg(feature = "query")]
fn always_false(e: &RExpr) -> bool {
    match e {
        RExpr::Literal(OwnedValue::Integer(0)) => true,
        RExpr::Binary(crate::sql::BinOp::And, a, b) => {
            (always_false(a) || always_false(b)) && !has_call(a) && !has_call(b)
        }
        _ => false,
    }
}

/// Whether `e` holds a function call outside its subqueries
/// (v0.16): the pin's `EP_HasFunc`, which LIKE / GLOB carry too.
#[cfg(feature = "query")]
fn has_call(e: &RExpr) -> bool {
    match e {
        RExpr::Scalar(..) | RExpr::Agg { .. } | RExpr::Like(..) | RExpr::Win(..) => true,
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_) => false,
        RExpr::InSub(x, ..)
        | RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _)
        | RExpr::Collate(x, ..) => has_call(x),
        RExpr::Binary(_, a, b) => has_call(a) || has_call(b),
        RExpr::InList(x, l, ..) => has_call(x) || l.iter().any(has_call),
        RExpr::Between(x, a, b, _) => has_call(x) || has_call(a) || has_call(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_some_and(has_call)
                || whens.iter().any(|(w, t)| has_call(w) || has_call(t))
                || otherwise.as_deref().is_some_and(has_call)
        }
    }
}

/// The pin's `sqlite3ExprIsConstantOrGroupBy` (v0.16): every
/// part of `e` is a literal, an operator or deterministic
/// function over such parts, or a GROUP BY term with BINARY
/// collation (`group_match`). Columns elsewhere, subqueries,
/// aggregates and the non-constant functions (`random()`,
/// `changes()`, ...) fail.
#[cfg(feature = "query")]
fn const_or_group(e: &RExpr, group_by: &[RExpr]) -> bool {
    if group_by.iter().any(|g| {
        group_match(e, g)
            && crate::query::expr_coll(g).unwrap_or_default() == crate::record::Coll::Binary
    }) {
        return true;
    }
    let f = |x: &RExpr| const_or_group(x, group_by);
    match e {
        RExpr::Literal(_) | RExpr::AffLiteral(..) => true,
        RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_)
        | RExpr::SubScalar(_)
        | RExpr::SubExists(_)
        | RExpr::InSub(..)
        | RExpr::Agg { .. }
        | RExpr::Win(..) => false,
        RExpr::Neg(x)
        | RExpr::Pos(x)
        | RExpr::Not(x)
        | RExpr::IsNull(x, _)
        | RExpr::Cast(x, _)
        | RExpr::Collate(x, ..) => f(x),
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) && f(b),
        RExpr::InList(x, l, ..) => f(x) && l.iter().all(f),
        RExpr::Between(x, a, b, _) => f(x) && f(a) && f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_none_or(f)
                && whens.iter().all(|(w, t)| f(w) && f(t))
                && otherwise.as_deref().is_none_or(f)
        }
        RExpr::Scalar(g, args) => {
            // sqlite_version() and the pin's other slow-changing
            // functions (v0.17: sqlite_source_id(), the
            // compile-option ones) are constant there.
            #[cfg(feature = "sql")]
            let varies = g.nondeterministic() && !g.slow_change();
            #[cfg(not(feature = "sql"))]
            let varies = {
                let _ = g;
                false
            };
            !varies && args.iter().all(f)
        }
    }
}

/// `sqlite3ExprCompare(a, b) < 2` (v0.16): the same expression,
/// or one that differs only by a COLLATE on top of either side.
#[cfg(feature = "query")]
fn group_match(a: &RExpr, b: &RExpr) -> bool {
    if crate::query::same_expr(a, b) {
        return true;
    }
    match (a, b) {
        (RExpr::Collate(..), RExpr::Collate(..)) => false,
        (RExpr::Collate(x, ..), _) => group_match(x, b),
        (_, RExpr::Collate(y, ..)) => group_match(a, y),
        _ => false,
    }
}

/// The aggregates a group finalizes before its HAVING decides
/// (v0.16, ungated): every aggregate of the result list and the
/// ORDER BY. The pin computes them all before testing HAVING, so
/// one that errors (`sum()` overflow, the percentile checks) fails
/// the statement even for a group HAVING drops.
#[cfg(feature = "query")]
pub(crate) fn group_aggs<'x>(
    items: &'x [RExpr],
    order_by: &'x [(RExpr, crate::sql::SortOrder)],
) -> AVec<&'x RExpr> {
    let mut aggs = AVec::new();
    for it in items.iter() {
        crate::query::collect_outer_aggs(it, &mut aggs);
    }
    for (e, _) in order_by.iter() {
        crate::query::collect_outer_aggs(e, &mut aggs);
    }
    aggs
}

/// Whether a group computes its aggregates before its result terms
/// even without HAVING (v0.17 review fix, ungated): a term holds one
/// that evaluation may skip (`query::agg_skippable`). The pin steps
/// every aggregate for every row, so `SELECT sum(<overflow>) AND (0
/// OR 0)` fails there; hipp computed only what the term read, and
/// answered 0.
#[cfg(feature = "query")]
pub(crate) fn lazy_aggs(items: &[RExpr], order_by: &[(RExpr, crate::sql::SortOrder)]) -> bool {
    items
        .iter()
        .chain(order_by.iter().map(|(e, _)| e))
        .any(crate::query::agg_skippable)
}

/// Whether a grouped query's ORDER BY is its GROUP BY (the pin's
/// `orderByGrp`, v0.17 review fix): each term the GROUP BY term in
/// its position, compared as `sqlite3ExprListCompare` does
/// (COLLATE included), with the default NULLs placement (the pin's
/// BIGNULL flag makes the lists differ). Either direction: the
/// pin copies the ORDER BY's into the GROUP BY.
#[cfg(feature = "query")]
pub(crate) fn ob_grp(group_by: &[RExpr], order_by: &[(RExpr, crate::sql::SortOrder)]) -> bool {
    !order_by.is_empty()
        && order_by.len() == group_by.len()
        && order_by
            .iter()
            .zip(group_by.iter())
            .all(|((o, so), g)| so.nulls_first != so.desc && crate::query::same_expr(o, g))
}

/// Whether a grouped query emits its groups in its ORDER BY order
/// (v0.17 review fix, ungated): no ORDER BY, or the GROUP BY's
/// (`ob_grp`) when the groups are sorted (in the ORDER BY's
/// directions) or come from an index walked in that order
/// (`IdxAccess::sorted`, the pin's `sqlite3WhereIsSorted`). The pin
/// then skips its ORDER BY sorter.
#[cfg(feature = "vm")]
pub(crate) fn groups_sorted(
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
) -> bool {
    groups_sorted_at(group_by, order_by, sources, usize::MAX)
}

/// `groups_sorted` for a query whose lone source's columns start at
/// slot `base` (`usize::MAX`: unknown): groups a FROM subquery's
/// order brings together come in its order (`groups_adjacent`), which
/// delivers the ORDER BY only in its own directions (v0.17).
#[cfg(feature = "query")]
pub(crate) fn groups_sorted_at(
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
    base: usize,
) -> bool {
    #[cfg(feature = "sql")]
    if base != usize::MAX
        && !order_by.is_empty()
        && let [s] = sources
        && let Some(d) = s.derived.as_deref()
        && sub_delivers(d, &[base], &[], group_by)
    {
        return ob_grp(group_by, order_by) && sub_delivers(d, &[base], order_by, &[]);
    }
    #[cfg(not(feature = "sql"))]
    let _ = base;
    #[cfg(feature = "expr_index")]
    let delivered = group_access(sources).is_none_or(|a| a.sorted >= order_by.len());
    #[cfg(not(feature = "expr_index"))]
    let delivered = {
        let _ = sources;
        true
    };
    order_by.is_empty() || (ob_grp(group_by, order_by) && delivered)
}

/// How many groups a grouped query needs before it can stop
/// (v0.16, ungated): with a LIMIT, the groups emitted in ORDER BY
/// order (`groups_sorted`; v0.17 review fix: an ORDER BY in another
/// NULLs placement, or one an index walk does not deliver, sorts
/// the groups again, so capping them kept the wrong ones), the pin
/// emits groups as it finalizes them and stops at OFFSET + LIMIT —
/// later groups are never finalized, so their aggregates cannot
/// error (a DISTINCT one's distinct groups: the projections drop
/// duplicates as they come under a cap; v0.17 review fix). None:
/// every group is needed.
#[cfg(feature = "query")]
fn group_cap(
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
    (skip, take): (usize, usize),
    base: usize,
) -> Option<usize> {
    if group_by.is_empty() || take == usize::MAX {
        return None;
    }
    groups_sorted_at(group_by, order_by, sources, base).then(|| skip.saturating_add(take))
}

/// How many of a core's first result rows its OFFSET skips before
/// their columns are computed, and the row count past which none is
/// computed, from its row window `(skip, skip + take)` (v0.17,
/// ungated): the pin's
/// `selectInnerLoop` codes the OFFSET ahead of the result columns
/// when no sorter and no DISTINCT handle the rows — no ORDER BY, or
/// one the loop or the grouping delivers — so `SELECT
/// abs(-9223372036854775808) LIMIT 1 OFFSET 1` is no row there. The
/// projections leave those rows as empty placeholders (aggregates
/// still stepped), which the row window then drops; a window query
/// stops at the second bound (the other paths' LIMIT caps already
/// do; a DISTINCT one counts distinct rows, all computed). `(0,
/// usize::MAX, top)` when a sorter sees every row, `top` the rows
/// the pin's top-N sorter holds (`TopN`; `usize::MAX`: none).
#[cfg(feature = "query")]
#[inline(never)]
fn pre_skip(
    items: &[RExpr],
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
    (distinct, has_agg): (bool, bool),
    band: (usize, usize),
    (skip, end): (usize, usize),
) -> (usize, usize, usize) {
    #[cfg(feature = "window")]
    let wins = !crate::window::calls(items, order_by).is_empty();
    #[cfg(not(feature = "window"))]
    let wins = {
        let _ = items;
        false
    };
    // An aggregate without GROUP BY is one row: its ORDER BY and
    // DISTINCT are no-ops the pin drops (v0.17 review fix: `SELECT
    // DISTINCT abs(-9223372036854775808)+count(*) FROM t LIMIT 1
    // OFFSET 1` is no row). A window query keeps them.
    let one = has_agg && group_by.is_empty() && !wins;
    let delivered = order_by.is_empty()
        || one
        || (!wins
            && if group_by.is_empty() {
                matches!(sources, [s] if order_delivered(s, band, order_by))
            } else {
                groups_sorted_at(group_by, order_by, sources, band.0)
            });
    if !delivered {
        // The pin's top-N sorter defers a row's columns under a LIMIT
        // without DISTINCT, unless the loop delivers part of the ORDER
        // BY (`nOBSat`: `pushOntoSorter` then loads every row first).
        // (There the scan stops at the first row of a prefix group
        // past OFFSET + LIMIT rows: `TopN::part`. Not for a DISTINCT
        // whose ORDER BY repeats its result columns, which the pin
        // makes a GROUP BY, its sorter taking every row: `ob_grp`, a
        // NULLS placement off the default stopping it, as on the pin.)
        #[cfg(feature = "expr_index")]
        let part = sources
            .first()
            .and_then(|s| s.access.as_deref())
            .map_or(0, |a| a.sorted)
            .min(
                usize::from(group_by.is_empty() && !wins && !(distinct && ob_grp(items, order_by)))
                    * 255,
            );
        #[cfg(not(feature = "expr_index"))]
        let part = 0;
        let top = if part == 0 && !distinct {
            end
        } else if part > 0 && end < 1 << PART_SHIFT {
            part << PART_SHIFT | end
        } else {
            usize::MAX
        };
        (0, usize::MAX, top)
    } else if distinct && !one {
        (0, end, usize::MAX)
    } else {
        (skip, end, usize::MAX)
    }
}

/// The pin's top-N sorter (v0.17, ungated; select.c `pushOntoSorter`
/// with `pDeferredRowLoad`): under an ORDER BY its loop does not
/// deliver, with a LIMIT and no DISTINCT, the sorter holds at most
/// OFFSET + LIMIT rows, and a row's result columns are computed only
/// after its ORDER BY key, once the key is known to enter: when the
/// sorter is full and its largest key is not larger (`OP_IdxLE`), the
/// row is skipped and its columns never computed (`SELECT CASE WHEN
/// a = 1 THEN abs(-9223372036854775808) ELSE a END FROM t ORDER BY b
/// LIMIT 1` answers when that row's `b` sorts past the first). Ties
/// keep arrival order, so an equal key never enters. The held rows
/// are indexes into the produced rows, a max-heap by (key, arrival);
/// a row that leaves stays produced, past the window. `lim`
/// `usize::MAX`: no such sorter.
///
/// Under an ORDER BY the loop delivers in part (`nOBSat`), every row
/// is computed as it comes, and `pushOntoSorter` flushes the sorter
/// at each new prefix group, ending the loop (`OP_IfNot iLimit`) once
/// OFFSET + LIMIT rows went out (v0.17 review fix): `part` delivered
/// terms, `end` that count, `done` set at the first row past it
/// (which sorts past the window), and no later row is computed.
/// Under DISTINCT (`dist`: the rows it kept; v0.17) the rows counted are
/// the distinct ones, as the pin's distinct table drops a repeat
/// before `pushOntoSorter` sees it: `last` is the last row counted,
/// `n` how many.
#[cfg(feature = "query")]
struct TopN {
    lim: usize,
    heap: AVec<usize>,
    part: usize,
    end: usize,
    done: bool,
    dist: Option<RowSet>,
    last: usize,
    n: usize,
}

/// Where `pre_skip`'s top-N bound carries the delivered prefix's
/// length (`TopN::part`, at most 255 terms).
#[cfg(feature = "query")]
const PART_SHIFT: u32 = usize::BITS - 8;

#[cfg(feature = "query")]
impl TopN {
    /// The sorter for `pre_skip`'s third bound.
    fn new(top: usize) -> Self {
        let part = if top == usize::MAX {
            0
        } else {
            top >> PART_SHIFT
        };
        TopN {
            lim: if part == 0 { top } else { usize::MAX },
            heap: AVec::new(),
            part,
            end: top & ((1 << PART_SHIFT) - 1),
            done: false,
            dist: None,
            last: usize::MAX,
            n: 0,
        }
    }

    /// A DISTINCT query's sorter (`dist`): a repeat never reaches it,
    /// and over a partly delivered ORDER BY it counts distinct rows.
    fn distinct(mut self, on: bool, items: &[RExpr]) -> Self {
        if on {
            self.dist = Some(RowSet::new(items));
        }
        self
    }

    /// Whether a row with ORDER BY key `keys` is skipped before its
    /// columns are computed.
    fn skip(
        &self,
        out: &[Produced],
        keys: &[OwnedValue],
        order: &[(RExpr, crate::sql::SortOrder)],
        enc: crate::record::TextEnc,
    ) -> bool {
        self.heap.len() >= self.lim
            && self
                .heap
                .as_slice()
                .first()
                .and_then(|&m| out.get(m))
                .is_some_and(|m| keys_cmp(m.keys.as_slice(), keys, order, enc).is_le())
    }

    /// The last row of `out` enters the sorter (one that `skip`
    /// passed); a full sorter's largest row leaves.
    #[inline(never)]
    fn push(
        &mut self,
        out: &[Produced],
        order: &[(RExpr, crate::sql::SortOrder)],
        enc: crate::record::TextEnc,
    ) {
        if self.part > 0 {
            let i = out.len().saturating_sub(1);
            let pre = order.get(..self.part).unwrap_or(order);
            let key = |k: usize| out.get(k).and_then(|p| p.keys.as_slice().get(..pre.len()));
            if self.n >= self.end
                && let (Some(a), Some(b)) = (key(self.last), key(i))
                && keys_cmp(a, b, pre, enc).is_ne()
            {
                self.done = true;
            }
            self.n += 1;
            self.last = i;
        }
        if self.lim == usize::MAX {
            return;
        }
        let gt = |a: usize, b: usize| match (out.get(a), out.get(b)) {
            (Some(x), Some(y)) => keys_cmp(x.keys.as_slice(), y.keys.as_slice(), order, enc)
                .then(a.cmp(&b))
                .is_gt(),
            _ => false,
        };
        let i = out.len().saturating_sub(1);
        let h = self.heap.as_mut_slice();
        if h.len() < self.lim {
            self.heap.push(i);
            let h = self.heap.as_mut_slice();
            let mut at = h.len().saturating_sub(1);
            while at > 0 {
                let p = (at - 1) / 2;
                match (h.get(at), h.get(p)) {
                    (Some(&c), Some(&q)) if gt(c, q) => h.swap(at, p),
                    _ => break,
                }
                at = p;
            }
            return;
        }
        let Some(root) = h.first_mut() else { return };
        *root = i;
        let mut at = 0usize;
        loop {
            let mut m = at;
            for c in [2 * at + 1, 2 * at + 2] {
                if let (Some(&x), Some(&y)) = (h.get(c), h.get(m))
                    && gt(x, y)
                {
                    m = c;
                }
            }
            if m == at {
                break;
            }
            h.swap(at, m);
            at = m;
        }
    }
}

/// Two ORDER BY keys compared under `order`'s directions, NULLS
/// placements and collations.
#[cfg(feature = "query")]
#[inline(never)]
fn keys_cmp(
    a: &[OwnedValue],
    b: &[OwnedValue],
    order: &[(RExpr, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
) -> core::cmp::Ordering {
    crate::query::order_keys_cmp(a, b, order.iter().map(|(_, o)| *o), enc)
}

/// Result column `j`'s value when an ORDER BY term is that column
/// (`order_cols`; the last such term, as the pin's `iOrderByCol`):
/// the key computed first, never the column again (v0.17).
#[cfg(feature = "query")]
fn key_col(cols: &[Option<usize>], keys: &[OwnedValue], j: usize) -> Option<OwnedValue> {
    cols.iter()
        .rposition(|c| *c == Some(j))
        .and_then(|k| keys.get(k))
        .cloned()
}

/// Whether lone source `sp` (its columns from slot `base`, its rowid
/// source `src`) delivers ORDER BY `order` whole (v0.17, ungated; a
/// COLLATE on its terms aside): its index or rowid loop says so
/// (`IdxAccess::sorted`, after the pin's `isOrderDistinct` rule), or
/// it is a table read in rowid order and the ORDER BY starts with
/// the rowid, every later term reading the table or constant (the
/// pin's rows are distinct past the rowid, `orderDistinctMask`).
#[cfg(feature = "query")]
#[inline(never)]
fn order_delivered(
    sp: &SourcePlan,
    (base, src): (usize, usize),
    order: &[(RExpr, crate::sql::SortOrder)],
) -> bool {
    #[cfg(feature = "expr_index")]
    if let Some(a) = sp.access.as_deref() {
        return !a.lateral && a.sorted >= order.len();
    }
    let band = crate::query::RefRange {
        w: (base, base.saturating_add(sp.ncols)),
        s: (src, src.saturating_add(1)),
    };
    let rowid = match order.first().map(|(e, _)| skip_coll(e)) {
        Some(RExpr::Rowid(x)) => *x == src,
        Some(RExpr::Column(slot, ..)) => sp
            .rowid_alias
            .is_some_and(|a| base.checked_add(a) == Some(*slot)),
        _ => false,
    };
    #[cfg(feature = "sql")]
    let plain = !sp.temp;
    #[cfg(not(feature = "sql"))]
    let plain = true;
    plain
        && sp.derived.is_none()
        && sp.root != 0
        && rowid
        && order.first().is_some_and(|(_, o)| !o.desc)
        && order
            .iter()
            .skip(1)
            .all(|(e, _)| crate::query::expr_refs_range(e, &band) || crate::query::factorable(e))
}

/// `e` without its COLLATE operators.
#[cfg(feature = "query")]
fn skip_coll(e: &RExpr) -> &RExpr {
    match e {
        RExpr::Collate(x, ..) => skip_coll(x),
        _ => e,
    }
}

/// Whether the rows of FROM subquery `d` (a lone co-routine or
/// materialization at `offsets[0]`) come in its reader's ORDER BY
/// `order` (v0.17 fix, ungated; the pin's `SQLITE_OrderBySubq`,
/// `wherePathMatchSubqueryOB` in where.c): the subquery's own ORDER
/// BY — written, or the merge key a compound other than UNION ALL
/// sorts by (`multiSelectOrderBy`: its terms, then every other
/// column ascending) — matches each term by result column number
/// alone, in the same direction and NULLS placement; the reader's
/// term must be a bare column (no COLLATE), and its collation is
/// never compared, so the rows keep the subquery's order (`WITH q(x)
/// AS (SELECT 2.5 UNION SELECT c FROM t) SELECT x FROM q ORDER BY 1`
/// over a NOCASE `c` is in the merge's NOCASE order on the pin). A
/// co-routine is never read backwards.
#[cfg(feature = "sql")]
#[inline(never)]
fn sub_delivers(
    d: &crate::query::SubPlan,
    offsets: &[usize],
    order: &[(RExpr, crate::sql::SortOrder)],
    group: &[RExpr],
) -> bool {
    let n = order.len().max(group.len());
    n > 0 && sub_match(d, offsets, order, group) == n
}

/// The order a FROM subquery's rows come in, as its result columns
/// (v0.17, `sql`; the pin's `pSubq->pSelect->pOrderBy` with each
/// term's `iOrderByCol`, `None` for a term that is no result column):
/// its written ORDER BY, or the merge key a compound sorts by
/// (`multiSelectOrderBy`: its terms, then, when its last operator is
/// not UNION ALL, every other column ascending: `A UNION B UNION ALL
/// C` appends C's rows to a sorted `A UNION B`). Empty for none.
#[cfg(feature = "sql")]
pub(crate) fn sub_spec(d: &crate::query::SubPlan) -> AVec<(Option<usize>, crate::sql::SortOrder)> {
    use crate::query::same_expr;
    let mut spec: AVec<(Option<usize>, crate::sql::SortOrder)> = AVec::new();
    if d.rec.is_some() || !d.values.is_empty() {
        return spec;
    }
    // A window core whose ORDER BY starts its outer window's sort
    // has none on the pin: `sqlite3WindowRewrite` drops it, the
    // window's subquery sorting (v0.17 review fix).
    #[cfg(feature = "window")]
    if crate::window::class_keys(d.items.as_slice(), &[], Some(0)).is_some_and(|k| {
        d.order_by.len() <= k.len()
            && d.order_by.iter().zip(k.iter()).all(|((e, o), (x, ko))| {
                same_expr(e, x) && o.desc == ko.desc && o.nulls_first == ko.nulls_first
            })
    }) {
        return spec;
    }
    if d.compound.is_empty() {
        for (e, o) in d.order_by.iter() {
            // (An ordinal or alias under COLLATE is its column:
            // `SubPlan::ob_refs`.)
            let c = d.items.iter().position(|it| same_expr(it, e)).or_else(|| {
                let RExpr::Collate(x, ..) = e else {
                    return None;
                };
                let x = skip_coll(x);
                (0..d.items.len()).find(|j| {
                    d.ob_refs.as_slice().contains(j)
                        && d.items
                            .as_slice()
                            .get(*j)
                            .is_some_and(|it| same_expr(it, x))
                })
            });
            spec.push((c, *o));
        }
    } else {
        for (c, o) in d.comp_order.iter() {
            spec.push((Some(*c), *o));
        }
        if d.compound
            .as_slice()
            .last()
            .is_some_and(|(op, _)| *op != crate::sql::CompoundOp::UnionAll)
        {
            for j in 0..d.width() {
                if !d.comp_order.iter().any(|(c, _)| *c == j) {
                    spec.push((
                        Some(j),
                        crate::sql::SortOrder {
                            desc: false,
                            nulls_first: true,
                            coll: Default::default(),
                        },
                    ));
                }
            }
        }
    }
    #[cfg(feature = "planner")]
    if d.backwards {
        for (_, o) in spec.as_mut_slice() {
            o.desc = !o.desc;
            o.nulls_first = !o.nulls_first;
        }
    }
    spec
}

/// How many leading terms of `order` (else `group`) the subquery's
/// order delivers (`sub_delivers`).
#[cfg(feature = "sql")]
fn sub_match(
    d: &crate::query::SubPlan,
    offsets: &[usize],
    order: &[(RExpr, crate::sql::SortOrder)],
    group: &[RExpr],
) -> usize {
    if order.is_empty() && group.is_empty() {
        return 0;
    }
    let spec = sub_spec(d);
    let base = offsets.first().copied().unwrap_or(0);
    let n = order.len().max(group.len());
    // (How many leading terms match: `sub_sat` asks.)
    spec
        .iter()
        .take(n)
        .enumerate()
        .take_while(|(i, (c, so))| {
            // (A GROUP BY's terms match in any direction and NULLS
            // placement: the pin's `WHERE_GROUPBY`.)
            let (e, o) = match order.get(*i) {
                Some((e, o)) => (e, Some(o)),
                None => match group.get(*i) {
                    Some(e) => (e, None),
                    None => return false,
                },
            };
            matches!(e, RExpr::Column(slot, ..) if c.is_some_and(|c| base.checked_add(c) == Some(*slot)))
                && o.is_none_or(|o| {
                    o.desc == so.desc && (o.nulls_first == o.desc) == (so.nulls_first == so.desc)
                })
        })
        .count()
}

/// How many leading ORDER BY terms a lone FROM subquery delivers
/// (v0.17, `sql`; the pin's `wherePathSatisfiesOrderBy` over its
/// co-routine): a term the WHERE clause fixes (`where_fixed`), then
/// the subquery's own order from its first term (`sub_match`), then
/// fixed terms again.
#[cfg(feature = "sql")]
fn sub_sat(
    d: &crate::query::SubPlan,
    offsets: &[usize],
    order: &[(RExpr, crate::sql::SortOrder)],
    filter: Option<&RExpr>,
    band: &crate::query::RefRange,
) -> usize {
    let base = offsets.first().copied().unwrap_or(0);
    let aff = |slot: usize| {
        let c = slot.checked_sub(base)?;
        let a = d.result_affs.as_slice().get(c).copied().flatten();
        crate::rules::compound_affinity(a, d, d.compound.as_slice(), c)
    };
    let fixed = |k: usize| {
        order
            .get(k)
            .is_some_and(|(e, _)| where_fixed(filter, e, band, &aff))
    };
    let mut k = (0..order.len()).take_while(|i| fixed(*i)).count();
    k += sub_match(d, offsets, order.get(k..).unwrap_or(&[]), &[]);
    while k < order.len() && fixed(k) {
        k += 1;
    }
    k
}

/// Whether the WHERE clause `filter` holds ORDER BY term `e`, a
/// column of the lone source in `band`, to one value (the pin's
/// `wherePathSatisfiesOrderBy` first pass, v0.17): an AND term `col
/// IS NULL`, or `col = x`, `col IS x` or `col IN (x)` whose `x` reads
/// no column of the source (an outer query's or a subquery's value is
/// fixed), compared under the term's collation and without converting
/// the column (`aff`: its affinity by slot, `holds_unconverted`).
#[cfg(feature = "sql")]
fn where_fixed(
    filter: Option<&RExpr>,
    e: &RExpr,
    band: &crate::query::RefRange,
    aff: &dyn Fn(usize) -> Option<crate::record::Affinity>,
) -> bool {
    let col = skip_coll(e);
    let (RExpr::Column(slot, ..), Some(f)) = (col, filter) else {
        return false;
    };
    if !crate::query::expr_refs_range(col, band) {
        return false;
    }
    let coll = crate::query::expr_coll(e).unwrap_or_default();
    let aff = aff(*slot);
    let free = |x: &RExpr| {
        !crate::query::expr_refs_range(x, band) && crate::query::holds_unconverted(aff, x)
    };
    let same = |x: &RExpr| crate::query::same_expr(x, col);
    let mut terms = AVec::new();
    crate::query::and_terms(f, &mut terms);
    terms.iter().any(|t| {
        let (l, r) = match t {
            RExpr::IsNull(x, false) => return same(x),
            RExpr::Binary(BinOp::Eq | BinOp::Is, l, r) => (&**l, &**r),
            RExpr::InList(x, l, false, _) if l.len() == 1 => match l.as_slice().first() {
                Some(r) => (&**x, r),
                None => return false,
            },
            _ => return false,
        };
        ((same(l) && free(r)) || (same(r) && free(l))) && crate::query::binary_coll(l, r) == coll
    })
}

/// The result columns that ORDER BY terms of `stmt` written as an
/// ordinal or an alias under COLLATE name (v0.17, `SubPlan::ob_refs`;
/// the pin's `resolveOrderGroupBy`, which looks through the COLLATE
/// with `sqlite3ExprSkipCollateAndLikely`).
#[cfg(feature = "sql")]
fn written_refs(
    stmt: &SelectStmt,
    arena: &Arena,
    names: &[AVec<u8>],
    named: &[bool],
) -> AVec<usize> {
    let mut out = AVec::new();
    for (e, _) in stmt.order_by.iter() {
        let Expr::Collate(x, ..) = e else { continue };
        let mut x: &Expr = x;
        while let Expr::Collate(y, ..) = x {
            x = y;
        }
        let j = match x {
            Expr::Literal(Literal::Integer(n)) => usize::try_from(*n)
                .ok()
                .and_then(|k| k.checked_sub(1))
                .filter(|k| *k < names.len()),
            Expr::Column {
                table: None, name, ..
            } => {
                let nb = handle_bytes(arena, *name);
                (0..names.len()).find(|k| {
                    named.get(*k) == Some(&true)
                        && names.get(*k).is_some_and(|a| eq_ci(a.as_slice(), nb))
                })
            }
            _ => None,
        };
        if let Some(j) = j {
            out.push(j);
        }
    }
    out
}

/// A compound core's row bounds after `seen` rows of the cores before
/// it (v0.17): `(cap, pre)` — in a UNION ALL chain (`chain`: no
/// other operator, no ORDER BY) a plain core stops at the rows the
/// LIMIT still takes (a core past them, `Some(0)`, never runs: the
/// pin's loop ends there), and the OFFSET skips rows before their
/// columns are computed (`pre_skip`).
#[cfg(feature = "sql")]
#[inline(never)]
fn arm_bounds(
    items: &[RExpr],
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
    (distinct, has_agg, chain): (bool, bool, bool),
    (skip, take): (usize, usize),
    (band, seen): ((usize, usize), usize),
) -> (Option<usize>, (usize, usize, usize)) {
    if !chain {
        return (None, (0, usize::MAX, usize::MAX));
    }
    let lim = skip.saturating_add(take);
    // (A DISTINCT core counts its distinct rows: the projections drop
    // duplicates as they come under a cap.)
    let cap = (take != usize::MAX && !has_agg && group_by.is_empty() && order_by.is_empty())
        .then(|| lim.saturating_sub(seen));
    let cap = if take != usize::MAX && seen >= lim {
        Some(0)
    } else {
        cap
    };
    let pre = pre_skip(
        items,
        group_by,
        order_by,
        sources,
        (distinct, has_agg),
        band,
        (skip.saturating_sub(seen), lim.saturating_sub(seen)),
    );
    (cap, pre)
}

/// The compound ORDER BY `comp` as an ORDER BY of the core `k` whose
/// result columns are `items` (v0.17, ungated; `None`: no top-N sorter
/// for it): the pin's merge (`multiSelectOrderBy`) codes each core as
/// a co-routine sorted by the compound's ORDER BY, and under a LIMIT
/// gives a core whose operators to its right (`ops[k - 1..]`, every
/// one for the first core) are all UNION ALL that LIMIT plus the
/// OFFSET (`regLimitA` / `regLimitB`), so its sorter is a top-N one
/// (`TopN`): `SELECT b, CASE WHEN a = 1 THEN abs(-9223372036854775808)
/// ELSE a END FROM t UNION ALL SELECT 9, 9 ORDER BY 1 LIMIT 1` answers
/// when that row's `b` sorts past the first. Not a DISTINCT (`plain`
/// false), VALUES or window core.
#[cfg(feature = "sql")]
fn arm_keys(
    items: &[RExpr],
    plain: bool,
    comp: &[(usize, crate::sql::SortOrder)],
    ops: &[crate::sql::CompoundOp],
    (k, lim): (usize, usize),
) -> Option<AVec<(RExpr, crate::sql::SortOrder)>> {
    #[cfg(feature = "window")]
    let wins = !crate::window::calls(items, &[]).is_empty();
    #[cfg(not(feature = "window"))]
    let wins = false;
    if comp.is_empty()
        || lim == usize::MAX
        || !plain
        || items.is_empty()
        || wins
        || !ops
            .iter()
            .skip(k.saturating_sub(1))
            .all(|op| *op == crate::sql::CompoundOp::UnionAll)
    {
        return None;
    }
    let mut keys = AVec::new();
    for (j, o) in comp.iter() {
        keys.push((items.get(*j)?.clone(), *o));
    }
    Some(keys)
}

/// `Statement::dest`: registers the pin preallocates.
#[cfg(feature = "sql")]
const DEST_MEM: u8 = 1;
/// `Statement::dest`: an EXISTS.
#[cfg(feature = "sql")]
const DEST_EXISTS: u8 = 2;
/// `Statement::dest`: an index loop's IN probes (`in_index_pick`),
/// read by the IN operator's node only.
#[cfg(feature = "planner")]
const DEST_PROBE: u8 = 3;

/// A row whose columns the OFFSET skips (`pre_skip`).
#[cfg(feature = "query")]
fn skipped_row() -> Produced {
    Produced {
        out: AVec::new(),
        keys: AVec::new(),
        rowid: None,
    }
}

/// How many rows a query needs from its FROM clause when that
/// is one derived table it reads in order (v0.16 review fix):
/// with a LIMIT, no WHERE / grouping / aggregates (`reduced`)
/// and no ORDER BY / DISTINCT (`reordered`), the pin stops reading the
/// subquery after OFFSET + LIMIT rows. None: every row is
/// needed (an outer WHERE may be pushed into the subquery on the
/// pin, which hipp does not model; see STATUS.md).
/// Whether a reader's `need` bounds what derived plan `p`
/// computes (v0.16 review fix, `sql`): a recursive CTE stops its
/// queue there, and a plain core passes the bound on to a first
/// source that honours it (`streams_first`).
#[cfg(feature = "sql")]
fn need_bounds(p: &crate::query::SubPlan) -> bool {
    if p.rec.is_some() {
        return true;
    }
    p.compound.is_empty()
        && p.values.is_empty()
        && streams_first(
            p.sources.as_slice(),
            p.group_by.is_empty() && !p.has_agg && p.order_by.is_empty() && !p.distinct,
        )
}

/// Whether a query over `sources` (`plain`: no grouping,
/// aggregate, ORDER BY or DISTINCT) makes its first rows from a
/// prefix of its first source's: the first source is a derived
/// table that honours a row bound (`need_bounds`) and no RIGHT /
/// FULL join emits rows after the main loop. The pin runs such a
/// first source as a co-routine and stops it at the reader's
/// LIMIT, so an endless recursive CTE read through a WHERE or a
/// join answers (v0.16 review fix, `sql`).
#[cfg(feature = "sql")]
pub(crate) fn streams_first(sources: &[SourcePlan], plain: bool) -> bool {
    plain
        && !sources.iter().any(|s| {
            matches!(
                s.kind,
                crate::sql::JoinKind::Right | crate::sql::JoinKind::Full
            )
        })
        && sources
            .first()
            .and_then(|s| s.derived.as_deref())
            .is_some_and(|d| d.mat == 0 && need_bounds(d))
}

#[cfg(feature = "sql")]
fn derived_need(
    sources: &[SourcePlan],
    reduced: bool,
    reordered: bool,
    (skip, take): (usize, usize),
) -> Option<usize> {
    let [only] = sources else {
        return None;
    };
    (only.derived.is_some() && !reduced && !reordered && take != usize::MAX)
        .then(|| skip.saturating_add(take))
}

/// The result column ORDER BY term `e` (resolved: `r`) names, if
/// any (v0.16 review fix, `window`; the pin's `iOrderByCol`): an
/// ordinal, a bare alias (under COLLATE too), or a window call the
/// same as a result column's (the last such column).
#[cfg(feature = "window")]
fn order_ref(
    e: &Expr,
    r: &RExpr,
    arena: &Arena,
    items: &[RExpr],
    aliases: &[Option<AVec<u8>>],
) -> Option<usize> {
    let (mut e, mut r) = (e, r);
    while let (Expr::Collate(x, ..), RExpr::Collate(y, ..)) = (e, r) {
        e = x;
        r = y;
    }
    match e {
        Expr::Literal(Literal::Integer(n)) => usize::try_from(*n)
            .ok()
            .and_then(|k| k.checked_sub(1))
            .filter(|k| *k < items.len()),
        Expr::Column {
            table: None, name, ..
        } => {
            let nb = handle_bytes(arena, *name);
            aliases
                .iter()
                .position(|a| a.as_ref().is_some_and(|x| eq_ci(x.as_slice(), nb)))
        }
        _ => items.iter().rposition(|it| crate::window::same_call(r, it)),
    }
}

/// The result column each ORDER BY term is (the pin's
/// `iOrderByCol`): the term, under any COLLATE, the same expression
/// as a result column (`same_expr`; an alias or ordinal resolves to
/// a copy of the column's) — the last such column.
#[cfg(feature = "query")]
pub(crate) fn order_cols(
    order: &[(RExpr, crate::sql::SortOrder)],
    items: &[RExpr],
) -> AVec<Option<usize>> {
    let mut out = AVec::new();
    for (e, _) in order.iter() {
        let mut e = e;
        while let RExpr::Collate(x, ..) = e {
            e = x;
        }
        out.push(items.iter().rposition(|it| crate::query::same_expr(e, it)));
    }
    out
}

/// The direction each GROUP BY term's groups come out in
/// (v0.16): when the ORDER BY has exactly as many terms as the
/// GROUP BY, the pin's group sorter takes each ORDER BY term's
/// ASC / DESC for the GROUP BY term in the same position
/// (`sqlite3Select`'s orderByGrp set-up), whatever the terms
/// are — so ties under the ORDER BY keep that group order
/// (`GROUP BY a ORDER BY b DESC` lists equal-`b` groups by `a`
/// descending). Otherwise every group term is ascending.
///
/// A core with window calls (v0.16 review fix, `window`) ignores
/// its ORDER BY here: the pin's `sqlite3WindowRewrite` moves the
/// grouping into a subquery ordered by the innermost window's sort
/// keys (`window::inner_sort_desc`), so those directions apply —
/// when there are as many keys as GROUP BY terms — whatever the
/// outer ORDER BY says.
#[cfg(feature = "query")]
pub(crate) fn group_desc(
    group_by: &[RExpr],
    items: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
) -> AVec<bool> {
    let mut out = AVec::new();
    #[cfg(feature = "window")]
    if let Some(d) = crate::window::inner_sort_desc(items, order_by) {
        for i in 0..group_by.len() {
            out.push(d.len() == group_by.len() && d.as_slice().get(i).copied().unwrap_or(false));
        }
        return out;
    }
    #[cfg(not(feature = "window"))]
    let _ = items;
    for i in 0..group_by.len() {
        out.push(group_by.len() == order_by.len() && order_by.get(i).is_some_and(|(_, o)| o.desc));
    }
    out
}

/// Sort GROUP BY groups into key order: each term under its
/// collation, descending where `gdesc` says (v0.17 size pass: the
/// one comparator every grouping path shares).
#[cfg(feature = "query")]
pub(crate) fn sort_groups(
    groups: &mut [(AVec<OwnedValue>, AVec<RowData>)],
    gcolls: &[crate::record::Coll],
    gdesc: &[bool],
    enc: crate::record::TextEnc,
) {
    crate::arena::sort_by(groups, &mut |a, b| {
        for (((av, bv), c), d) in
            a.0.iter()
                .zip(b.0.iter())
                .zip(gcolls.iter())
                .zip(gdesc.iter())
        {
            let o = crate::record::compare_coll_in(&av.as_value(), &bv.as_value(), *c, enc);
            let o = if *d { o.reverse() } else { o };
            if o != core::cmp::Ordering::Equal {
                return o;
            }
        }
        core::cmp::Ordering::Equal
    });
}

/// The access path of a query whose rows arrive in its GROUP BY
/// order (v0.16, `expr_index`): its one source's index delivers it
/// (or, `planner`, a join's first loop does: v0.17 review fix), and
/// the pin then emits the groups as they arrive, skipping its group
/// sorter.
#[cfg(feature = "expr_index")]
pub(crate) fn group_access(sources: &[SourcePlan]) -> Option<&crate::xplan::IdxAccess> {
    #[cfg(not(feature = "planner"))]
    let [s] = sources else { return None };
    #[cfg(feature = "planner")]
    let s = sources.first()?;
    s.access.as_deref().filter(|a| a.groups)
}

/// Whether a grouped query's rows arrive with each group's rows
/// together, so a group ends where the next row's key differs (v0.17,
/// ungated): an index walk (`groups_arrive_ordered`), or a lone FROM
/// subquery whose own order delivers the GROUP BY (the pin's
/// `wherePathMatchSubqueryOB` under `WHERE_GROUPBY`, direction
/// ignored; `sub_delivers`) — its groups come in the subquery's
/// order, and a row equal to an earlier group's key under the GROUP
/// BY's collation but not next to it starts a group of its own, as
/// on the pin. `base`: the slot the source's columns start at.
#[cfg(feature = "sql")]
fn groups_adjacent(sources: &[SourcePlan], group_by: &[RExpr], base: usize) -> bool {
    if let [s] = sources
        && let Some(d) = s.derived.as_deref()
        && sub_delivers(d, &[base], &[], group_by)
    {
        return true;
    }
    groups_arrive_ordered(sources)
}

/// Whether the pin's loops over `sources` deliver the GROUP BY without
/// a sorter (v0.17, `json`), as far as the plan says: `groups_adjacent`,
/// a natural order EXPLAIN QUERY PLAN knows of, or (without the join
/// planner) the first table's rowid with columns of that table after
/// it.
#[cfg(feature = "json")]
fn groups_delivered(
    sources: &[SourcePlan],
    group_by: &[RExpr],
    cur: &crate::query::ScopeGroup,
) -> bool {
    let base = cur.offsets.as_slice().first().copied().unwrap_or(0);
    if groups_adjacent(sources, group_by, base) {
        return true;
    }
    let Some(s) = sources.first() else {
        return true;
    };
    #[cfg(feature = "planner")]
    let known = sources.len() == 1 || s.eqp.joined;
    #[cfg(not(feature = "planner"))]
    let known = sources.len() == 1;
    #[cfg(feature = "explain")]
    if known && s.eqp.natural >= group_by.len() {
        return true;
    }
    let rowid = |e: &RExpr| match skip_coll(e) {
        RExpr::Rowid(r) => *r == cur.first_src,
        _ => false,
    };
    let rest = crate::query::RefRange {
        w: (base + s.ncols, cur.end().0),
        s: (cur.first_src + 1, cur.first_src + sources.len()),
    };
    !known
        && s.derived.is_none()
        && group_by.first().is_some_and(rowid)
        && !group_by
            .iter()
            .any(|e| crate::query::expr_refs_range(e, &rest))
}

/// Whether a query's rows arrive in its GROUP BY order
/// (`group_access`).
#[cfg(feature = "query")]
pub(crate) fn groups_arrive_ordered(sources: &[SourcePlan]) -> bool {
    #[cfg(feature = "expr_index")]
    return group_access(sources).is_some();
    #[cfg(not(feature = "expr_index"))]
    {
        let _ = sources;
        false
    }
}

/// DISTINCT over produced rows (v0.4): first occurrences
/// kept, values compared NULL-safely under each result
/// column's collation (v0.16).
#[cfg(feature = "query")]
fn dedup_produced(produced: AVec<Produced>, items: &[RExpr]) -> AVec<Produced> {
    let mut seen = RowSet::new(items);
    let mut kept: AVec<Produced> = AVec::new();
    for p in produced {
        if !seen.repeats(kept.as_slice(), p.out.as_slice()) {
            kept.push(p);
        }
    }
    kept
}

/// The rows a DISTINCT kept, found by value (Bolt: comparing a row
/// with each kept one made DISTINCT O(rows x distinct rows)): their
/// indexes sorted by the rows' columns under `colls`, in chunks so
/// that an insertion moves few of them.
#[cfg(feature = "query")]
struct RowSet {
    colls: AVec<crate::record::Coll>,
    /// None is empty.
    chunks: AVec<AVec<usize>>,
    /// How many of the kept rows were counted.
    n: usize,
    /// The chunk and the place in it of the last row that was new.
    at: (usize, usize),
}

#[cfg(feature = "query")]
impl RowSet {
    const CHUNK: usize = 256;

    fn new(items: &[RExpr]) -> Self {
        RowSet {
            colls: crate::query::exprs_colls(items),
            chunks: AVec::new(),
            n: 0,
            at: (0, 0),
        }
    }

    /// Whether `vals` repeats a row of `kept`. If it does not, the
    /// caller may push it: `kept` may only grow by the row asked about
    /// last.
    #[inline(never)]
    fn repeats(&mut self, kept: &[Produced], vals: &[OwnedValue]) -> bool {
        if kept.len() > self.n {
            self.add(kept.len() - 1);
            self.n = kept.len();
        }
        // The last chunk whose first row is not greater, then the
        // place in it.
        let (mut c, mut lo) = (0, 0);
        for inner in [false, true] {
            let chunks = self.chunks.as_slice();
            let chunk = chunks.get(c).map_or(&[][..], |c| c.as_slice());
            let mut hi = if inner { chunk.len() } else { chunks.len() };
            lo = 0;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let i = if inner {
                    chunk.get(mid)
                } else {
                    chunks.get(mid).and_then(|c| c.as_slice().first())
                };
                let row = i.and_then(|&i| kept.get(i));
                let row = row.map_or(&[][..], |k| k.out.as_slice());
                // (Only equality matters, so the text encoding does not.)
                let enc = crate::record::TextEnc::Utf8;
                let o = compound_key_cmp(row, vals, self.colls.as_slice(), enc);
                match row.len().cmp(&vals.len()).then(o) {
                    core::cmp::Ordering::Less => lo = mid + 1,
                    core::cmp::Ordering::Greater => hi = mid,
                    core::cmp::Ordering::Equal => return true,
                }
            }
            if !inner {
                c = lo.saturating_sub(1);
            }
        }
        self.at = (c, lo);
        false
    }

    /// Kept row `row` goes where `repeats` did not find it.
    fn add(&mut self, row: usize) {
        let (c, i) = self.at;
        let Some(chunk) = self.chunks.as_mut_slice().get_mut(c) else {
            self.chunks.push(AVec::filled(row, 1));
            return;
        };
        chunk.insert_at(i, row);
        if chunk.len() > Self::CHUNK {
            let mut high = AVec::new();
            high.extend_from_slice(chunk.as_slice().get(Self::CHUNK / 2..).unwrap_or(&[]));
            chunk.truncate(Self::CHUNK / 2);
            self.chunks.insert_at(c + 1, high);
        }
    }
}

/// The nested-loop join's per-execution state (`join_step`): the
/// RIGHT / FULL match flags and (v0.17, `planner`) each automatic
/// index's Bloom filter, built at its first probe.
#[cfg(feature = "sql")]
struct JoinState {
    matched: AVec<AVec<bool>>,
    /// Per RIGHT / FULL source with an access path: the keys of its
    /// matched rows (`row_key`), as neither loop over it need read the
    /// whole table in one order (v0.17, `planner`).
    #[cfg(feature = "planner")]
    keys: AVec<Option<alloc::collections::BTreeSet<alloc::vec::Vec<u8>>>>,
    #[cfg(feature = "planner")]
    bloom: AVec<Option<AVec<u8>>>,
}

/// Per-source "matched" flags for a join's RIGHT / FULL
/// sources (v0.16): one flag per materialised row of each such
/// source, empty for every other source.
#[cfg(feature = "query")]
fn right_match_flags(
    sources: &[SourcePlan],
    src_rows: &[AVec<(AVec<OwnedValue>, Option<i64>)>],
) -> AVec<AVec<bool>> {
    let mut m = AVec::new();
    for (sp, rows) in sources.iter().zip(src_rows.iter()) {
        let mut f = AVec::new();
        if sp.kind.pads_left() {
            for _ in rows.iter() {
                f.push(false);
            }
        }
        m.push(f);
    }
    m
}

/// Whether RIGHT / FULL source `sp` tells its matched rows by key
/// (`JoinState::keys`): either loop over it has an access path.
#[cfg(feature = "planner")]
fn keyed_match(sp: &SourcePlan) -> bool {
    sp.kind.pads_left() && (sp.access.is_some() || sp.unmatched.is_some())
}

/// What tells a table's row from its others (v0.17, `planner`): its
/// rowid, else (a WITHOUT ROWID table's, read whole) its values.
#[cfg(feature = "planner")]
fn row_key(vals: &AVec<OwnedValue>, rowid: Option<i64>) -> alloc::vec::Vec<u8> {
    match rowid {
        Some(r) => r.to_le_bytes().to_vec(),
        None => {
            let mut key = AVec::new();
            let vals: AVec<Value<'_>> = vals.iter().map(OwnedValue::as_value).collect();
            crate::record::encode_record(vals.as_slice(), &mut key);
            key.as_slice().to_vec()
        }
    }
}

/// Record that row `ri` of source `idx` was matched (v0.16; a
/// no-op for sources that keep no flags).
#[cfg(feature = "query")]
fn mark_matched(matched: &mut AVec<AVec<bool>>, idx: usize, ri: usize) {
    if let Some(f) = matched
        .as_mut_slice()
        .get_mut(idx)
        .and_then(|m| m.as_mut_slice().get_mut(ri))
    {
        *f = true;
    }
}

/// Whether row `ri` of source `idx` was matched (v0.16).
#[cfg(feature = "query")]
fn row_matched(matched: &AVec<AVec<bool>>, idx: usize, ri: usize) -> bool {
    matched
        .as_slice()
        .get(idx)
        .and_then(|m| m.as_slice().get(ri))
        .copied()
        .unwrap_or(true)
}

/// Append a NULL row (all columns, no rowid) for each of
/// `sources` to `acc` (v0.16).
#[cfg(feature = "query")]
fn pad_sources(acc: &mut RowData, sources: &[SourcePlan]) {
    for sp in sources.iter() {
        for _ in 0..sp.ncols {
            acc.vals.push(OwnedValue::Null);
        }
        acc.rowids.push(None);
    }
}

/// The accumulator for an unmatched row of RIGHT / FULL source
/// `i` (v0.16): the outer row, NULLs for every source before
/// `i`, then the row itself.
#[cfg(feature = "query")]
fn left_padded(
    outer: &RowData,
    sources: &[SourcePlan],
    i: usize,
    vals: &AVec<OwnedValue>,
    rowid: Option<i64>,
) -> RowData {
    let mut acc = outer.clone();
    pad_sources(&mut acc, sources.get(..i).unwrap_or(&[]));
    for v in vals.iter() {
        acc.vals.push(v.clone());
    }
    acc.rowids.push(rowid);
    acc
}

/// Append the values of plain table source `sp`'s row `rowid`
/// (record `payload`) to `out`: the rowid alias, defaults for the
/// fields a short record lacks, read-side REAL forcing (§5.5) and
/// (v0.16) its generated columns computed.
#[cfg(feature = "query")]
fn decode_source_row<E>(
    sp: &SourcePlan,
    payload: &[u8],
    rowid: i64,
    out: &mut AVec<OwnedValue>,
) -> Result<(), E> {
    if let Some(g) = &sp.gcols {
        // v0.16: a table with generated columns — decode around
        // the VIRTUAL ones, compute them, then read the row as any
        // other.
        let mut rec = crate::rules::decode_rec::<E>(
            payload,
            sp.ncols,
            sp.defaults.as_slice(),
            Some(g.virt.as_slice()),
        )?;
        g.fill::<E>(rec.as_mut_slice(), rowid, true)?;
        for v in crate::rules::eval_vals(sp.rowid_alias, sp.affs.as_slice(), rec, rowid) {
            out.push(v);
        }
        return Ok(());
    }
    // Each field goes straight to `out` (no borrowed list first).
    let real = |i: usize, v: OwnedValue| match v {
        OwnedValue::Integer(x)
            if sp.affs.as_slice().get(i) == Some(&crate::record::Affinity::Real) =>
        {
            OwnedValue::Real(x as f64)
        }
        v => v,
    };
    let base = out.len();
    let r = crate::record::decode_record_each::<E>(payload, sp.ncols, &mut |d| {
        let i = out.len() - base;
        let v = if Some(i) == sp.rowid_alias {
            OwnedValue::Integer(rowid)
        } else {
            OwnedValue::from_value(d)
        };
        out.push(real(i, v));
    });
    if let Err(e) = r {
        // A corrupt record leaves `out` as it was.
        out.truncate(base);
        return Err(e);
    }
    while out.len() - base < sp.ncols {
        let i = out.len() - base;
        let v = if Some(i) == sp.rowid_alias {
            OwnedValue::Integer(rowid)
        } else {
            sp.defaults
                .as_slice()
                .get(i)
                .cloned()
                .unwrap_or(OwnedValue::Null)
        };
        out.push(real(i, v));
    }
    Ok(())
}

/// Whether any expression of a query plan contains a
/// current-scope subquery node (v0.6): such plans execute
/// through the substitution path instead of the synchronous
/// v0.4 executor.
#[cfg(feature = "sql")]
fn query_plan_has_sub(qp: &QueryPlan) -> bool {
    use crate::query::has_sub;
    // A lateral index lookup (v0.16, `expr_index`) runs in the
    // async join too.
    #[cfg(feature = "expr_index")]
    if qp
        .sources
        .iter()
        .any(|s| s.access.as_ref().is_some_and(|a| a.lateral))
    {
        return true;
    }
    qp.sources.iter().any(|s| s.derived.is_some())
        || qp
            .sources
            .iter()
            .any(|s| s.on.as_ref().is_some_and(has_sub))
        || qp.filter.as_ref().is_some_and(has_sub)
        || qp.items.iter().any(has_sub)
        || qp.group_by.iter().any(has_sub)
        || qp.having.as_ref().is_some_and(has_sub)
        || qp.order_by.iter().any(|(e, _)| has_sub(e))
}

/// One produced result row of a v0.4 query (output values, sort
/// keys, representative rowid for single-source queries).
#[cfg(feature = "query")]
#[derive(Debug, Clone)]
struct Produced {
    out: AVec<OwnedValue>,
    keys: AVec<OwnedValue>,
    rowid: Option<i64>,
}

/// The produced rows in ORDER BY order, inside the LIMIT / OFFSET
/// window, and (into `ids`) their rowids: the tail the materialising
/// executor and `exec_subplan_inner` share (sync).
#[cfg(feature = "query")]
#[inline(never)]
fn ordered_window(
    produced: &[Produced],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
    (skip, take): (usize, usize),
    mut ids: Option<&mut AVec<Option<i64>>>,
) -> AVec<AVec<OwnedValue>> {
    let perm = order_perm(produced, order_by, enc);
    let mut rows: AVec<AVec<OwnedValue>> = AVec::new();
    for p in perm
        .iter()
        .skip(skip)
        .take(take)
        .filter_map(|&i| produced.get(i))
    {
        rows.push(p.out.clone());
        if let Some(ids) = ids.as_deref_mut() {
            ids.push(p.rowid);
        }
    }
    rows
}

/// The ORDER BY permutation of `produced` (stable, under the terms'
/// directions and NULLS placement): its callers read the rows they
/// keep through it instead of moving every row (v0.17 size pass).
#[cfg(feature = "query")]
fn order_perm(
    produced: &[Produced],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
) -> AVec<usize> {
    crate::arena::sort_perm(
        produced.len(),
        &mut |a, b| match (produced.get(a), produced.get(b)) {
            (Some(x), Some(y)) => keys_cmp(x.keys.as_slice(), y.keys.as_slice(), order_by, enc),
            _ => core::cmp::Ordering::Equal,
        },
    )
}

/// The synchronous nested-loop join of a query plan's sources
/// (v0.4; RIGHT / FULL since v0.16): the main loop, then each
/// RIGHT / FULL source's unmatched rows NULL-padded on the left
/// and joined onward — the `join_sources` order, without
/// subquery execution.
#[cfg(all(feature = "query", not(feature = "sql")))]
fn join_all<E>(
    env: &crate::query::Env,
    qp: &QueryPlan,
    src_rows: &[AVec<(AVec<OwnedValue>, Option<i64>)>],
    out: &mut AVec<RowData>,
) -> Result<(), E> {
    // The WHERE clause's constant terms, once, first (v0.16 review
    // fix): false, and no row joins.
    if !crate::query::join_constants_hold::<E>(
        qp.filter.as_ref(),
        qp.sources.as_slice(),
        &Ctx::of(&RowData::empty()).with(env),
    )? {
        return Ok(());
    }
    let mut matched = right_match_flags(qp.sources.as_slice(), src_rows);
    join_rows::<E>(
        env,
        qp,
        src_rows,
        0,
        &mut RowData::empty(),
        &mut matched,
        out,
    )?;
    let empty = RowData::empty();
    for (i, (sp, rows)) in qp.sources.iter().zip(src_rows.iter()).enumerate() {
        if !sp.kind.pads_left() {
            continue;
        }
        for (ri, (vals, rowid)) in rows.iter().enumerate() {
            if row_matched(&matched, i, ri) {
                continue;
            }
            let mut acc = left_padded(&empty, qp.sources.as_slice(), i, vals, *rowid);
            join_rows::<E>(env, qp, src_rows, i + 1, &mut acc, &mut matched, out)?;
        }
    }
    Ok(())
}

/// Nested-loop join (v0.4): extend `acc` with source `idx`'s
/// rows, recurse; a LEFT / FULL source that matched nothing
/// extends once with NULLs, and RIGHT / FULL matches are
/// recorded in `matched` for `join_all`'s tail. The WHERE
/// filter applies to complete rows.
#[cfg(all(feature = "query", not(feature = "sql")))]
fn join_rows<E>(
    env: &crate::query::Env,
    qp: &QueryPlan,
    src_rows: &[AVec<(AVec<OwnedValue>, Option<i64>)>],
    idx: usize,
    acc: &mut RowData,
    matched: &mut AVec<AVec<bool>>,
    out: &mut AVec<RowData>,
) -> Result<(), E> {
    let (Some(sp), Some(rows)) = (qp.sources.as_slice().get(idx), src_rows.get(idx)) else {
        let keep = match &qp.filter {
            None => true,
            Some(f) => crate::query::cond::<E>(f, &Ctx::of(acc).with(env))?,
        };
        if keep {
            out.push(acc.clone());
        }
        return Ok(());
    };
    let base = acc.vals.len();
    let mut any = false;
    for (ri, (vals, rowid)) in rows.iter().enumerate() {
        for v in vals.iter() {
            acc.vals.push(v.clone());
        }
        acc.rowids.push(*rowid);
        let on_ok = match &sp.on {
            None => true,
            Some(on) => crate::query::cond::<E>(on, &Ctx::of(acc).with(env))?,
        };
        if on_ok {
            any = true;
            mark_matched(matched, idx, ri);
            join_rows::<E>(env, qp, src_rows, idx + 1, acc, matched, out)?;
        }
        while acc.vals.len() > base {
            acc.vals.pop();
        }
        acc.rowids.pop();
    }
    if sp.kind.pads_right() && !any {
        for _ in 0..sp.ncols {
            acc.vals.push(OwnedValue::Null);
        }
        acc.rowids.push(None);
        join_rows::<E>(env, qp, src_rows, idx + 1, acc, matched, out)?;
        while acc.vals.len() > base {
            acc.vals.pop();
        }
        acc.rowids.pop();
    }
    Ok(())
}

/// A row's result columns and ORDER BY key (`keyed_sync`).
#[cfg(all(feature = "query", not(feature = "sql")))]
type KeyedRow = (AVec<OwnedValue>, AVec<OwnedValue>);

/// `Statement::keyed` for `project_rows`: a row's ORDER BY key, then
/// unless the top-N sorter skips it its result columns; under
/// DISTINCT the columns first, a repeat computing no key.
#[cfg(all(feature = "query", not(feature = "sql")))]
fn keyed_sync<E>(
    qp: &QueryPlan,
    cols: &[Option<usize>],
    ctx: &Ctx<'_>,
    top: &mut TopN,
    out: &[Produced],
    enc: crate::record::TextEnc,
) -> Result<Option<KeyedRow>, E> {
    let order = qp.order_by.as_slice();
    let mut keys: AVec<OwnedValue> = AVec::new();
    let mut vals: AVec<OwnedValue> = AVec::new();
    for pass in 0..3u8 {
        match (pass, &mut top.dist) {
            (0, None) | (2, Some(_)) => {
                for (k, (e, _)) in order.iter().enumerate() {
                    let at = cols.get(k).copied().flatten();
                    keys.push(match at.and_then(|j| vals.as_slice().get(j)) {
                        Some(v) => v.clone(),
                        None => crate::query::eval::<E>(e, ctx)?,
                    });
                }
                if top.skip(out, keys.as_slice(), order, enc) {
                    return Ok(None);
                }
            }
            (1, d) => {
                for (j, it) in qp.items.iter().enumerate() {
                    vals.push(match key_col(cols, keys.as_slice(), j) {
                        Some(v) => v,
                        None => crate::query::eval::<E>(it, ctx)?,
                    });
                }
                if let Some(c) = d
                    && c.repeats(out, vals.as_slice())
                {
                    return Ok(None);
                }
            }
            _ => {}
        }
    }
    Ok(Some((vals, keys)))
}

/// Group (when the plan aggregates) and project joined rows.
#[cfg(all(feature = "query", not(feature = "sql")))]
fn project_rows<E>(
    env: &crate::query::Env,
    qp: &QueryPlan,
    rows: &[RowData],
    cap: Option<usize>,
    pre: (usize, usize, usize),
    enc: crate::record::TextEnc,
) -> Result<AVec<Produced>, E> {
    let mut out = AVec::new();
    let cols = order_cols(qp.order_by.as_slice(), qp.items.as_slice());
    // The OFFSET's rows and those the top-N sorter skips have no
    // column computed (`pre_skip`, `TopN`; v0.17, as the async
    // executor's `project_qp_async`).
    let order = qp.order_by.as_slice();
    let mut top = TopN::new(pre.2).distinct(qp.distinct, qp.items.as_slice());
    if !qp.has_agg {
        for r in rows {
            if top.done {
                break;
            }
            if out.len() < pre.0 {
                out.push(skipped_row());
                continue;
            }
            let ctx = Ctx::of(r).with(env);
            let Some((vals, keys)) =
                keyed_sync::<E>(qp, cols.as_slice(), &ctx, &mut top, out.as_slice(), enc)?
            else {
                continue;
            };
            let rowid = if qp.sources.len() == 1 {
                r.rowids.as_slice()[0]
            } else {
                None
            };
            out.push(Produced {
                out: vals,
                keys,
                rowid,
            });
            top.push(out.as_slice(), order, enc);
        }
        return Ok(out);
    }
    // Grouping.
    let total_width: usize = qp.sources.iter().map(|s| s.ncols).sum();
    let empty_rep = RowData {
        vals: {
            let mut v = AVec::new();
            for _ in 0..total_width {
                v.push(OwnedValue::Null);
            }
            v
        },
        rowids: {
            let mut v = AVec::new();
            for _ in qp.sources.iter() {
                v.push(None);
            }
            v
        },
        subs: crate::query::Subs::default(),
    };
    let mut groups: AVec<(AVec<OwnedValue>, AVec<RowData>)> = AVec::new();
    if qp.group_by.is_empty() {
        let mut all = AVec::new();
        for r in rows {
            all.push(r.clone());
        }
        groups.push((AVec::new(), all));
    } else {
        // v0.16: groups form and sort under each term's collation.
        let gcolls = crate::query::exprs_colls(qp.group_by.as_slice());
        let gdesc = group_desc(
            qp.group_by.as_slice(),
            qp.items.as_slice(),
            qp.order_by.as_slice(),
        );
        for r in rows {
            let ctx = Ctx::of(r).with(env);
            let mut key = AVec::new();
            for g in qp.group_by.iter() {
                key.push(crate::query::eval::<E>(g, &ctx)?);
            }
            let mut found = None;
            for (gi, (k, _)) in groups.iter().enumerate() {
                if k.len() == key.len()
                    && k.iter()
                        .zip(key.iter())
                        .zip(gcolls.iter())
                        .all(|((a, b), c)| crate::query::values_equal_coll(a, b, *c))
                {
                    found = Some(gi);
                    break;
                }
            }
            match found {
                Some(gi) => groups.as_mut_slice()[gi].1.push(r.clone()),
                None => {
                    let mut g = AVec::new();
                    g.push(r.clone());
                    groups.push((key, g));
                }
            }
        }
        // SQLite's GROUP BY emits groups in key order (its sorter).
        if !groups_arrive_ordered(qp.sources.as_slice()) {
            let enc = env.text_enc();
            sort_groups(
                groups.as_mut_slice(),
                gcolls.as_slice(),
                gdesc.as_slice(),
                enc,
            );
        }
    }
    let lazy = lazy_aggs(qp.items.as_slice(), qp.order_by.as_slice());
    for (_, grows) in groups.iter() {
        if cap.is_some_and(|c| out.len() >= c) {
            break;
        }
        let rep = pick_rep::<E>(env, qp, grows.as_slice(), &empty_rep)?;
        let ctx = Ctx::group(grows.as_slice(), &rep).with(env);
        if let Some(h) = &qp.having {
            let mut early = AVec::new();
            having_early(h, qp.group_by.as_slice(), &mut early);
            let mut pass = true;
            for c in early.iter() {
                pass &= crate::query::truthy(&crate::query::eval::<E>(c, &ctx)?) == Some(true);
            }
            if !pass {
                continue;
            }
        }
        // Every aggregate of the group, the HAVING's included,
        // finalizes before the HAVING runs (or before result terms
        // that may skip one: `lazy_aggs`).
        // (A group the OFFSET or the top-N sorter skips steps them too.)
        if qp.having.is_some() || lazy || out.len() < pre.0 || top.lim != usize::MAX {
            let mut aggs = group_aggs(qp.items.as_slice(), qp.order_by.as_slice());
            if let Some(h) = &qp.having {
                crate::query::collect_outer_aggs(h, &mut aggs);
            }
            for a in aggs.iter() {
                crate::query::eval::<E>(a, &ctx)?;
            }
        }
        if let Some(h) = &qp.having
            && !crate::query::cond::<E>(h, &ctx)?
        {
            continue;
        }
        if out.len() < pre.0 {
            out.push(skipped_row());
            continue;
        }
        let Some((vals, keys)) =
            keyed_sync::<E>(qp, cols.as_slice(), &ctx, &mut top, out.as_slice(), enc)?
        else {
            continue;
        };
        out.push(Produced {
            out: vals,
            keys,
            rowid: None,
        });
        top.push(out.as_slice(), order, enc);
    }
    Ok(out)
}

/// One input row of a core's windows (v0.16, `window`): the row
/// (`rep` None: index into the joined rows) or group (`rep` its
/// representative: index into the groups), and its window calls'
/// input values.
#[cfg(feature = "window")]
struct WinUnit {
    at: usize,
    rep: Option<RowData>,
    ins: AVec<AVec<OwnedValue>>,
}

/// The windows' results for `units` (v0.16, `window`): the units in
/// the window order, each call's value per unit, and the stripped
/// templates of the result columns and ORDER BY terms.
#[cfg(feature = "window")]
#[allow(clippy::type_complexity)]
fn win_results<E>(
    wins: &[&RExpr],
    units: &mut AVec<WinUnit>,
    items: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    enc: crate::record::TextEnc,
    calls: crate::query::Calls<'_>,
) -> Result<
    (
        AVec<usize>,
        AVec<AVec<OwnedValue>>,
        AVec<RExpr>,
        AVec<RExpr>,
    ),
    E,
> {
    let mut ins: AVec<AVec<AVec<OwnedValue>>> = AVec::with_capacity(units.len());
    for u in units.as_mut_slice() {
        ins.push(core::mem::take(&mut u.ins));
    }
    let (order, vals) = crate::window::compute(wins, ins.as_slice(), enc, calls)
        .map_err(|kind| Error::Schema { kind })?;
    let mut ti = AVec::new();
    for it in items {
        ti.push(crate::window::strip(it));
    }
    let mut to = AVec::new();
    for (e, _) in order_by {
        to.push(crate::window::strip(e));
    }
    Ok((order, vals, ti, to))
}

/// The min/max aggregate whose extremum row supplies a group's
/// bare columns (v0.16 rule, pin-probed): the LAST min() / max()
/// aggregate among the result items, ORDER BY terms and HAVING
/// (the pin's aggregate order — each one's `OP_CollSeq` resets
/// the shared "hit" flag, so only the last decides), whatever
/// other aggregates the query has. None: bare columns read the
/// group's first row. (v0.4 – v0.15 honoured only a lone
/// min/max aggregate.)
#[cfg(feature = "query")]
pub(crate) fn rep_minmax<'x>(
    items: &'x [RExpr],
    having: Option<&'x RExpr>,
    order_by: &'x [(RExpr, crate::sql::SortOrder)],
) -> Option<MinMaxRep<'x>> {
    use crate::query::{AggKind, collect_aggs};
    let mut aggs: AVec<&RExpr> = AVec::new();
    for it in items.iter() {
        collect_aggs(it, &mut aggs);
    }
    for (e, _) in order_by.iter() {
        collect_aggs(e, &mut aggs);
    }
    if let Some(h) = having {
        collect_aggs(h, &mut aggs);
    }
    // (v0.17 review fix: the pin's aggregate list holds each
    // aggregate once — `analyzeAggregate` reuses an equal earlier one,
    // whatever query level it was written at — so a repeat does not
    // move it later: `max(a), min(a), max(a)` decides by min().)
    let s = aggs.as_slice();
    s.iter().enumerate().rev().find_map(|(i, a)| {
        let p = crate::query::agg_parts(a)?;
        if !matches!(p.kind, AggKind::Min | AggKind::Max)
            || s.get(..i)?.iter().any(|b| same_agg(&p, b))
        {
            return None;
        }
        Some(MinMaxRep {
            kind: p.kind,
            arg: p.args.first()?,
            filter: p.filter,
            #[cfg(feature = "sql")]
            end: p.end,
        })
    })
}

/// Whether aggregate node `b` is the aggregate `p` in the pin's
/// `sqlite3ExprCompare` sense (`rep_minmax`): the same function,
/// flags, arguments, ORDER BY keys and FILTER.
#[cfg(feature = "query")]
fn same_agg(p: &crate::query::AggParts<'_>, b: &RExpr) -> bool {
    use crate::query::same_expr;
    let Some(q) = crate::query::agg_parts(b) else {
        return false;
    };
    let all = |x: &[RExpr], y: &[RExpr]| {
        x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| same_expr(l, r))
    };
    p.kind == q.kind
        && p.distinct == q.distinct
        && p.star == q.star
        && p.unique == q.unique
        && p.args.len() == q.args.len()
        && all(p.inputs(), q.inputs())
        && p.order == q.order
        && match (p.filter, q.filter) {
            (None, None) => true,
            (Some(x), Some(y)) => same_expr(x, y),
            _ => false,
        }
}

/// The min / max aggregate that decides a group's bare columns
/// (`rep_minmax`): its kind, its argument and (v0.16, `sql`) its
/// FILTER — a row the filter rejects is not stepped, so it never
/// loads the bare columns (none passing: the group's first row).
#[cfg(feature = "query")]
#[derive(Clone, Copy)]
pub(crate) struct MinMaxRep<'x> {
    pub(crate) kind: crate::query::AggKind,
    pub(crate) arg: &'x RExpr,
    pub(crate) filter: Option<&'x RExpr>,
    /// `RExpr::Agg::end`.
    #[cfg(feature = "sql")]
    pub(crate) end: (u32, u32),
}

#[cfg(feature = "sql")]
impl MinMaxRep<'_> {
    fn has_sub(&self) -> bool {
        crate::query::has_sub(self.arg) || self.filter.is_some_and(crate::query::has_sub)
    }
}

/// One row of the pin's min/max bare-column rule (v0.16):
/// whether the row's argument value `v` loads the bare columns.
/// A NULL loads them only while no value has been seen (so a
/// group of NULLs reads its LAST row); a value loads them when
/// it is the first or strictly beyond the best so far under the
/// argument's collation (ties keep the earlier row).
#[cfg(feature = "query")]
pub(crate) fn extremum_step(
    kind: crate::query::AggKind,
    coll: crate::record::Coll,
    best: &mut Option<OwnedValue>,
    v: OwnedValue,
    enc: crate::record::TextEnc,
) -> bool {
    if matches!(v, OwnedValue::Null) {
        return best.is_none();
    }
    let take = match best {
        None => true,
        Some(b) => {
            let o = crate::record::compare_coll_in(&v.as_value(), &b.as_value(), coll, enc);
            if kind == crate::query::AggKind::Min {
                o == core::cmp::Ordering::Less
            } else {
                o == core::cmp::Ordering::Greater
            }
        }
    };
    if take {
        *best = Some(v);
    }
    take
}

/// The representative row of a group (SQLite's bare-column
/// rule): the first row, or the extremum row of the min/max
/// aggregate `rep_minmax` picks (see `extremum_step`).
#[cfg(feature = "query")]
pub(crate) fn pick_rep_from<E>(
    env: &crate::query::Env,
    items: &[RExpr],
    having: Option<&RExpr>,
    order_by: &[(RExpr, crate::sql::SortOrder)],
    grows: &[RowData],
    empty_rep: &RowData,
) -> Result<RowData, E> {
    let Some(first) = grows.first() else {
        return Ok(empty_rep.clone());
    };
    let Some(m) = rep_minmax(items, having, order_by) else {
        return Ok(first.clone());
    };
    let coll = crate::query::expr_coll(m.arg).unwrap_or_default();
    let mut best: Option<OwnedValue> = None;
    let mut rep = first;
    for r in grows {
        let ctx = Ctx::of(r).with(env);
        if let Some(f) = m.filter
            && !crate::query::cond::<E>(f, &ctx)?
        {
            continue;
        }
        let v = crate::query::eval::<E>(m.arg, &ctx)?;
        if extremum_step(m.kind, coll, &mut best, v, env.text_enc()) {
            rep = r;
        }
    }
    Ok(rep.clone())
}

#[cfg(feature = "query")]
fn pick_rep<E>(
    env: &crate::query::Env,
    qp: &QueryPlan,
    grows: &[RowData],
    empty_rep: &RowData,
) -> Result<RowData, E> {
    pick_rep_from::<E>(
        env,
        qp.items.as_slice(),
        qp.having.as_ref(),
        qp.order_by.as_slice(),
        grows,
        empty_rep,
    )
}

/// The `pick_rep` rule for a subquery's group.
#[cfg(feature = "sql")]
fn pick_rep_sub<E>(
    env: &crate::query::Env,
    plan: &crate::query::SubPlan,
    grows: &[RowData],
    empty_rep: &RowData,
) -> Result<RowData, E> {
    pick_rep_from::<E>(
        env,
        plan.items.as_slice(),
        plan.having.as_ref(),
        plan.order_by.as_slice(),
        grows,
        empty_rep,
    )
}

/// A derived table's column `i` comparison affinity (v0.9; the
/// compound demotion since v0.16): the result item's, demoted
/// across a compound's cores (`rules::compound_affinity`), or none
/// (#89: BLOB, which never made a comparison with a TEXT column
/// TEXT).
#[cfg(feature = "sql")]
fn derived_col_affinity(
    plan: &crate::query::SubPlan,
    i: usize,
    aff: Option<crate::record::Affinity>,
) -> crate::record::Affinity {
    crate::rules::compound_affinity(aff, plan, plan.compound.as_slice(), i)
        .unwrap_or(crate::record::Affinity::None)
}
