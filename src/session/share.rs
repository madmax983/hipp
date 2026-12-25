//! Statements over a file other connections use too (`locking`, ADR
//! 0010): each one opens the read (or write) transactions it needs
//! before it runs and gives them up when it ends, as SQLite's
//! `OP_Transaction` and `sqlite3VdbeHalt` do. The protocol itself is
//! the pager's (`pager::share`).

use super::{Connection, Phase, Plan, Statement, Step, maint, pragma};
use crate::arena::Arena;
use crate::error::{Error, Result, SchemaKind, Scope};
use crate::lock::ReadUse;
use crate::pager::CommitStage;
use crate::pager::share::{Access, Busy, boxed};
use crate::sql::Ast;
use crate::sql::lexer::Tok;
use crate::storage::Storage;
use alloc::rc::Rc;

impl<S: Storage> Connection<S> {
    /// Wait up to `ms` milliseconds for a lock another connection
    /// holds, before a statement fails with [`Error::DatabaseBusy`]
    /// (the pin's `sqlite3_busy_timeout`; 0, the default, fails at
    /// once). The same as `PRAGMA busy_timeout = ms`. The wait is
    /// `Storage::busy_wait`; [`FileStorage`](crate::FileStorage) sleeps.
    pub fn set_busy_timeout(&mut self, ms: u32) {
        self.prag.busy_timeout = i32::try_from(ms).unwrap_or(i32::MAX);
        self.set_busy(Busy {
            timeout: ms,
            handler: None,
        });
    }

    /// Ask `f` whether to try again for a lock another connection
    /// holds (the pin's `sqlite3_busy_handler`): it gets the number of
    /// tries so far, from 0, and does its own waiting. Replaces the
    /// busy timeout, and is replaced by it.
    pub fn set_busy_handler(&mut self, f: impl Fn(u32) -> bool + 'static) {
        self.prag.busy_timeout = 0;
        self.set_busy(Busy {
            timeout: 0,
            handler: Some(Rc::new(f)),
        });
    }

    /// Whether the connection has a read (or write) transaction open on
    /// its main database's file, which other connections may share:
    /// `sqlite3_txn_state` above `SQLITE_TXN_NONE`. `false` for storage
    /// without locks.
    pub fn in_read_transaction(&self) -> bool {
        self.pager.shared() && self.pager.reading()
    }

    fn set_busy(&mut self, b: Busy) {
        for a in self.attached.as_mut_slice().iter_mut() {
            a.conn.prag.busy_timeout = self.prag.busy_timeout;
            a.conn.pager.share.busy = b.clone();
        }
        self.pager.share.busy = b;
    }

    /// Any of the connection's files is shared.
    pub(super) fn any_shared(&self) -> bool {
        self.pager.shared() || self.attached.iter().any(|a| a.conn.pager.shared())
    }

    /// The schema is still to be read and `sql` does without it: BEGIN
    /// and its kin, and the pragmas the pin prepares without the schema
    /// (its `PragFlg_NeedSchema`). Programs set `busy_timeout` first,
    /// so that a locked file is waited for.
    pub(super) fn needs_no_look(&self, sql: &[u8]) -> bool {
        if self.pager.loaded() && self.catalog_fresh() {
            return false;
        }
        let arena = Arena::new(Scope::Statement, 0, 1 << 20);
        let Ok(toks) = crate::sql::parser::tokens::<S::Error>(sql, &arena) else {
            return false;
        };
        let toks = toks.as_slice();
        let word = |i: usize| match toks.get(i).map(|t| &t.tok) {
            Some(&Tok::Ident(h, _)) => super::handle_bytes(&arena, h),
            _ => &[],
        };
        let is = |w: &[u8]| word(0).eq_ignore_ascii_case(w);
        if is(b"begin") || is(b"commit") || is(b"end") || is(b"rollback") || is(b"savepoint") {
            return true;
        }
        let name = if matches!(toks.get(2).map(|t| &t.tok), Some(Tok::Dot)) {
            word(3)
        } else {
            word(1)
        };
        is(b"pragma")
            && matches!(pragma::lookup::<S::Error>(name), Ok(Some(p)) if p.needs_no_schema())
    }

    /// Bring the catalogs up to date before a `prepare`, which does
    /// not count as reading: the locks go again at once. A database
    /// that is locked is prepared for as last seen; one never seen is
    /// waited for.
    pub(super) async fn look(&mut self) -> Result<(), S::Error> {
        if self.is_temp {
            return Ok(());
        }
        self.look_one().await?;
        for a in self.attached.as_mut_slice().iter_mut() {
            a.conn.look_one().await?;
        }
        Ok(())
    }

    async fn look_one(&mut self) -> Result<(), S::Error> {
        if !self.pager.shared() || self.pager.in_txn() || self.pager.reading() {
            return Ok(());
        }
        let known = self.pager.loaded() && self.catalog_fresh();
        if known && self.pager.unchanged().await {
            return Ok(());
        }
        let touched = self.pager.touched();
        let busy = self.pager.share.busy.clone();
        if known {
            self.pager.share.busy = Busy::default();
        }
        let r = self.pager.enter(Access::Read).await;
        self.pager.share.busy = busy;
        match r {
            Err(Error::DatabaseBusy) if known => return Ok(()),
            r => r?,
        }
        let _brief = self.pager.hold(true);
        self.resync().await?;
        if !touched {
            self.pager.clear_touched();
        }
        Ok(())
    }

    /// The catalog is of the schema last seen, and of the application's
    /// collations as they are (reading it again needs the read lock).
    fn catalog_fresh(&self) -> bool {
        #[cfg(feature = "functions")]
        if self.colls_seen != self.env.notes.collations.changes() {
            return false;
        }
        self.pager.schema_cookie() == self.catalog.cookie
    }

    /// Rebuild the catalog if another connection changed the schema
    /// (inside a read transaction). Returns whether it did.
    async fn resync(&mut self) -> Result<bool, S::Error> {
        if self.catalog_fresh() {
            return Ok(false);
        }
        #[cfg(feature = "utf16")]
        if self.alias.is_none() {
            let enc = self.pager.text_enc();
            self.set_text_enc(enc);
        }
        boxed(self.rebuild_catalog()).await?;
        #[cfg(feature = "fts5_delete")]
        self.fts5_schema_reset();
        Ok(true)
    }

    /// Give up every lock no open transaction needs, after a statement
    /// or an explicit commit or rollback.
    pub(super) async fn settle(&mut self) {
        self.keep_locks();
        self.pager.settle().await;
        for a in self.attached.as_mut_slice().iter_mut() {
            a.conn.pager.settle().await;
        }
    }

    /// A write transaction that changes nothing still creates page 1 of
    /// an empty file when it commits, as on the pin.
    pub(super) async fn create_empty(&mut self) -> Result<(), S::Error> {
        if self.pager.is_empty_file() {
            self.pager.fix_layout();
            self.pager.begin_unborn();
            if !self.explicit_txn {
                boxed(self.pager.drive_commit()).await?;
            }
        }
        Ok(())
    }

    /// An explicit transaction holds the locks its statements took.
    /// (Main's: an attached database's own follows it a moment later.)
    fn keep_locks(&self) {
        self.pager.keep(self.explicit_txn);
        for a in self.attached.iter() {
            a.conn.pager.keep(self.explicit_txn);
        }
    }
}

impl<S: Storage> Statement<'_, S> {
    /// What this statement does to its own database: `None` when it
    /// needs no transaction (or opens them itself).
    fn access(&self) -> Option<Access> {
        use Access::{Exclusive, Read, Write};
        let c = &self.conn;
        let has = |name: crate::arena::ABytes| {
            let n = super::handle_bytes(&self.arena, name);
            let (cat, a) = (&c.catalog, &c.catalog_arena);
            #[cfg(feature = "vtab")]
            if cat.find_vtab(a, n).is_some() {
                return true;
            }
            cat.find(a, n).is_some()
                || cat.find_view(a, n).is_some()
                || cat.find_index(a, n).is_some()
        };
        Some(match &self.plan {
            Plan::Begin | Plan::Commit | Plan::Rollback | Plan::Attach(_) => return None,
            #[cfg(feature = "explain")]
            Plan::Explain(_) => return None,
            #[cfg(all(feature = "explain", feature = "vm"))]
            Plan::Bytecode(_) => return None,
            Plan::BeginImmediate { exclusive: false } => Write,
            Plan::BeginImmediate { exclusive: true } => Exclusive,
            // A SELECT of no table touches no file.
            Plan::Query(_) if !self.reads_table() => return None,
            Plan::Query(_) | Plan::Scan { .. } => Read,
            Plan::Pragma(p) => {
                let set = p.arg.is_some();
                match p.prag? {
                    pragma::Prag::UserVersion
                    | pragma::Prag::SchemaVersion
                    | pragma::Prag::ApplicationId
                    | pragma::Prag::AutoVacuum
                        if set =>
                    {
                        Write
                    }
                    #[cfg(feature = "autovacuum")]
                    pragma::Prag::IncrementalVacuum => Write,
                    pragma::Prag::Encoding => Read,
                    x if x.no_lock() || x.connection_wide() => return None,
                    _ => Read,
                }
            }
            Plan::Temp { feed: None, .. } => return None,
            Plan::Temp { .. } => Read,
            Plan::Att(p) => {
                if !p.ext.iter().any(|e| e.db == 0) {
                    return None;
                }
                Read
            }
            Plan::Maint(m) => match m {
                maint::Maint::Reindex(_) | maint::Maint::Analyze(_) => Write,
                maint::Maint::Vacuum { into: None } if !c.explicit_txn => Exclusive,
                maint::Maint::Vacuum { .. } => Read,
                _ => return None,
            },
            // Nothing to do: the pin only checks the schema.
            Plan::DropTable { root: None, .. } => Read,
            Plan::Deferred => match &self.ast {
                Ast::Select(_) => Read,
                _ => Write,
            },
            _ => match &self.ast {
                Ast::CreateTable {
                    name,
                    if_not_exists: true,
                    ..
                }
                | Ast::CreateIndex {
                    name,
                    if_not_exists: true,
                    ..
                }
                | Ast::CreateView {
                    name,
                    if_not_exists: true,
                    ..
                } if has(*name) => Read,
                #[cfg(feature = "triggers")]
                Ast::CreateTrigger(t)
                    if t.if_not_exists
                        && c.catalog
                            .find_trigger(
                                &c.catalog_arena,
                                super::handle_bytes(&self.arena, t.name),
                            )
                            .is_some() =>
                {
                    Read
                }
                _ => Write,
            },
        })
    }

    /// Whether the query's text names a table anywhere (`FROM`, or
    /// `x IN t`).
    fn reads_table(&self) -> bool {
        let sql = super::handle_bytes(&self.arena, self.sql_text);
        let word = |w: &[u8]| sql.windows(w.len()).any(|x| x.eq_ignore_ascii_case(w));
        word(b"from") || word(b"in")
    }

    /// Open the transactions of the databases this execution uses, and
    /// have it planned again if a schema moved since `prepare`.
    /// Returns nothing held when it fails.
    pub(super) async fn enter_dbs(&mut self) -> Result<(), S::Error> {
        self.guards.clear();
        let r = self.try_enter_dbs().await;
        if r.is_err() {
            self.guards.clear();
            self.conn.settle().await;
        }
        r
    }

    async fn try_enter_dbs(&mut self) -> Result<(), S::Error> {
        let want = self.access();
        if let Some(w) = want {
            self.conn.pager.enter(w).await?;
            let g = self.conn.pager.hold(false);
            self.guard(g);
            if self.conn.resync().await? {
                self.binds.stale = true;
                self.binds.started = false;
                self.col_meta = core::cell::OnceCell::new();
            }
        }
        // BEGIN IMMEDIATE takes every database's write lock.
        let all = matches!(self.plan, Plan::BeginImmediate { .. });
        for i in 0..self.conn.attached.len() {
            let used = |db: u8| usize::from(db) == i + 2;
            let reads = match &self.plan {
                Plan::Att(p) => p.ext.iter().any(|e| used(e.db)),
                _ => want.is_some() && self.conn.ext.borrow().iter().any(|e| used(e.db)),
            };
            if !all && !reads {
                continue;
            }
            let Some(a) = self.conn.attached.as_mut_slice().get_mut(i) else {
                break;
            };
            a.conn
                .pager
                .enter(if all {
                    want.unwrap_or(Access::Read)
                } else {
                    Access::Read
                })
                .await?;
            let g = a.conn.pager.hold(false);
            let moved = a.conn.resync().await?;
            self.guard(g);
            // The plan holds what it knew of that database's tables.
            if moved && !all {
                return Err(Error::Schema {
                    kind: SchemaKind::SchemaChanged,
                });
            }
        }
        Ok(())
    }

    fn guard(&mut self, g: Option<ReadUse>) {
        if let Some(g) = g {
            self.guards.push(g);
        }
    }

    /// After a step: unless it gave a row and has more, the statement
    /// is over and its locks go.
    pub(super) async fn leave_dbs(&mut self, r: &Result<Step, S::Error>) {
        // (First: a guard dropped below must see that BEGIN's locks
        // stay.)
        self.conn.keep_locks();
        if matches!(r, Ok(Step::Row)) {
            return;
        }
        // An autocommit write that could not get the file to itself is
        // undone, as the pin's halt undoes it.
        if matches!(r, Err(Error::DatabaseBusy | Error::BusySnapshot))
            && !self.conn.explicit_txn
            && self.conn.pager.stage() == CommitStage::Writing
        {
            let _ = self.conn.pager.rollback().await;
        }
        self.guards.clear();
        self.conn.settle().await;
        if self.phase != Phase::Done && r.is_err() {
            // Stepped again, it starts over.
            self.binds.started = false;
        }
    }
}
