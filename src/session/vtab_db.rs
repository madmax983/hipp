//! Virtual tables in the TEMP database and in attached ones (v0.17,
//! `vtab_db`).
//!
//! Each database is a `Connection` of its own (`session::temp`,
//! `session::attach`), so a virtual table lives in the one whose
//! schema names it, with its shadow tables, and a statement that
//! stays in that database needs nothing more. This module adds what
//! crosses databases:
//!
//! - a statement of main reads a TEMP or attached virtual table
//!   (`vt_find`): it is planned from its own database's catalog, and
//!   each filter runs there (`Statement::vt_away`) with the arguments
//!   main evaluated, auxiliary functions included;
//! - a dbstat, `fts5vocab(db, t, type)` or `fts4aux(db, t)` table that
//!   reads another database than its own (`vt_cross`) is read by
//!   main, wherever it is stored;
//! - an INSERT ... SELECT into a TEMP or attached table whose SELECT
//!   reads another database's virtual table, or into a TEMP virtual
//!   table, is fed: main runs the SELECT, and its rows are handed over
//!   as the external source `FEED` (`feed_route`). Any other write
//!   there is handed the virtual table's rows (`vt_req`: no MATCH, no
//!   hidden column).

use super::attach::{Boxed, ExtReq, ExtTab};
use super::vtab::VRows;
use super::*;
use crate::record::Affinity;
use crate::sql::lexer::{Tok, Token};
use crate::vtab::{Module, VTab, VtSrc};

/// The external source a fed INSERT reads (`feed_route`).
const FEED: &[u8] = b"hipp_feed";

/// Whether connected table `t` of database `own` reads another one:
/// dbstat (main unless its argument says so), and an fts5vocab or
/// fts4aux table given a database.
fn crosses(t: &VTab, own: &[u8]) -> bool {
    if t.module == Module::Dbstat {
        return true;
    }
    #[cfg(feature = "fts5")]
    if t.vocab.is_some() {
        return !t.schema.is_empty() && !eq_ci(t.schema.as_slice(), own);
    }
    let _ = own;
    false
}

/// Whether `v` is a dbstat table.
#[cfg(feature = "temp_triggers")]
pub(super) fn is_dbstat(v: &crate::schema::VtabDef) -> bool {
    v.tab.as_ref().is_ok_and(|t| t.module == Module::Dbstat)
}

/// Whether `c` has virtual table `name`: (it has, it `crosses`).
fn has<T: Storage>(c: &Connection<T>, own: &[u8], name: &[u8]) -> (bool, bool) {
    match c.catalog.find_vtab(&c.catalog_arena, name) {
        Some(v) => (true, v.tab.as_ref().is_ok_and(|t| crosses(t, own))),
        None => (false, false),
    }
}

impl<S: Storage> Statement<'_, S> {
    /// `vt`'s filter on this statement's own database: its rows and
    /// the error met after them.
    async fn vt_filter(
        &mut self,
        vt: &VtSrc,
        argv: &[OwnedValue],
        need: Option<usize>,
    ) -> Result<(VRows, Option<Error<S::Error>>), S::Error> {
        #[cfg(feature = "fts4")]
        if vt.tab.fts3.is_some() {
            return self.ft3_filter(vt, argv, need).await;
        }
        let argv = argv.iter().cloned().collect();
        let rows = self.vtab_rows_of(vt, argv, &RowData::empty(), need).await?;
        Ok((rows, None))
    }
}

/// Run `vt`'s filter on its own database `c` (`Statement::vt_away`).
/// The rows auxiliary functions read are kept where main evaluates
/// them, in `aux` (its `Env::fts_rows`).
async fn filter_on<T: Storage>(
    c: &mut Connection<T>,
    #[cfg(feature = "fts5")] aux: &crate::fts5::aux::AuxRows,
    vt: &VtSrc,
    argv: &[OwnedValue],
    need: Option<usize>,
) -> Result<(VRows, Option<Error<T::Error>>), T::Error> {
    // The table must still be there as planned.
    if !has(c, b"", vt.name.as_slice()).0 {
        #[cfg(feature = "fts5")]
        let named = vt.tab.vocab.is_none();
        #[cfg(not(feature = "fts5"))]
        let named = !vt.name.is_empty();
        if named {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            });
        }
    }
    // (The WITHOUT ROWID row handles the outer statement holds in this
    // pager survive the prepare, as in `attach::run_kept`.)
    #[cfg(feature = "without_rowid")]
    let kept = c.pager.wr.take_handles();
    let r = async {
        let prep: Boxed<'_, Result<Statement<'_, T>, T::Error>> = Box::pin(c.prepare("SELECT 1"));
        let mut st = prep.await?;
        #[cfg(feature = "fts5")]
        st.conn.env.fts_rows.swap(aux);
        let r = st.vt_filter(vt, argv, need).await;
        #[cfg(feature = "fts5")]
        st.conn.env.fts_rows.swap(aux);
        r
    }
    .await;
    #[cfg(feature = "without_rowid")]
    c.pager.wr.put_handles(kept);
    r
}

impl<S: Storage> Connection<S> {
    /// Virtual table `name` of database `db` (main's numbering): (it
    /// is one, it `crosses`).
    pub(super) fn vt_in(&self, db: usize, name: &[u8]) -> (bool, bool) {
        match db {
            0 => has(self, b"main", name),
            1 => self
                .temp
                .as_deref()
                .map_or((false, false), |c| has(c, b"temp", name)),
            d => self
                .attached
                .as_slice()
                .get(d - 2)
                .map_or((false, false), |a| has(&a.conn, a.name.as_slice(), name)),
        }
    }

    /// The TEMP or attached virtual table FROM source `s` names, for a
    /// statement of main, and the database its filter runs on; `None`
    /// for any other source.
    pub(super) fn vt_find(
        &self,
        s: &crate::sql::FromSource,
        arena: &Arena,
    ) -> Result<Option<(VTab, u8, u8)>, S::Error> {
        let name = handle_bytes(arena, s.table);
        if !self.own_main() {
            // A table that reads another database is main's to read.
            let own = self.alias.as_ref().map_or(&b"temp"[..], |a| a.as_slice());
            let (_, crosses) = has(self, own, name);
            // (Main is asked for a dbstat's rows: `trigger::xdb::MainFn`.)
            #[cfg(feature = "temp_triggers")]
            let crosses = crosses
                && !(self.reaches_main()
                    && self
                        .catalog
                        .find_vtab(&self.catalog_arena, name)
                        .is_some_and(is_dbstat));
            return if crosses {
                Err(Error::Unsupported)
            } else {
                Ok(None)
            };
        }
        let Some(db) = self.vt_loc(s, arena).filter(|&d| self.vt_in(d, name).0) else {
            return Ok(None);
        };
        if db == 0 {
            return Ok(None);
        }
        let Some(tab) = self.vt_def(db, name) else {
            return Ok(None);
        };
        let tab = tab?;
        let mut reads = db;
        if tab.module == Module::Dbstat {
            reads = 0;
        }
        #[cfg(feature = "fts5")]
        if tab.vocab.is_some() && !tab.schema.is_empty() {
            let q = tab.schema.as_slice();
            reads = if eq_ci(q, b"main") {
                0
            } else if eq_ci(q, b"temp") {
                1
            } else {
                match self.att_index(q) {
                    Some(i) => i + 2,
                    None => {
                        return Err(Error::Schema {
                            kind: SchemaKind::UnknownTable,
                        });
                    }
                }
            };
        }
        let no = |d: usize| u8::try_from(d).unwrap_or(u8::MAX);
        Ok(Some((tab, no(reads), no(db))))
    }

    /// Virtual table `name` of database `db` (main's numbering).
    fn vt_def(&self, db: usize, name: &[u8]) -> Option<Result<VTab, S::Error>> {
        let found = match db {
            0 => self.vtab_named(name),
            1 => self
                .temp
                .as_deref()?
                .vtab_named(name)
                .map(|r| r.map_err(super::temp::mem_err)),
            d => self.attached.as_slice().get(d - 2)?.conn.vtab_named(name),
        };
        found.map(|r| r.map(|t| t.0))
    }

    /// Whether source `s` of a statement of main names a TEMP or
    /// attached virtual table.
    pub(super) fn vt_away_from(&self, s: &crate::sql::FromSource, arena: &Arena) -> bool {
        self.own_main()
            && self
                .vt_loc(s, arena)
                .is_some_and(|d| d != 0 && self.vt_in(d, handle_bytes(arena, s.table)).0)
    }

    /// Whether source `s` names an object of another database that is
    /// no virtual table (an eponymous module's name is looked for in
    /// none: the pin ignores its qualifier).
    pub(super) fn vt_elsewhere(&self, s: &crate::sql::FromSource, arena: &Arena) -> bool {
        if !self.own_main() {
            return !matches!(self.ext_source(s, arena), Ok(None));
        }
        self.vt_loc(s, arena) != Some(0)
    }

    /// The pin's "no such database" for a CREATE VIRTUAL TABLE of
    /// another database `ast` whose dbstat argument names none (that
    /// database does not see the others).
    pub(super) fn vt_check(&self, ast: &Ast, arena: &Arena) -> Result<(), S::Error> {
        if let Ast::CreateVirtual { module, args, .. } = ast
            && eq_ci(handle_bytes(arena, *module), b"dbstat")
            && let Some(a) = args.as_slice().first()
        {
            let (d, _) = crate::record::dequote_q(handle_bytes(arena, *a).trim_ascii());
            if self.db_of(Some(d), b"").is_none() {
                return Err(Error::Schema {
                    kind: SchemaKind::UnknownDatabase,
                });
            }
        }
        Ok(())
    }

    /// Whether this is the main connection (not an attached or TEMP
    /// database's).
    pub(super) fn own_main(&self) -> bool {
        self.alias.is_none() && !self.is_temp
    }

    /// xSavepoint reaches the virtual tables of every database: after a
    /// statement of one database opened a statement journal, the
    /// others' full-text tables flush their pending terms too. `ran`:
    /// for a statement that ran already, the last insert rowid before
    /// it (the counters a flush sets show only where the statement set
    /// none).
    #[cfg(feature = "fts5")]
    pub(super) async fn fts_spread(&mut self, ran: Option<i64>) -> Result<(), S::Error> {
        Box::pin(self.fts_spread_impl(ran)).await
    }

    /// One database's `fts5_schema_reset` is every database's.
    #[cfg(any(feature = "fts5_delete", feature = "fts4"))]
    pub(super) fn fts_spread_reset(&mut self) {
        if !self.own_main() {
            return;
        }
        let reset = self.fts_reset
            || self.temp.as_deref().is_some_and(|t| t.fts_reset)
            || self.attached.iter().any(|a| a.conn.fts_reset);
        if !reset {
            return;
        }
        self.fts5_schema_reset();
        self.fts_reset = false;
        if let Some(t) = self.temp.as_deref_mut() {
            t.fts5_schema_reset();
            t.fts_reset = false;
        }
        for a in self.attached.as_mut_slice() {
            a.conn.fts5_schema_reset();
            a.conn.fts_reset = false;
        }
    }

    #[cfg(feature = "fts5")]
    async fn fts_spread_impl(&mut self, ran: Option<i64>) -> Result<(), S::Error> {
        let mut from = core::mem::take(&mut self.fts_opened).then_some(0);
        let mut counted = false;
        if let Some(t) = self.temp.as_deref_mut()
            && core::mem::take(&mut t.fts_opened)
        {
            from = Some(1);
            counted = t.env.counted.get();
        }
        for (i, a) in self.attached.as_mut_slice().iter_mut().enumerate() {
            if core::mem::take(&mut a.conn.fts_opened) {
                from = Some(i + 2);
                counted = a.conn.env.counted.get();
            }
        }
        let Some(from) = from.filter(|_| self.explicit_txn) else {
            return Ok(());
        };
        let (now, changes) = (self.env.last_rowid.get(), self.env.changes.get());
        if from != 0 {
            let level = self.pager.sp_depth();
            self.fts_savepoint(level).await?;
        }
        let mut tally = Tally::new(&self.env);
        if from != 1
            && let Some(t) = self.temp.as_deref_mut()
        {
            let level = t.pager.sp_depth();
            tally.enter(&t.env);
            t.fts_savepoint(level).await.map_err(super::temp::mem_err)?;
            tally.leave(&t.env);
        }
        for (i, a) in self.attached.as_mut_slice().iter_mut().enumerate() {
            if from != i + 2 {
                let c = &mut a.conn;
                let level = c.pager.sp_depth();
                tally.enter(&c.env);
                c.fts_savepoint(level).await?;
                tally.leave(&c.env);
            }
        }
        let env = &self.env;
        tally.apply(env);
        if let Some(last) = ran {
            if counted {
                env.changes.set(changes);
            }
            if now != last {
                env.last_rowid.set(now);
            }
        }
        Ok(())
    }

    /// The database a FROM name of a main statement binds to (main's
    /// numbering; main for a name found nowhere), `None` for an
    /// unknown qualifier.
    fn vt_loc(&self, s: &crate::sql::FromSource, arena: &Arena) -> Option<usize> {
        let name = handle_bytes(arena, s.table);
        let schema = s.schema.map(|h| handle_bytes(arena, h));
        if schema.is_none() && s.qualified {
            // (A main view's or trigger's name, or the parser's
            // `temp.`.)
            return Some(usize::from(s.in_temp));
        }
        let db = self.db_of(schema, name)?;
        // `aux.generate_series(...)`.
        let absent =
            match db {
                0 => false,
                1 => !self.temp_has(name, false) && !super::temp::is_temp_schema_name(name),
                d => !self.attached.as_slice().get(d - 2).is_some_and(|a| {
                    a.conn.catalog.taken(&a.conn.catalog_arena, name) == Some(false)
                }),
            };
        let module = || Module::lookup(name).is_some_and(|m| crate::vtab::Vtab::eponymous(&m));
        Some(if absent && module() { 0 } else { db })
    }

    /// `INSERT INTO <TEMP or attached target> ... SELECT` as its feed
    /// (see the module docs): the SELECT for main, with the
    /// statement's WITH clause, and the INSERT reading `FEED`, from
    /// its `INSERT` on, with `cut` (the target's qualifier) out of it.
    pub(super) fn feed_route(
        &self,
        ast: &Ast,
        src: &[u8],
        t: &[Token],
        cut: Option<(usize, usize)>,
        arena: &Arena,
    ) -> Result<Option<(AVec<u8>, ExtReq)>, S::Error> {
        let body = match ast {
            Ast::With { body, .. } => body.as_ref(),
            a => a,
        };
        let Ast::Insert {
            table,
            columns,
            select: Some(_),
            upsert,
            returning,
            ..
        } = body
        else {
            return Ok(None);
        };
        // Parameters would need binding on both sides.
        #[cfg(feature = "params")]
        if t.iter().any(|x| matches!(x.tok, Tok::Param(..))) {
            return Err(Error::Unsupported);
        }
        let word = |i: usize, w: &[u8]| matches!(t.get(i).map(|x| x.tok), Some(Tok::Ident(h, false)) if eq_ci(handle_bytes(arena, h), w));
        let at = |i: usize| t.get(i).map(|x| x.offset);
        let Some(ti) = super::temp::tok_index(t, *table) else {
            return Err(Error::Unsupported);
        };
        // The statement's INSERT / REPLACE.
        let first = (0..ti).rev().find(|&i| {
            word(i, b"INSERT") || word(i, b"REPLACE") && !word(i.wrapping_sub(1), b"OR")
        });
        // The SELECT: after the column list, up to an upsert clause or
        // RETURNING.
        let mut k = ti + 1;
        if columns.is_some() {
            while k < t.len() && !matches!(t.get(k).map(|x| x.tok), Some(Tok::LParen)) {
                k += 1;
            }
            while k < t.len() && !matches!(t.get(k).map(|x| x.tok), Some(Tok::RParen)) {
                k += 1;
            }
            k += 1;
        } else if word(k, b"AS") {
            k += 2;
        }
        let mut end = src.len();
        let mut depth = 0i32;
        for i in k..t.len() {
            match t.get(i).map(|x| x.tok) {
                Some(Tok::LParen) => depth += 1,
                Some(Tok::RParen) => depth -= 1,
                Some(Tok::Semi) => {
                    end = at(i).unwrap_or(end);
                    break;
                }
                _ if depth == 0
                    && ((upsert.is_some() && word(i, b"ON") && word(i + 1, b"CONFLICT"))
                        || (!returning.is_empty() && word(i, b"RETURNING"))) =>
                {
                    end = at(i).unwrap_or(end);
                    break;
                }
                _ => {}
            }
        }
        let (Some(first), Some(from)) = (first.and_then(at), at(k)) else {
            return Err(Error::Unsupported);
        };
        let part = |a: usize, b: usize| src.get(a..b).unwrap_or_default();
        let mut sel = copy_vec(part(0, first));
        sel.extend_from_slice(part(from, end));
        let (a, b) = cut.unwrap_or((from, from));
        let mut ins = copy_vec(part(first, a));
        ins.extend_from_slice(part(b, from));
        ins.extend_from_slice(b"SELECT * FROM ");
        ins.extend_from_slice(FEED);
        ins.extend_from_slice(b" WHERE 1 ");
        ins.extend_from_slice(part(end, src.len()));
        Ok(Some((ins, ExtReq::fed(None, copy_vec(FEED), 0, sel))))
    }

    /// The external sources of `reqs` main computes (`ExtReq::sql`):
    /// their columns, and with `run` their rows.
    pub(super) async fn feed_tabs(
        &mut self,
        reqs: &[ExtReq],
        run: bool,
        out: &mut AVec<ExtTab>,
    ) -> Result<(), S::Error> {
        for r in reqs.iter().filter(|r| r.is_fed()) {
            let Ok(text) = core::str::from_utf8(r.sql.as_slice()) else {
                return Err(Error::Unsupported);
            };
            let label = self.db_label(r.db);
            let vcols = match self.vt_def(usize::from(r.db), r.name.as_slice()) {
                Some(t) if r.name.as_slice() != FEED => t?.cols,
                _ => AVec::new(),
            };
            let vcols: AVec<_> = vcols.iter().filter(|c| !c.hidden).cloned().collect();
            let vcols = vcols.as_slice();
            let prep: Boxed<'_, Result<Statement<'_, S>, S::Error>> = Box::pin(self.prepare(text));
            let mut st = prep.await?;
            // A virtual table's rows come with their rowid first.
            let skip = usize::from(r.name.as_slice() != FEED);
            let mut cols = AVec::new();
            let mut decls = AVec::new();
            // (A fed INSERT reads its columns by `*` alone.)
            for i in skip..st.column_count() {
                cols.push(match vcols.get(i - skip) {
                    Some(c) => (c.name.clone(), c.affinity()),
                    None => (AVec::new(), Affinity::Blob),
                });
                decls.push(AVec::new());
            }
            let mut rows = AVec::new();
            loop {
                if !run {
                    break;
                }
                let step: Boxed<'_, Result<Step, S::Error>> = Box::pin(st.step());
                if step.await? == Step::Done {
                    break;
                }
                let mut v = st.current.clone();
                let id = (skip == 1).then(|| v.remove_at(0)).flatten();
                let id = match id {
                    Some(OwnedValue::Integer(i)) => Some(i),
                    _ => None,
                };
                rows.push((v, id));
            }
            out.push(ExtTab::fed(r, label, cols, decls, run.then_some(rows)));
        }
        Ok(())
    }

    /// Database `db`'s name (main's numbering).
    pub(super) fn db_label(&self, db: u8) -> AVec<u8> {
        copy_vec(match db {
            0 => b"main",
            1 => b"temp",
            d => self
                .attached
                .as_slice()
                .get(usize::from(d) - 2)
                .map_or(&[][..], |a| a.name.as_slice()),
        })
    }

    /// Hand virtual table `name` of database `db` to another database's
    /// write: every row, with its rowid.
    pub(super) fn vt_req(&self, schema: Option<AVec<u8>>, name: &[u8], db: u8) -> ExtReq {
        let mut q = copy_vec(b"SELECT rowid, * FROM ");
        q.extend_from_slice(super::alter::quoted(self.db_label(db).as_slice()).as_slice());
        q.push(b'.');
        q.extend_from_slice(super::alter::quoted(name).as_slice());
        ExtReq::fed(schema, copy_vec(name), db, q)
    }
}

impl<S: Storage> Statement<'_, S> {
    /// The rows of virtual-table source `vt` (`VtSrc::db`: another
    /// database's), its filter run on that database with the arguments
    /// `argv`, and the error met after them.
    #[allow(clippy::type_complexity)]
    pub(super) fn vt_away<'x>(
        &'x mut self,
        vt: &'x VtSrc,
        argv: &'x [OwnedValue],
        need: Option<usize>,
    ) -> Boxed<'x, Result<(VRows, Option<Error<S::Error>>), S::Error>> {
        Box::pin(async move {
            let gone = || {
                Err(Error::Schema {
                    kind: SchemaKind::UnknownTable,
                })
            };
            let mut one = vt.clone();
            one.db = 0;
            if vt.db == 1 {
                self.conn.sync_temp();
                let Some(c) = self.conn.temp.as_deref_mut() else {
                    return gone();
                };
                #[cfg(feature = "fts5")]
                let f = filter_on(c, &self.conn.env.fts_rows, &one, argv, need);
                #[cfg(not(feature = "fts5"))]
                let f = filter_on(c, &one, argv, need);
                let (rows, e) = f.await.map_err(super::temp::mem_err)?;
                return Ok((rows, e.map(super::temp::mem_err)));
            }
            self.conn.sync_att();
            let txn = self.conn.explicit_txn;
            let i = usize::from(vt.db).wrapping_sub(2);
            let Some(a) = self.conn.attached.as_mut_slice().get_mut(i) else {
                return gone();
            };
            if txn {
                a.used.set(true);
            }
            #[cfg(feature = "fts5")]
            let f = filter_on(&mut a.conn, &self.conn.env.fts_rows, &one, argv, need);
            #[cfg(not(feature = "fts5"))]
            let f = filter_on(&mut a.conn, &one, argv, need);
            f.await
        })
    }
}

/// What the flushes of other databases' full-text tables count on the
/// main connection: their changes, and `changes()` and the last insert
/// rowid (one connection has one of each for all its databases, and a
/// flush may set them).
#[cfg(feature = "fts5")]
pub(super) struct Tally {
    last: i64,
    changes: i64,
    was: i64,
    added: i64,
}

#[cfg(feature = "fts5")]
impl Tally {
    /// Start from the main connection's `env`.
    pub(super) fn new(env: &crate::query::Env) -> Self {
        Self {
            last: env.last_rowid.get(),
            changes: env.changes.get(),
            was: 0,
            added: 0,
        }
    }

    /// Before the flush of a database whose connection has `env`.
    pub(super) fn enter(&mut self, env: &crate::query::Env) {
        env.last_rowid.set(self.last);
        env.changes.set(self.changes);
        self.was = env.total_changes.get();
    }

    /// After it.
    pub(super) fn leave(&mut self, env: &crate::query::Env) {
        self.last = env.last_rowid.get();
        self.changes = env.changes.get();
        let now = env.total_changes.get();
        self.added = self.added.saturating_add(now.saturating_sub(self.was));
    }

    /// Count them on the main connection.
    pub(super) fn apply(&self, env: &crate::query::Env) {
        env.last_rowid.set(self.last);
        env.changes.set(self.changes);
        env.total_changes
            .set(env.total_changes.get().saturating_add(self.added));
    }
}
