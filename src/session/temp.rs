//! The TEMP database (v0.16, `sql`).
//!
//! A connection's temp schema lives in a second, private
//! connection over a `MemStorage` (`Connection::temp`), created the
//! first time a statement names it and dropped with the connection:
//! nothing of it ever reaches the database file. A statement is
//! routed before it is planned, by the pin's name resolution:
//!
//! - `CREATE TEMP | TEMPORARY TABLE / VIEW`, `CREATE TABLE temp.t`
//!   and any `temp.`-qualified name go to the temp database;
//! - an unqualified name means the temp database's object of that
//!   name when it has one, else the main database's (temp first);
//!   `sqlite_temp_schema` / `sqlite_temp_master` are the temp
//!   database's schema table;
//! - CREATE INDEX goes where its table is; a CREATE VIEW over temp
//!   objects only is a temp view, as on the pin;
//! - a statement whose names all resolve to the temp database runs
//!   there, with `TEMP` and the `temp.` qualifiers of its names
//!   removed from its text (the temp database is the private
//!   connection's main) — a TEMP view's text is stored as written,
//!   as on the pin; a `temp.a` naming a column of a table or alias
//!   called `temp` is left alone;
//! - a TEMP view may read main tables: a statement reading such
//!   views (and no temp table) runs on main with the views written
//!   in as common table expressions (`inline_temp_views`); an ALTER
//!   TABLE of a main table such a view reads rewrites the view
//!   (v0.17, `temp_triggers`: `alter::texts`), and is refused
//!   without that leaf;
//! - (v0.16 honest-gap sweep) a statement of the main database may
//!   read temp tables (`plan_temp_source`: an unqualified name is
//!   temp first), and a temp INSERT ... SELECT / CREATE TABLE ... AS
//!   SELECT that reads main is fed the SELECT's rows from main
//!   (`Route::TempFed`); a temp UPDATE / DELETE / INSERT VALUES that
//!   reads main runs on the temp database with main's tables handed
//!   over as external sources (v0.17, `attach`: the ATTACH router's
//!   `TEMP_DB` route), and is refused (`Unsupported`) without it.
//!
//! The connection-wide pragmas (`foreign_keys`, `case_sensitive_like`,
//! `ignore_check_constraints`, ...) are the main connection's, copied
//! to the temp database before each statement there (`sync_temp`);
//! `PRAGMA temp.foreign_keys` sets the connection's, as on the pin.
//!
//! BEGIN / COMMIT / ROLLBACK / SAVEPOINT / RELEASE / ROLLBACK TO are
//! applied to both databases (a temp database created inside a
//! transaction first replays the open transaction and savepoints),
//! so the temp schema commits and rolls back with the main one. The
//! connection's `last_insert_rowid()` / `changes()` /
//! `total_changes()` follow writes to either.

#[cfg(feature = "indexes")]
use super::xfer::Rowwise;
use super::*;
use crate::arena::ABytes;
#[cfg(feature = "triggers")]
use crate::error::Nm;
use crate::error::{Qn, says};
use crate::sql::lexer::{Tok, Token};
use crate::storage::{MemError, MemStorage};

/// Where a statement runs.
pub(super) enum Route {
    Main,
    /// On the temp database, as this text.
    Temp(AVec<u8>),
    /// On the main database, as this text: a statement reading TEMP
    /// views over main tables, with those views written in as
    /// common table expressions (`Connection::inline_temp_views`).
    MainAs(AVec<u8>),
    /// A write of the temp database fed by a SELECT that reads the
    /// main one (v0.16; `Connection::prepare_temp_fed`).
    TempFed(Box<FedRoute>),
}

/// How a temp write reads main (v0.16, `Route::TempFed`).
pub(super) struct FedRoute {
    /// The SELECT, as main's text.
    feed: AVec<u8>,
    /// The temp INSERT, its source replaced by a VALUES row of
    /// NULLs (`None` for CREATE TABLE ... AS, whose INSERT is made
    /// from the table's columns).
    insert: Option<AVec<u8>>,
    /// CREATE TABLE ... AS: the new table's name.
    ctas: Option<AVec<u8>>,
    /// The INSERT's VALUES width.
    width: usize,
    /// A whole table copied into another (v0.17; `session::xfer`).
    #[cfg(feature = "indexes")]
    whole: Option<super::xfer::Whole>,
}

/// The planned main half of a temp write that reads main (v0.16,
/// `Plan::Temp::feed`): the SELECT, and for CREATE TABLE ... AS the
/// temp database's CREATE TABLE text (run first; the statement's own
/// text is then the INSERT of the rows).
pub(super) struct TempFeed {
    pub(super) select: Box<crate::query::SubPlan>,
    create: Option<AVec<u8>>,
    /// A CREATE TABLE ... AS's FLEXNUM columns (`rules::flex_col`):
    /// a REAL goes in as it is (v0.17).
    flex: AVec<bool>,
    /// `FedRoute::whole`.
    #[cfg(feature = "indexes")]
    whole: Option<super::xfer::Whole>,
}

#[cfg(feature = "temp_triggers")]
impl TempFeed {
    /// The feed of a CREATE TABLE ... AS.
    pub(super) fn creates(&self) -> bool {
        self.create.is_some()
    }
}

/// The temp database's errors under the connection's storage type
/// (its storage is memory: it fails only as memory does).
pub(super) fn mem_err<E>(e: Error<MemError>) -> Error<E> {
    e.map_storage(|_| Error::Unsupported)
}

/// Whether the statement holds a parameter.
#[cfg(all(feature = "attach", feature = "params"))]
pub(super) fn has_params(t: &[Token]) -> bool {
    t.iter().any(|x| matches!(x.tok, Tok::Param(..)))
}

/// A boxed future (the temp database is a `Connection` too, so its
/// calls recurse at the type level).
type Boxed<'x, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'x>>;

/// What one name in a statement refers to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A table or view read or written.
    Object,
    /// An index named by DROP INDEX.
    Index,
    /// The table qualifier of a column (`q.col`, `q.*`): no
    /// object; a `temp` here is a table or alias called so.
    Qual,
    /// A table-valued function's name (`FROM f(...)`): no object of
    /// a database, though a view or trigger may not qualify it with
    /// another's name (v0.16, `attach`), and one main resolves reads
    /// main (`func_reads_main`).
    Func,
}

/// A CTE of a statement: its name, and the names of `ast_names`'
/// list that are in its scope (from the one, up to the other). Only
/// there is an unqualified name the CTE.
pub(super) struct Cte {
    pub(super) name: ABytes,
    from: usize,
    to: usize,
}

/// Whether name `n`, unqualified, the `k`-th of `ast_names`' list, is
/// one of `ctes`.
pub(super) fn is_cte(ctes: &[Cte], k: usize, n: &[u8], arena: &Arena) -> bool {
    ctes.iter()
        .any(|c| c.from <= k && k < c.to && eq_ci(handle_bytes(arena, c.name), n))
}

/// Whether one of `ctes` is named `n`.
pub(super) fn names_cte(ctes: &[Cte], n: &[u8], arena: &Arena) -> bool {
    ctes.iter().any(|c| eq_ci(handle_bytes(arena, c.name), n))
}

/// The table a write or a CREATE TABLE names.
fn target_of(ast: &Ast) -> Option<ABytes> {
    match ast {
        Ast::Insert { table, .. }
        | Ast::Update { table, .. }
        | Ast::Delete { table, .. }
        | Ast::CreateTable { name: table, .. } => Some(*table),
        Ast::With { body, .. } => target_of(body),
        _ => None,
    }
}

/// Enter `w`'s scope: its CTEs' names and those they read. Returns
/// what `leave` ends it with.
fn enter(w: &crate::sql::With, out: &mut AVec<(ABytes, Kind)>, ctes: &mut AVec<Cte>) -> usize {
    let (first, from) = (ctes.len(), out.len());
    for c in w.ctes.iter() {
        ctes.push(Cte {
            name: c.name,
            from,
            to: usize::MAX,
        });
    }
    for c in w.ctes.iter() {
        select_names(&c.select, out, ctes);
    }
    first
}

/// End the scope of the `n` CTEs from `first` on at name `to`.
fn leave(ctes: &mut AVec<Cte>, first: usize, n: usize, to: usize) {
    for c in ctes.as_mut_slice().iter_mut().skip(first).take(n) {
        c.to = to;
    }
}

/// Every table / view name a SELECT reads (handles), and its CTE
/// names (never routed).
fn select_names(s: &SelectStmt, out: &mut AVec<(ABytes, Kind)>, ctes: &mut AVec<Cte>) {
    let first = s.with.as_deref().map(|w| enter(w, out, ctes));
    core_names(s, out, ctes);
    for (_, c) in s.compound.iter() {
        core_names(c, out, ctes);
    }
    for (e, _) in s.order_by.iter() {
        expr_names(e, out, ctes);
    }
    if let Some(e) = &s.limit {
        expr_names(e, out, ctes);
    }
    if let Some(e) = &s.offset {
        expr_names(e, out, ctes);
    }
    if let (Some(first), Some(w)) = (first, &s.with) {
        leave(ctes, first, w.ctes.len(), out.len());
    }
}

fn core_names(s: &SelectStmt, out: &mut AVec<(ABytes, Kind)>, ctes: &mut AVec<Cte>) {
    from_names(s.from.as_slice(), out, ctes);
    for it in s.items.iter() {
        match it {
            SelectItem::Expr(e, _, _) => expr_names(e, out, ctes),
            SelectItem::TableStar(h) => out.push((*h, Kind::Qual)),
            SelectItem::Star(_) => {}
            #[cfg(feature = "nested_from")]
            SelectItem::Nested => {}
        }
    }
    for e in s
        .filter
        .iter()
        .chain(s.having.iter())
        .chain(s.group_by.iter())
    {
        expr_names(e, out, ctes);
    }
    #[cfg(feature = "window")]
    for (_, w) in s.windows.iter() {
        w.exprs(&mut |x| expr_names(x, out, ctes));
    }
    for row in s.values.iter() {
        for e in row.iter() {
            expr_names(e, out, ctes);
        }
    }
}

fn from_names(
    from: &[crate::sql::FromSource],
    out: &mut AVec<(ABytes, Kind)>,
    ctes: &mut AVec<Cte>,
) {
    for f in from {
        match &f.derived {
            Some(d) => select_names(d, out, ctes),
            None if f.args.is_none() => out.push((f.table, Kind::Object)),
            None => out.push((f.table, Kind::Func)),
        }
        if let Some(args) = &f.args {
            for e in args.iter() {
                expr_names(e, out, ctes);
            }
        }
        if let Some(e) = &f.on {
            expr_names(e, out, ctes);
        }
    }
}

fn expr_names(e: &Expr, out: &mut AVec<(ABytes, Kind)>, ctes: &mut AVec<Cte>) {
    use crate::sql::Expr as X;
    match e {
        X::Column { table: Some(h), .. } => out.push((*h, Kind::Qual)),
        X::InSubquery(a, s, _) => {
            expr_names(a, out, ctes);
            select_names(s, out, ctes);
        }
        X::ScalarSubquery(s) | X::ExistsSubquery(s) => select_names(s, out, ctes),
        X::Binary(_, a, b) | X::Like(a, b, _) => {
            expr_names(a, out, ctes);
            expr_names(b, out, ctes);
        }
        X::Neg(a) | X::Pos(a) | X::Not(a) | X::IsNull(a, _) | X::Cast(a, _) => {
            expr_names(a, out, ctes)
        }
        X::Collate(a, ..) | X::BitNot(a) | X::RowItem(a, _, _) => expr_names(a, out, ctes),
        X::InList(a, l, _) => {
            expr_names(a, out, ctes);
            for x in l.iter() {
                expr_names(x, out, ctes);
            }
        }
        X::Vector(l) => {
            for x in l.iter() {
                expr_names(x, out, ctes);
            }
        }
        X::Between(a, b, c, _) => {
            expr_names(a, out, ctes);
            expr_names(b, out, ctes);
            expr_names(c, out, ctes);
        }
        X::Case {
            base,
            whens,
            otherwise,
        } => {
            for b in base.iter() {
                expr_names(b, out, ctes);
            }
            for (w, t) in whens.iter() {
                expr_names(w, out, ctes);
                expr_names(t, out, ctes);
            }
            for o in otherwise.iter() {
                expr_names(o, out, ctes);
            }
        }
        X::Func { args, clause, .. } => {
            for a in args.iter() {
                expr_names(a, out, ctes);
            }
            if let Some(c) = clause {
                for (x, _) in c.order_by.iter() {
                    expr_names(x, out, ctes);
                }
                for f in c.filter.iter() {
                    expr_names(f, out, ctes);
                }
                #[cfg(feature = "window")]
                if let Some(crate::sql::ast::Over::Spec(w)) = &c.over {
                    w.exprs(&mut |x| expr_names(x, out, ctes));
                }
            }
        }
        _ => {}
    }
}

fn returning_names(items: &[SelectItem], out: &mut AVec<(ABytes, Kind)>, ctes: &mut AVec<Cte>) {
    for it in items {
        match it {
            SelectItem::Expr(e, _, _) => expr_names(e, out, ctes),
            SelectItem::TableStar(h) => out.push((*h, Kind::Qual)),
            SelectItem::Star(_) => {}
            #[cfg(feature = "nested_from")]
            SelectItem::Nested => {}
        }
    }
}

/// The names a statement refers to, the name it creates (with
/// whether it is an index), and its CTE names.
pub(super) fn ast_names(
    ast: &Ast,
    out: &mut AVec<(ABytes, Kind)>,
    ctes: &mut AVec<Cte>,
) -> Option<(ABytes, bool)> {
    match ast {
        Ast::Select(s) => select_names(s, out, ctes),
        Ast::With { with, body } => {
            enter(with, out, ctes);
            return ast_names(body, out, ctes);
        }
        Ast::Insert {
            table,
            rows,
            select,
            upsert,
            returning,
            ..
        } => {
            out.push((*table, Kind::Object));
            for r in rows.iter() {
                for e in r.iter() {
                    expr_names(e, out, ctes);
                }
            }
            if let Some(s) = select {
                select_names(s, out, ctes);
            }
            for u in upsert.iter().flat_map(|u| u.chain()) {
                for e in u.target_filter.iter() {
                    expr_names(e, out, ctes);
                }
                if let crate::sql::UpsertAction::Update {
                    assignments,
                    filter,
                } = &u.action
                {
                    for (_, e) in assignments.iter() {
                        expr_names(e, out, ctes);
                    }
                    for e in filter.iter() {
                        expr_names(e, out, ctes);
                    }
                }
            }
            returning_names(returning.as_slice(), out, ctes);
        }
        Ast::Update {
            table,
            assignments,
            from,
            filter,
            returning,
            ..
        } => {
            out.push((*table, Kind::Object));
            for (_, e) in assignments.iter() {
                expr_names(e, out, ctes);
            }
            from_names(from.as_slice(), out, ctes);
            for e in filter.iter() {
                expr_names(e, out, ctes);
            }
            returning_names(returning.as_slice(), out, ctes);
        }
        Ast::Delete {
            table,
            filter,
            returning,
            ..
        } => {
            out.push((*table, Kind::Object));
            for e in filter.iter() {
                expr_names(e, out, ctes);
            }
            returning_names(returning.as_slice(), out, ctes);
        }
        Ast::DropTable { name, .. } | Ast::DropView { name, .. } => out.push((*name, Kind::Object)),
        Ast::DropIndex { name, .. } => out.push((*name, Kind::Index)),
        Ast::AlterAddColumn { table, .. }
        | Ast::AlterRename { table, .. }
        | Ast::AlterRenameColumn { table, .. }
        | Ast::AlterDropColumn { table, .. } => out.push((*table, Kind::Object)),
        #[cfg(feature = "alter_constraints")]
        Ast::AlterConstraint { table, .. } => out.push((*table, Kind::Object)),
        Ast::CreateTable {
            name, as_select, ..
        } => {
            if let Some(s) = as_select {
                select_names(s, out, ctes);
            }
            return Some((*name, false));
        }
        Ast::CreateView { name, select, .. } => {
            select_names(select, out, ctes);
            return Some((*name, false));
        }
        #[cfg(feature = "vtab")]
        Ast::CreateVirtual { name, .. } => return Some((*name, false)),
        Ast::CreateIndex { name, table, .. } => {
            out.push((*table, Kind::Object));
            return Some((*name, true));
        }
        _ => {}
    }
    None
}

/// The token whose handle is `h`, by index.
pub(super) fn tok_index(toks: &[Token], h: ABytes) -> Option<usize> {
    if h.len == 0 {
        return None;
    }
    toks.iter()
        .position(|t| matches!(t.tok, Tok::Ident(x, _) | Tok::Text(x) if x == h))
}

/// The schema qualifier written before token `i`: `Some(true)` for
/// `temp.`, `Some(false)` for `main.`.
pub(super) fn qualifier(toks: &[Token], i: usize, arena: &Arena) -> Option<bool> {
    let dot = i.checked_sub(1)?;
    if toks.get(dot)?.tok != Tok::Dot {
        return None;
    }
    match toks.get(dot.checked_sub(1)?)?.tok {
        Tok::Ident(h, _) if eq_ci(handle_bytes(arena, h), b"temp") => Some(true),
        Tok::Ident(h, _) if eq_ci(handle_bytes(arena, h), b"main") => Some(false),
        _ => None,
    }
}

/// The bytes of the `temp.` qualifier before token `i` (its start
/// to the name's): what the temp database's text leaves out.
pub(super) fn qual_cut(toks: &[Token], i: usize) -> Option<(usize, usize)> {
    Some((toks.get(i.checked_sub(2)?)?.offset, toks.get(i)?.offset))
}

/// `src` with `cuts` applied: a `(a, b)` cut removes bytes `a..b`
/// (a `temp.` qualifier); an empty `(a, a)` one renames the
/// `sqlite_temp_schema` / `sqlite_temp_master` token at `a`, bare
/// or quoted, to `sqlite_schema`.
pub(super) fn apply_cuts(src: &[u8], cuts: &mut AVec<(usize, usize)>) -> AVec<u8> {
    crate::arena::sort_by(cuts.as_mut_slice(), &mut |a, b| a.0.cmp(&b.0));
    let mut out = AVec::new();
    let mut pos = 0usize;
    for &(a, b) in cuts.iter() {
        if a < pos || b > src.len() {
            continue;
        }
        out.extend_from_slice(src.get(pos..a).unwrap_or_default());
        if a == b {
            out.extend_from_slice(b"sqlite_schema");
            pos = token_end(src, a);
        } else {
            pos = b;
        }
    }
    out.extend_from_slice(src.get(pos.min(src.len())..).unwrap_or_default());
    out
}

/// The end of the name token starting at byte `a` of `src`: a
/// quoted name (`"x"`, `` `x` ``, `[x]`, `'x'`) through its closing
/// quote, a bare one through its last name byte.
pub(super) fn token_end(src: &[u8], a: usize) -> usize {
    let close = match src.get(a) {
        Some(b'"') => b'"',
        Some(b'`') => b'`',
        Some(b'\'') => b'\'',
        Some(b'[') => b']',
        _ => {
            let mut e = a;
            while src
                .get(e)
                .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80)
            {
                e += 1;
            }
            return e;
        }
    };
    let mut e = a + 1;
    while let Some(&b) = src.get(e) {
        e += 1;
        if b == close {
            // A doubled quote is one quote character.
            if close != b']' && src.get(e) == Some(&close) {
                e += 1;
                continue;
            }
            return e;
        }
    }
    e
}

/// `n` names the eponymous virtual table that reads main's file
/// (`dbstat`; v0.17 review fix). The temp database computes
/// `generate_series` itself (`plan_vtab_source`).
pub(super) fn eponymous(n: &[u8]) -> bool {
    cfg!(feature = "vtab") && eq_ci(n, b"dbstat")
}

/// `n` is a table-valued function of a module (the pin ignores its
/// qualifier).
fn eponymous_fn(n: &[u8]) -> bool {
    #[cfg(feature = "vtab_db")]
    return crate::vtab::Module::lookup(n).is_some_and(|m| crate::vtab::Vtab::eponymous(&m));
    #[cfg(not(feature = "vtab_db"))]
    {
        let _ = n;
        false
    }
}

/// `n` names `pragma_integrity_check` / `pragma_quick_check` (v0.17,
/// with `vtab` and `attach`): main runs every statement reading one,
/// whatever its qualifier or arguments, since its check reads every
/// database (`Statement::integrity_tvf`).
pub(super) fn ic_fn(n: &[u8]) -> bool {
    cfg!(all(feature = "vtab", feature = "attach"))
        && (eq_ci(n, b"pragma_integrity_check") || eq_ci(n, b"pragma_quick_check"))
}

/// `n` names a `pragma_*` function main runs for every database (leaf
/// `pragma_tables`: `Statement::pragma_tvf` runs the PRAGMA there, which
/// finds its object as the pin does).
pub(super) fn prag_fn(n: &[u8]) -> bool {
    cfg!(feature = "pragma_tables") && n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_"))
}

/// A CREATE VIEW's text (tokens `t`, the view's name `vh`) as `name
/// [(columns)] AS body`: the offsets of the column list (empty when
/// absent: it ends where it starts) and of the body.
pub(super) fn view_head(t: &[Token], vh: ABytes, arena: &Arena) -> Option<(usize, usize, usize)> {
    let ni = tok_index(t, vh)?;
    let mut depth = 0usize;
    let mut j = ni + 1;
    let as_at = loop {
        match t.get(j)?.tok {
            Tok::LParen => depth += 1,
            Tok::RParen => depth = depth.saturating_sub(1),
            Tok::Ident(h, false) if depth == 0 && eq_ci(handle_bytes(arena, h), b"AS") => break j,
            _ => {}
        }
        j += 1;
    };
    Some((
        t.get(ni + 1)?.offset,
        t.get(as_at)?.offset,
        t.get(as_at + 1)?.offset,
    ))
}

#[cfg(feature = "vtab_db")]
impl<S: Storage> Connection<S> {
    /// Whether `ast` is an UPDATE or DELETE, which runs on the TEMP
    /// database and asks main for the rows of its dbstat table `n`
    /// (`trigger::xdb::MainFn`).
    fn asks_dbstat(&self, ast: &Ast, n: &[u8]) -> bool {
        #[cfg(feature = "temp_triggers")]
        {
            let body = match ast {
                Ast::With { body, .. } => &**body,
                b => b,
            };
            matches!(body, Ast::Update { .. } | Ast::Delete { .. })
                && self.temp.as_deref().is_some_and(|c| {
                    let v = c.catalog.find_vtab(&c.catalog_arena, n);
                    v.is_some_and(super::vtab_db::is_dbstat)
                })
        }
        #[cfg(not(feature = "temp_triggers"))]
        {
            let _ = (ast, n);
            false
        }
    }
}

/// Whether `ast` reads its tables (and does not drop or alter one).
#[cfg(feature = "vtab_db")]
fn created_or_read(ast: &Ast) -> bool {
    matches!(
        ast,
        Ast::Select(_)
            | Ast::With { .. }
            | Ast::Insert { .. }
            | Ast::Update { .. }
            | Ast::Delete { .. }
            | Ast::CreateTable { .. }
    )
}

pub(super) fn is_temp_schema_name(n: &[u8]) -> bool {
    eq_ci(n, b"sqlite_temp_schema") || eq_ci(n, b"sqlite_temp_master")
}

/// `CREATE TEMP TABLE main.t` (or a view).
#[inline(always)]
pub(super) fn unqualified<E>(arena: &Arena) -> Error<E> {
    says!(
        arena,
        UnknownDatabase,
        "temporary table name must be unqualified"
    )
}

/// A main trigger named `name` that reads the temp database.
#[cfg(feature = "triggers")]
#[inline(always)]
fn temp_ref<E>(arena: &Arena, name: ABytes) -> Error<E> {
    let n = handle_bytes(arena, name);
    says!(
        @at n;
        arena,
        TriggerTempReference,
        "trigger {} cannot reference objects in database temp",
        Nm(n)
    )
}

impl<S: Storage> Connection<S> {
    /// Route `sql` (see the module docs).
    pub(super) fn route(&self, sql: &[u8], arena: &Arena) -> Result<Route, S::Error> {
        if self.is_temp {
            return Ok(Route::Main);
        }
        let toks = crate::sql::parser::tokens::<S::Error>(sql, arena);
        self.route_lexed(sql, toks.as_ref().ok().map(|t| t.as_slice()), arena)
    }

    /// `route` over `sql`'s tokens, lexed by the caller (`None`: they
    /// did not lex).
    pub(super) fn route_lexed(
        &self,
        sql: &[u8],
        toks: Option<&[Token]>,
        arena: &Arena,
    ) -> Result<Route, S::Error> {
        if self.is_temp {
            return Ok(Route::Main);
        }
        let Some(t) = toks else {
            return Ok(Route::Main);
        };
        let word = |i: usize, w: &[u8]| matches!(t.get(i).map(|x| x.tok), Some(Tok::Ident(h, false)) if eq_ci(handle_bytes(arena, h), w));
        let temp_kw = word(0, b"CREATE") && (word(1, b"TEMP") || word(1, b"TEMPORARY"));
        // The pin's grammar has no TEMP INDEX: a syntax error at
        // INDEX / UNIQUE (hipp's parse would take it without TEMP).
        if temp_kw && (word(2, b"INDEX") || word(2, b"UNIQUE")) {
            return Err(Error::Parse {
                offset: t.get(2).map_or(0, |x| x.offset).into(),
                kind: crate::error::ParseKind::UnexpectedToken,
            });
        }
        let mentions_temp = t.iter().any(|x| match x.tok {
            Tok::Ident(h, _) => {
                let n = handle_bytes(arena, h);
                eq_ci(n, b"temp") || is_temp_schema_name(n)
            }
            _ => false,
        });
        // (v0.17, #57: a TEMP trigger on a main table is a temp object
        // too, which DROP TRIGGER finds there.)
        #[cfg(feature = "temp_triggers")]
        let temp_triggers = |c: &Connection<MemStorage>| !c.catalog.triggers.is_empty();
        #[cfg(not(feature = "temp_triggers"))]
        let temp_triggers = |_: &Connection<MemStorage>| false;
        let temp_objects = self.temp.as_ref().is_some_and(|c| {
            !c.catalog.tables.is_empty() || !c.catalog.views.is_empty() || temp_triggers(c)
        });
        if !temp_kw && !mentions_temp && !temp_objects {
            return Ok(Route::Main);
        }
        // The statement without its TEMP keyword.
        let mut text = AVec::new();
        match (temp_kw, t.get(1), t.get(2)) {
            (true, Some(a), Some(b)) => {
                text.extend_from_slice(&sql[..a.offset]);
                text.extend_from_slice(&sql[b.offset.min(sql.len())..]);
            }
            _ => text.extend_from_slice(sql),
        }
        #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
        let mut lim = self.lim();
        // (As in `route_attach`.)
        let written = if cfg!(feature = "error_text") && !temp_kw {
            sql
        } else {
            text.as_slice()
        };
        #[cfg(feature = "temp_triggers")]
        {
            lim.temp_trigger = temp_kw;
        }
        #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
        let mut parsed = crate::sql::parser::parse_with_tokens::<S::Error>(written, arena, lim);
        // A TEMP trigger may write schema-qualified tables (v0.17,
        // #57; the pin refuses them only in the other databases'
        // triggers): so may one of the TEMP database without the
        // keyword (`temp.tr`, or one on a TEMP table), which the
        // trigger arm below tells from a main one.
        #[cfg(feature = "temp_triggers")]
        let qual_err = !temp_kw
            && matches!(
                parsed,
                Err(Error::Schema {
                    kind: SchemaKind::TriggerQualifiedTarget,
                })
            );
        #[cfg(feature = "temp_triggers")]
        if qual_err {
            lim.temp_trigger = true;
            parsed = crate::sql::parser::parse_with_tokens::<S::Error>(written, arena, lim);
        }
        let (ast, toks) = match parsed {
            Ok(a) => a,
            // (Legal there: this build refuses it.)
            #[cfg(all(feature = "triggers", not(feature = "temp_triggers")))]
            Err(Error::Schema {
                kind: SchemaKind::TriggerQualifiedTarget,
            }) if temp_kw => return Err(Error::Unsupported),
            // The main database's parse reports the error (or the
            // TEMP keyword is not followed by TABLE / VIEW).
            // (Placed in the text as it was given.)
            #[cfg(feature = "error_text")]
            Err(Error::Parse { offset, kind }) if temp_kw => {
                let cut = match (t.get(1), t.get(2)) {
                    (Some(a), Some(b)) if offset >= a.offset.into() => {
                        b.offset.saturating_sub(a.offset)
                    }
                    _ => 0,
                };
                return Err(Error::Parse {
                    offset: offset.get().saturating_add(cut).into(),
                    kind,
                });
            }
            Err(e) if temp_kw => return Err(e),
            Err(_) => return Ok(Route::Main),
        };
        let t = toks.as_slice();
        // A TEMP object may not take a name a main virtual table's
        // module reserves (v0.16 review fix, `vtab`).
        #[cfg(feature = "vtab")]
        if let (true, Ast::CreateTable { name, .. } | Ast::CreateView { name, .. }) =
            (temp_kw, &ast)
        {
            self.shadow_name_free(arena, handle_bytes(arena, *name))?;
        }
        // Triggers (v0.16, `triggers`): one on a TEMP table (TEMP or
        // not, as on the pin) lives in the temp database; a main
        // trigger may not name a `temp.` object ("cannot reference
        // objects in database temp"). v0.17 (#57): a TEMP trigger (or
        // `temp.tr`) on a main table lives in the temp database too,
        // and main's writes of the table fire it (`trigger_target`),
        // as an attached database's do one on its table (#96).
        #[cfg(feature = "triggers")]
        match &ast {
            Ast::CreateTrigger(ct) => {
                let tn = handle_bytes(arena, ct.table);
                let tq = tok_index(t, ct.table).and_then(|i| qualifier(t, i, arena));
                let nq = tok_index(t, ct.name).and_then(|i| qualifier(t, i, arena));
                // A `main.` trigger name puts the trigger, and its
                // table, in main (v0.16 review fix: the pin's "no such
                // table: main.tt" over a temp-only table).
                if nq == Some(false) && !temp_kw {
                    #[cfg(feature = "temp_triggers")]
                    if qual_err {
                        return Ok(Route::Main);
                    }
                    // Nor may its WHEN clause or body name a `temp.`
                    // object (v0.16 review fix: only the ON table was
                    // checked on this path).
                    if tq == Some(true)
                        || (0..t.len()).any(|i| qualifier(t, i, arena) == Some(true))
                    {
                        return Err(temp_ref(arena, ct.name));
                    }
                    return Ok(Route::Main);
                }
                // The ON table's other qualifier (an attached
                // database's, or no database's).
                let other_q = tok_index(t, ct.table)
                    .and_then(|i| i.checked_sub(2))
                    .filter(|&k| matches!(t.get(k + 1).map(|x| x.tok), Some(Tok::Dot)))
                    .and_then(|k| match t.get(k).map(|x| x.tok) {
                        Some(Tok::Ident(h, _)) => Some(handle_bytes(arena, h)),
                        _ => None,
                    })
                    .filter(|_| tq.is_none());
                let on_temp = tq == Some(true)
                    || (tq.is_none() && other_q.is_none() && self.temp_has(tn, false));
                let named_temp = nq.is_some();
                if temp_kw && named_temp {
                    return Err(says!(
                        arena,
                        TriggerTempReference,
                        "temporary trigger may not have qualified name"
                    ));
                }
                #[cfg(feature = "temp_triggers")]
                let in_temp = temp_kw || nq == Some(true) || on_temp;
                #[cfg(not(feature = "temp_triggers"))]
                let in_temp = on_temp;
                if !in_temp {
                    #[cfg(feature = "temp_triggers")]
                    if qual_err {
                        return Ok(Route::Main);
                    }
                    // A TEMP trigger on a main table needs
                    // `temp_triggers` (v0.16 / v0.17).
                    #[cfg(not(feature = "temp_triggers"))]
                    if temp_kw {
                        return Err(Error::Unsupported);
                    }
                    if (0..t.len()).any(|i| qualifier(t, i, arena) == Some(true)) {
                        return Err(temp_ref(arena, ct.name));
                    }
                    return Ok(Route::Main);
                }
                #[cfg(feature = "temp_triggers")]
                {
                    if on_temp {
                        // Stored as written (the temp database reads
                        // its own `temp.` names).
                        return Ok(Route::Temp(text));
                    }
                    // On another database's table: stored as written
                    // (`ON main.t` too, as on the pin), the temp
                    // database's plan marks it `foreign`.
                    let on = self.foreign_trigger_table(tn, tq, other_q, arena)?;
                    self.trig.create_on.set(Some(on));
                }
                return Ok(Route::Temp(text));
            }
            Ast::DropTrigger { name, .. } => {
                let n = handle_bytes(arena, *name);
                let q = tok_index(t, *name).and_then(|i| qualifier(t, i, arena));
                let in_temp = self
                    .temp
                    .as_ref()
                    .is_some_and(|c| c.catalog.find_trigger(&c.catalog_arena, n).is_some());
                let in_main = self.catalog.find_trigger(&self.catalog_arena, n).is_some();
                let to_temp = q == Some(true) || (q.is_none() && in_temp && !in_main);
                if !to_temp {
                    return Ok(Route::Main);
                }
                let mut cuts = AVec::new();
                if let Some(c) = tok_index(t, *name).and_then(|i| qual_cut(t, i))
                    && q == Some(true)
                {
                    cuts.push(c);
                }
                return Ok(Route::Temp(apply_cuts(text.as_slice(), &mut cuts)));
            }
            _ => {}
        }
        // Transaction statements run on both (`mirror_temp`).
        if matches!(
            ast,
            Ast::Begin
                | Ast::BeginImmediate { .. }
                | Ast::Commit
                | Ast::Rollback
                | Ast::Savepoint { .. }
                | Ast::Release { .. }
                | Ast::RollbackTo { .. }
        ) {
            return Ok(Route::Main);
        }
        // PRAGMA temp.x runs there; an unqualified table pragma
        // follows its table. REINDEX / ANALYZE: `temp.x` and a temp
        // object's name run there; `ANALYZE temp` analyzes the whole
        // temp database (creating it, as on the pin). A REINDEX name
        // is a collation's first.
        let target = match &ast {
            Ast::Pragma {
                schema,
                name,
                value,
                ..
            } => {
                // A connection-wide setting is the main connection's
                // (the temp database runs with a copy, `sync_temp`).
                if super::pragma::lookup::<S::Error>(handle_bytes(arena, *name))
                    .ok()
                    .flatten()
                    .is_some_and(|p| p.connection_wide())
                {
                    return Ok(Route::Main);
                }
                // `table_info` of a TEMP view over main tables: main
                // plans the view (`temp_view_select`, v0.17).
                #[cfg(feature = "pragma_tables")]
                if let Some(v) = value
                    && schema.is_none_or(|h| eq_ci(handle_bytes(arena, h), b"temp"))
                    && super::pragma::names_columns(handle_bytes(arena, *name))
                    && self
                        .temp_view_select(handle_bytes(arena, *v), arena)?
                        .is_some()
                {
                    return Ok(Route::Main);
                }
                Some((
                    schema,
                    value.is_some_and(|v| self.temp_taken(handle_bytes(arena, v))),
                ))
            }
            Ast::Reindex { schema, name } | Ast::Analyze { schema, name } => {
                let analyze = matches!(ast, Ast::Analyze { .. });
                let n = name.map(|h| handle_bytes(arena, h));
                if analyze && schema.is_none() && n.is_some_and(|n| eq_ci(n, b"temp")) {
                    return Ok(Route::Temp(copy_vec(b"ANALYZE")));
                }
                Some((
                    schema,
                    n.is_some_and(|n| {
                        (analyze || crate::record::Coll::lookup(n, arena).is_none())
                            && self.temp_taken(n)
                    }),
                ))
            }
            _ => None,
        };
        if let Some((schema, own)) = target {
            return match schema {
                Some(h) if eq_ci(handle_bytes(arena, *h), b"temp") => {
                    // The text without its `temp.`.
                    let Some(c) = qual_cut(t, tok_index(t, *h).unwrap_or(0) + 2) else {
                        return Err(Error::Unsupported);
                    };
                    let mut cuts = AVec::new();
                    cuts.push(c);
                    Ok(Route::Temp(apply_cuts(text.as_slice(), &mut cuts)))
                }
                None if own => Ok(Route::Temp(text)),
                _ => Ok(Route::Main),
            };
        }
        let mut names = AVec::new();
        let mut ctes = AVec::new();
        let created = ast_names(&ast, &mut names, &mut ctes);
        let target = target_of(&ast).and_then(|h| tok_index(t, h));
        let mut temp = 0usize;
        let mut main = 0usize;
        let mut cuts: AVec<(usize, usize)> = AVec::new();
        // Tokens of the routed names (their `temp.` is cut), and the
        // temp schema table's names, however quoted (renamed).
        let mut routed: AVec<usize> = AVec::new();
        let mut renames: AVec<usize> = AVec::new();
        // The names that are TEMP views.
        let mut views: AVec<AVec<u8>> = AVec::new();
        // The `temp` tokens that qualify a column, not a name.
        let mut col_quals: AVec<usize> = AVec::new();
        // The statement's reads run on main (leaf `pragma_tables`): a
        // query, or a write fed by one (`fed_route`). An UPDATE or
        // DELETE of a temp table runs there whole.
        let main_reads = match &ast {
            Ast::Select(_) | Ast::CreateTable { .. } => true,
            Ast::With { body, .. } => matches!(&**body, Ast::Select(_)),
            Ast::Insert {
                select: Some(_),
                upsert: None,
                returning,
                ..
            } => returning.is_empty(),
            _ => false,
        } || self.target_in_main(&ast, t, arena);
        for (at, (h, kind)) in names.iter().enumerate() {
            let n = handle_bytes(arena, *h);
            // A name the parser copied (`x IN [schema.]t`) is found
            // by its text among the qualified names not yet placed.
            let i = tok_index(t, *h).or_else(|| {
                (0..t.len()).find(|&k| {
                    matches!(t[k].tok, Tok::Ident(y, _) if eq_ci(handle_bytes(arena, y), n))
                        && qualifier(t, k, arena).is_some()
                        && !routed.as_slice().contains(&k)
                })
            });
            let on_main = ic_fn(n) || (main_reads && prag_fn(n));
            if *kind == Kind::Func || ic_fn(n) || prag_fn(n) {
                // (Its `temp.` qualifier is ignored on main.)
                if (on_main || eponymous_fn(n))
                    && let Some(i) = i
                {
                    routed.push(i);
                }
                main += usize::from(
                    i.and_then(|i| qualifier(t, i, arena)) == Some(false)
                        || on_main
                        || self.func_reads_main(t, i, n, arena),
                );
                continue;
            }
            if *kind == Kind::Qual {
                if let Some(i) = i {
                    col_quals.push(i);
                }
                continue;
            }
            let q = i.and_then(|i| qualifier(t, i, arena));
            // (A CTE name never names the target.)
            if q.is_none() && i != target && is_cte(ctes.as_slice(), at, n, arena) {
                continue;
            }
            if let Some(i) = i {
                routed.push(i);
                if q != Some(false) && is_temp_schema_name(n) {
                    renames.push(i);
                }
            }
            // The temp schema table is never main's.
            if q == Some(false) && is_temp_schema_name(n) {
                return Err(says!(
                    arena,
                    UnknownTable,
                    "no such table: {}",
                    Qn(Some(b"main"), n)
                ));
            }
            let in_temp = match q {
                Some(true) => true,
                Some(false) => false,
                None => is_temp_schema_name(n) || self.temp_has(n, *kind == Kind::Index),
            };
            // (Kept where a CTE has the name, which the name alone
            // would read: v0.17 fix.)
            if let (Some(true), Some(c)) = (q, i.and_then(|i| qual_cut(t, i)))
                && (i == target || !names_cte(ctes.as_slice(), n, arena))
            {
                cuts.push(c);
            }
            // One that reads another database is read by main
            // (`session::vtab_db`).
            #[cfg(feature = "vtab_db")]
            if in_temp && self.vt_in(1, n).1 && created_or_read(&ast) && !self.asks_dbstat(&ast, n)
            {
                main += 1;
            }
            if in_temp && *kind == Kind::Object && self.temp_view(n).is_some() {
                views.push(copy_vec(n));
            }
            if in_temp {
                temp += 1;
            } else if q.is_some() || self.main_has(n, *kind == Kind::Index) || eponymous(n) {
                main += 1;
            }
            // A name in neither database binds to neither: the
            // statement fails (or, for a view, is stored) wherever
            // the rest of it runs, as on the pin.
        }
        // The created object: TEMP, `temp.`, or where it reads.
        let mut create_temp = false;
        let mut created_cut = None;
        if let Some((h, is_index)) = created {
            let q = tok_index(t, h).and_then(|i| qualifier(t, i, arena));
            // `CREATE INDEX main.i ON t` looks `t` up in main only.
            if is_index && q == Some(false) {
                return Ok(Route::Main);
            }
            if let Some(i) = tok_index(t, h) {
                routed.push(i);
            }
            if q == Some(true) {
                if let Some(c) = tok_index(t, h).and_then(|i| qual_cut(t, i)) {
                    cuts.push(c);
                    created_cut = Some(c);
                }
                create_temp = true;
            } else if temp_kw {
                if q == Some(false) {
                    return Err(unqualified(arena));
                }
                create_temp = true;
            } else if is_index {
                create_temp = temp > 0 && main == 0;
            } else if matches!(ast, Ast::CreateView { .. }) {
                // A main view may name temp objects (stored, read
                // later), but not `temp.` ones ("view v cannot
                // reference objects in database temp").
                if cuts.iter().any(|_| true) {
                    let n = handle_bytes(arena, h);
                    let _ = n;
                    return Err(
                        says!(@key Unsupported, Error::Unsupported; arena, "view {} cannot reference objects in database temp", crate::error::Nm(n)),
                    );
                }
                return Ok(Route::Main);
            }
            if create_temp && is_index && main > 0 {
                return Err(Error::Unsupported);
            }
        }
        // A `temp.` the routing did not place (`temp.x.y`, a
        // three-part name; `temp.f(...)`; `x IN temp.t`), which hipp
        // does not resolve. A `temp.a` whose `temp` qualifies a
        // column (a table or alias called `temp`) is no schema and
        // stays as written.
        // v0.16: the `temp.` of a three-part column name
        // `temp.x.col` (its table token `x` qualifies a column) is
        // placed: it binds where the statement runs (the temp
        // database's resolver takes `temp.`, main's `main.`, and each
        // refuses the other's, as on the pin).
        let col3 = |i: usize| {
            col_quals.as_slice().contains(&i)
                && matches!(t.get(i + 1).map(|x| x.tok), Some(Tok::Dot))
        };
        // A CHECK constraint's or partial index's three-part name
        // (`temp.t.a`), kept as text by the parser: the pin ignores
        // its schema part (`query::DB_ANY`), and elsewhere in a table
        // or index definition (generated columns, key expressions)
        // the main resolver refuses it as the pin does (v0.16 review
        // fix: such definitions were refused).
        let def = matches!(
            ast,
            Ast::CreateTable {
                as_select: None,
                ..
            } | Ast::CreateIndex { .. }
        );
        let def3 = |i: usize| def && matches!(t.get(i + 1).map(|x| x.tok), Some(Tok::Dot));
        let unplaced = (0..t.len()).any(|i| {
            qualifier(t, i, arena) == Some(true)
                && !routed.as_slice().contains(&i)
                && !col3(i)
                && !def3(i)
                && !(col_quals.as_slice().contains(&(i.wrapping_sub(2)))
                    && !matches!(t.get(i + 1).map(|x| x.tok), Some(Tok::Dot | Tok::LParen)))
        });
        // TEMP views over main tables (and no temp table): the
        // statement runs on main with the views written in.
        // A main CREATE TABLE ... AS SELECT reading them gets them
        // after its `AS` (v0.16 review fix: "no such table").
        let ctas = match (&ast, created) {
            (
                Ast::CreateTable {
                    as_select: Some(_), ..
                },
                Some((h, false)),
            ) if !create_temp => tok_index(t, h).map(|i| i + 2),
            _ => None,
        };
        if (created.is_none() || ctas.is_some()) && !unplaced && !views.is_empty() {
            let target = match &ast {
                Ast::Insert { table, .. }
                | Ast::Update { table, .. }
                | Ast::Delete { table, .. } => Some(handle_bytes(arena, *table)),
                Ast::Select(_) | Ast::With { .. } => None,
                _ if ctas.is_some() => None,
                _ => Some(&b""[..]),
            };
            let dml_on_view = target.is_some_and(|n| n.is_empty() || self.temp_view(n).is_some());
            if !dml_on_view
                && self.target_in_main(&ast, t, arena)
                && renames.is_empty()
                && let Some(out) = self.inline_temp_views(
                    &text,
                    t,
                    views.as_slice(),
                    ctes.as_slice(),
                    cuts.as_slice(),
                    (temp > views.len(), main > 0 || ctas.is_some()),
                    ctas.unwrap_or(0),
                    arena,
                )?
            {
                return Ok(Route::MainAs(out));
            }
        }
        // v0.16: a temp write fed by a SELECT reading main (INSERT
        // INTO temp.x SELECT ..., CREATE TEMP TABLE x AS SELECT ...).
        // TEMP views over main count as main's (v0.16 review fix: their
        // feed is written in as CTEs, `prepare_temp_fed`).
        let mut fed_main = main > 0;
        if !fed_main && (temp > 0 || create_temp) {
            let (mut order, mut refs) = (AVec::new(), AVec::new());
            for v in views.iter() {
                fed_main |= self
                    .temp_view_closure(v.as_slice(), &mut order, &mut refs, 0, arena)?
                    .1;
            }
        }
        if (temp > 0 || create_temp) && fed_main && !unplaced && renames.is_empty() {
            // `CREATE TEMP TABLE IF NOT EXISTS x AS ...` over an
            // existing `x` does nothing, reading nothing.
            if let Ast::CreateTable {
                name,
                if_not_exists: true,
                as_select: Some(_),
                ..
            } = &ast
                && create_temp
                && self.temp_has(handle_bytes(arena, *name), false)
            {
                let mut noop = copy_vec(b"CREATE TABLE IF NOT EXISTS ");
                noop.extend_from_slice(super::alter::quoted(handle_bytes(arena, *name)).as_slice());
                noop.extend_from_slice(b" AS SELECT 1");
                return Ok(Route::Temp(noop));
            }
            if let Some(f) = self.fed_route(&ast, &text, t, create_temp, arena)? {
                return Ok(Route::TempFed(Box::new(f)));
            }
        }
        #[cfg(feature = "vtab_db")]
        if create_temp {
            self.vt_check(&ast, arena)?;
        }
        let to_temp = create_temp || (temp > 0 && main == 0 && created.is_none());
        if !to_temp {
            if unplaced {
                return Err(Error::Unsupported);
            }
            // v0.16: a statement of the main database may read TEMP
            // tables (`plan_temp_source`) — a query, a write of a main
            // table, CREATE TABLE ... AS SELECT in main — but not
            // write one, nor read the temp schema table.
            if temp > 0
                && (!renames.is_empty()
                    || !self.target_in_main(&ast, t, arena)
                    || !matches!(
                        ast,
                        Ast::Select(_)
                            | Ast::With { .. }
                            | Ast::Insert { .. }
                            | Ast::Update { .. }
                            | Ast::Delete { .. }
                            | Ast::CreateTable { .. }
                    ))
            {
                return Err(Error::Unsupported);
            }
            return Ok(Route::Main);
        }
        // A TEMP view may read main tables (stored; read through
        // `inline_temp_views`).
        let temp_view = create_temp && matches!(ast, Ast::CreateView { .. });
        if (main > 0 && !temp_view) || unplaced {
            return Err(Error::Unsupported);
        }
        // A view's text is stored as written but for its name's
        // `temp.`, as on the pin (the temp database reads `temp.x`
        // and `sqlite_temp_schema` as its own).
        if temp_view {
            cuts.clear();
            if let Some(c) = created_cut {
                cuts.push(c);
            }
            renames.clear();
        }
        // The text the temp database runs: no `temp.`, and its
        // schema table under its own name.
        for &i in renames.iter() {
            if let Some(x) = t.get(i) {
                cuts.push((x.offset, x.offset));
            }
        }
        Ok(Route::Temp(apply_cuts(text.as_slice(), &mut cuts)))
    }

    /// Some TEMP view reads the main table `table` (directly or
    /// through other TEMP views). The pin's ALTER TABLE of a main
    /// table rewrites those views too, as hipp's does with
    /// `temp_triggers` (`alter::texts`); without it, it refuses
    /// (`Unsupported`), so the view never reads a table the ALTER
    /// renamed away.
    #[cfg(not(feature = "temp_triggers"))]
    pub(super) fn temp_views_read(&self, table: &[u8], arena: &Arena) -> bool {
        let Some(c) = self.temp.as_deref() else {
            return false;
        };
        c.catalog.views.iter().any(|v| {
            let name = copy_vec(handle_bytes(&c.catalog_arena, v.name));
            let ckpt = arena.checkpoint();
            let mut order = AVec::new();
            let mut refs = AVec::new();
            let r = self.temp_view_closure(name.as_slice(), &mut order, &mut refs, 0, arena);
            arena.rewind(ckpt);
            // A view hipp cannot read through counts as reading it.
            r.is_err() || refs.iter().any(|n| eq_ci(n.as_slice(), table))
        })
    }

    /// The temp database's view named so.
    pub(super) fn temp_view(&self, name: &[u8]) -> Option<&crate::schema::ViewDef> {
        let c = self.temp.as_deref()?;
        c.catalog.find_view(&c.catalog_arena, name)
    }

    /// `SELECT * FROM` the TEMP view `name` as main's statement, the
    /// view (and those it reads) written in as `inline_temp_views` does
    /// (v0.17, `pragma_tables`): what `PRAGMA table_info` describes.
    /// `None` when there is no such view, or when it reads nothing of
    /// main (the temp database plans it).
    #[cfg(feature = "pragma_tables")]
    pub(super) fn temp_view_select(
        &self,
        name: &[u8],
        arena: &Arena,
    ) -> Result<Option<crate::sql::SelectStmt>, S::Error> {
        if self.temp_view(name).is_none() {
            return Ok(None);
        }
        let (mut order, mut refs) = (AVec::new(), AVec::new());
        if !self
            .temp_view_closure(name, &mut order, &mut refs, 0, arena)?
            .1
        {
            return Ok(None);
        }
        let mut sql = copy_vec(b"WITH ");
        for (i, (_, cte)) in order.iter().enumerate() {
            if i > 0 {
                sql.extend_from_slice(b", ");
            }
            sql.extend_from_slice(cte.as_slice());
        }
        sql.extend_from_slice(b" SELECT * FROM ");
        sql.extend_from_slice(super::alter::quoted(name).as_slice());
        let ast = crate::sql::parse::<S::Error>(sql.as_slice(), arena, self.lim())?;
        match self.expand_ast(arena, &ast)?.unwrap_or(ast) {
            Ast::Select(s) => Ok(Some(s)),
            _ => Err(Error::Unsupported),
        }
    }

    /// Whether the TEMP view `name` reads another database, directly
    /// or through other views.
    #[cfg(feature = "attach")]
    pub(super) fn temp_view_reads_main(
        &self,
        name: &[u8],
        arena: &Arena,
    ) -> Result<bool, S::Error> {
        let (mut order, mut refs) = (AVec::new(), AVec::new());
        Ok(self
            .temp_view_closure(name, &mut order, &mut refs, 0, arena)?
            .1)
    }

    /// Add the TEMP view `name` and the TEMP views it reads to
    /// `order` (each after the ones it reads), with its text as a
    /// common table expression, and the names they read to `refs`.
    /// Whether they read (a temp table, main objects).
    fn temp_view_closure(
        &self,
        name: &[u8],
        order: &mut AVec<(AVec<u8>, AVec<u8>)>,
        refs: &mut AVec<AVec<u8>>,
        depth: usize,
        arena: &Arena,
    ) -> Result<(bool, bool), S::Error> {
        if order.iter().any(|(n, _)| eq_ci(n.as_slice(), name)) {
            return Ok((false, false));
        }
        let (Some(v), Some(c)) = (self.temp_view(name), self.temp.as_deref()) else {
            return Err(Error::Unsupported);
        };
        if depth >= 32 {
            return Err(Error::Unsupported);
        }
        let sql = copy_vec(handle_bytes(&c.catalog_arena, v.sql));
        let sql = sql.as_slice();
        let (
            Ast::CreateView {
                name: vh, select, ..
            },
            toks,
        ) = crate::sql::parser::parse_with_tokens::<S::Error>(sql, arena, self.lim())?
        else {
            return Err(Error::Unsupported);
        };
        let t = toks.as_slice();
        let Some((cols_from, cols_to, body)) = view_head(t, vh, arena) else {
            return Err(Error::Unsupported);
        };
        let mut names = AVec::new();
        let mut ctes = AVec::new();
        select_names(&select, &mut names, &mut ctes);
        let (mut reads_temp, mut reads_main) = (false, false);
        for (at, (h, kind)) in names.iter().enumerate() {
            let n = handle_bytes(arena, *h);
            if *kind == Kind::Func || ic_fn(n) || prag_fn(n) {
                reads_main |= prag_fn(n) || self.func_reads_main(t, tok_index(t, *h), n, arena);
                continue;
            }
            if *kind == Kind::Qual {
                continue;
            }
            let q = tok_index(t, *h).and_then(|i| qualifier(t, i, arena));
            if q.is_none() && is_cte(ctes.as_slice(), at, n, arena) {
                continue;
            }
            // (`aux.t`, whatever TEMP objects are named `t`.)
            #[cfg(feature = "attach")]
            if q.is_none()
                && tok_index(t, *h).is_some_and(|i| super::attach::schema_tok(t, i).is_some())
            {
                reads_main = true;
                continue;
            }
            refs.push(copy_vec(n));
            match q {
                Some(false) => reads_main = true,
                _ if is_temp_schema_name(n) => reads_temp = true,
                _ if self.temp_view(n).is_some() => {
                    let (a, b) = self.temp_view_closure(n, order, refs, depth + 1, arena)?;
                    reads_temp |= a;
                    reads_main |= b;
                }
                Some(true) => reads_temp = true,
                None if self.temp_has(n, false) => reads_temp = true,
                None => reads_main = true,
            }
        }
        // `"name"(columns) AS (body)`; the body may end in a `--`
        // comment.
        let mut cte = super::alter::quoted(name);
        cte.extend_from_slice(sql.get(cols_from..cols_to).unwrap_or_default());
        cte.extend_from_slice(b"AS (");
        cte.extend_from_slice(sql.get(body..).unwrap_or_default());
        cte.extend_from_slice(b"\n)");
        order.push((copy_vec(name), cte));
        Ok((reads_temp, reads_main))
    }

    /// A statement reading TEMP `views` (and other temp objects,
    /// `temp`, and main objects, `main`)
    /// as main's text, the views (and those they read) written in
    /// as common table expressions before its own — when something
    /// reads main and none of them reads a temp table (refused when
    /// both). `None` when nothing reads main (the temp database
    /// runs it). `cuts` are its `temp.` qualifiers.
    #[allow(clippy::too_many_arguments)]
    fn inline_temp_views(
        &self,
        text: &AVec<u8>,
        t: &[Token],
        views: &[AVec<u8>],
        ctes: &[Cte],
        cuts: &[(usize, usize)],
        (temp, main): (bool, bool),
        start: usize,
        arena: &Arena,
    ) -> Result<Option<AVec<u8>>, S::Error> {
        let mut order = AVec::new();
        let mut refs = AVec::new();
        let _ = temp;
        let mut reads_main = main;
        for v in views {
            let (_, b) = self.temp_view_closure(v.as_slice(), &mut order, &mut refs, 0, arena)?;
            reads_main |= b;
        }
        // Temp objects only: the temp database runs it (v0.16: with
        // main ones too, main runs it, reading the temp tables there).
        if !reads_main {
            return Ok(None);
        }
        // A CTE of the statement's own named like a view or a name
        // a view reads would take its place there.
        let clash = ctes.iter().any(|c| {
            let c = handle_bytes(arena, c.name);
            order.iter().any(|(n, _)| eq_ci(n.as_slice(), c))
                || refs.iter().any(|r| eq_ci(r.as_slice(), c))
        });
        if clash {
            return Err(Error::Unsupported);
        }
        // The query starts at token `start` (after `CREATE TABLE x AS`
        // for CREATE TABLE ... AS SELECT; v0.16 review fix): the WITH
        // list goes in there, after the text before it as written.
        let head = t.get(start).map_or(0, |x| x.offset);
        if cuts.iter().any(|c| c.0 < head) {
            return Err(Error::Unsupported);
        }
        let mut cuts_v: AVec<(usize, usize)> = AVec::new();
        for &c in cuts {
            cuts_v.push((c.0.saturating_sub(head), c.1.saturating_sub(head)));
        }
        let body = apply_cuts(text.as_slice().get(head..).unwrap_or_default(), &mut cuts_v);
        let word = |i: usize, w: &[u8]| matches!(t.get(start + i).map(|x| x.tok), Some(Tok::Ident(h, false)) if eq_ci(handle_bytes(arena, h), w));
        let mut out = copy_vec(text.as_slice().get(..head).unwrap_or_default());
        out.extend_from_slice(b"WITH ");
        // The statement's own WITH [RECURSIVE] continues the list.
        let rest = if word(0, b"WITH") {
            let k = if word(1, b"RECURSIVE") {
                out.extend_from_slice(b"RECURSIVE ");
                2
            } else {
                1
            };
            let Some(at) = t.get(start + k).map(|x| x.offset.saturating_sub(head)) else {
                return Err(Error::Unsupported);
            };
            Some(at)
        } else {
            None
        };
        for (i, (_, cte)) in order.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(b", ");
            }
            out.extend_from_slice(cte.as_slice());
        }
        match rest {
            Some(at) => {
                out.extend_from_slice(b", ");
                out.extend_from_slice(body.as_slice().get(at..).unwrap_or_default());
            }
            None => {
                out.push(b' ');
                out.extend_from_slice(body.as_slice());
            }
        }
        Ok(Some(out))
    }

    /// The main database may have an object (`index`: an index)
    /// named so: one in its catalog, or a name the planner resolves
    /// itself (`sqlite_*` tables, `pragma_*` functions).
    pub(super) fn main_has(&self, name: &[u8], index: bool) -> bool {
        let ca = &self.catalog_arena;
        let pre = |p: &[u8]| name.get(..p.len()).is_some_and(|h| eq_ci(h, p));
        pre(b"sqlite_")
            || pre(b"pragma_")
            || if index {
                self.catalog.find_index(ca, name).is_some()
            } else {
                self.catalog.taken(ca, name) == Some(false)
            }
    }

    /// The table-valued function `n` (its name token `i`) is main's
    /// (v0.17 review fix: a TEMP write or a query over temp tables
    /// reading `dbstat` failed, and one reading a pragma function
    /// that names a main table read nothing): `dbstat`, or a pragma
    /// function but for one whose lone argument names a temp object
    /// (the pin looks in temp first; the temp database answers it).
    fn func_reads_main(&self, t: &[Token], i: Option<usize>, n: &[u8], arena: &Arena) -> bool {
        let temp_arg = || {
            i.is_some_and(|i| {
                matches!(
                    (t.get(i + 2).map(|x| x.tok), t.get(i + 3).map(|x| x.tok)),
                    (Some(Tok::Text(h)), Some(Tok::RParen)) if self.temp_taken(handle_bytes(arena, h))
                )
            })
        };
        eponymous(n)
            || ic_fn(n)
            || (n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_")) && !temp_arg())
    }

    /// Whether a write statement's target (an INSERT / UPDATE /
    /// DELETE table, a CREATE TABLE's new table) is a main table, or
    /// the statement writes none (v0.16): `main.x`, or an unqualified
    /// name the temp database does not have.
    fn target_in_main(&self, ast: &Ast, t: &[Token], arena: &Arena) -> bool {
        let Some(target) = target_of(ast) else {
            return true;
        };
        match tok_index(t, target).and_then(|i| qualifier(t, i, arena)) {
            Some(q) => !q,
            None => !self.temp_has(handle_bytes(arena, target), false),
        }
    }

    /// The temp database has an object (`index`: an index) named so.
    pub(super) fn temp_has(&self, name: &[u8], index: bool) -> bool {
        self.temp.as_ref().is_some_and(|c| {
            let ca = &c.catalog_arena;
            if index {
                c.catalog.find_index(ca, name).is_some()
            } else {
                c.catalog.taken(ca, name) == Some(false)
            }
        })
    }

    /// The table or view of another database a TEMP trigger is
    /// created on (v0.17, #57 / #96): its database
    /// (`Connection::db_id`) and whether it is a view. `tq` is its
    /// `temp.` / `main.` qualifier, `other` any other one.
    #[cfg(feature = "temp_triggers")]
    fn foreign_trigger_table(
        &self,
        tn: &[u8],
        tq: Option<bool>,
        other: Option<&[u8]>,
        arena: &Arena,
    ) -> Result<(u32, bool), S::Error> {
        let find = |c: &Connection<S>| {
            let ca = &c.catalog_arena;
            if c.catalog.find(ca, tn).is_some() {
                Some((c.db_id, false))
            } else {
                c.catalog.find_view(ca, tn).map(|_| (c.db_id, true))
            }
        };
        let system = || super::trigger::on_system(arena);
        let q = match (tq, other) {
            (Some(_), _) => Some(&b"main"[..]),
            (None, q) => q,
        };
        // (An attached table is searched for after main's.)
        let main = other.is_none().then_some(self);
        for c in main.into_iter().chain(
            self.attached
                .iter()
                .filter(|a| q.is_none_or(|q| eq_ci(q, a.name.as_slice())))
                .map(|a| &*a.conn),
        ) {
            if let Some(f) = find(c) {
                return Ok(f);
            }
            if Catalog::is_schema_name(tn) {
                return Err(system());
            }
        }
        #[cfg(all(feature = "error_text", feature = "vtab"))]
        if self.eponymous_name(tn).is_some() {
            return Err(crate::error::says!(
                arena,
                VtabNotIndexable,
                "cannot create triggers on virtual tables"
            ));
        }
        let mut parts: AVec<&[u8]> = AVec::new();
        parts.push(b"no such table: ");
        if let Some(q) = q {
            parts.push(q);
            parts.push(b".");
        }
        parts.push(tn);
        Err(crate::error::named(
            arena,
            SchemaKind::UnknownTable,
            parts.as_slice(),
        ))
    }

    /// The temp database has an object (a table, view or index) named
    /// so.
    pub(super) fn temp_taken(&self, name: &[u8]) -> bool {
        self.temp
            .as_ref()
            .is_some_and(|c| c.catalog.taken(&c.catalog_arena, name).is_some())
    }

    /// The temp database, created (and brought into the open
    /// transaction and savepoints) on first use, with the
    /// connection's settings (`sync_temp`).
    pub(super) async fn temp_conn(&mut self) -> Result<&mut Connection<MemStorage>, S::Error> {
        if self.temp.is_none() {
            let mut cfg = self.cfg.clone();
            cfg.vacuum_into = None;
            let open: Boxed<'_, Result<Connection<MemStorage>, MemError>> =
                Box::pin(Connection::open(MemStorage::new(), cfg));
            let mut c = open.await.map_err(mem_err)?;
            c.is_temp = true;
            // Its errors surface as this connection's (v0.17, #54).
            c.env.notes = self.env.notes.clone();
            #[cfg(feature = "pragma_settings")]
            {
                c.env.flags = self.env.flags.clone();
            }
            // The TEMP database stores text as main does (v0.16,
            // `utf16`).
            #[cfg(feature = "utf16")]
            c.set_text_enc(self.pager.text_enc());
            // Replay the open transaction.
            let mut script: AVec<AVec<u8>> = AVec::new();
            if self.explicit_txn {
                let marks = self.pager.sp_marks();
                if !marks.as_slice().first().is_some_and(|m| m.1) {
                    script.push(copy_vec(b"BEGIN"));
                }
                for (name, _) in marks.iter() {
                    if let Some(n) = name {
                        let mut s = copy_vec(b"SAVEPOINT ");
                        s.extend_from_slice(super::alter::quoted(n.as_slice()).as_slice());
                        script.push(s);
                    }
                }
            }
            for s in script.iter() {
                run_on(&mut c, s.as_slice()).await.map_err(mem_err)?;
            }
            self.temp = Some(Box::new(c));
        }
        self.sync_temp();
        match self.temp.as_deref_mut() {
            Some(c) => Ok(c),
            None => Err(Error::Unsupported),
        }
    }

    /// Give the temp database the connection's settings: the
    /// connection-wide pragmas (`Prag::connection_wide`) hold for
    /// both databases on the pin, wherever they were set.
    pub(super) fn sync_temp(&mut self) {
        let (p, like) = (&self.prag, self.env.case_like.get());
        if let Some(c) = self.temp.as_deref_mut() {
            c.prag.foreign_keys = p.foreign_keys;
            c.prag.recursive_triggers = p.recursive_triggers;
            c.prag.ignore_checks = p.ignore_checks;
            #[cfg(feature = "vtab_db")]
            {
                c.prag.writable_schema = p.writable_schema;
            }
            c.prag.busy_timeout = p.busy_timeout;
            c.prag.like_redefined = p.like_redefined;
            c.env.case_like.set(like);
            // (v0.17) `query_only` holds there too.
            c.prag.query_only = p.query_only;
            c.pager.query_only = p.query_only;
            // The encoding is the connection's: main's, chosen while
            // the TEMP schema is still unwritten (v0.16, `utf16`).
            #[cfg(feature = "utf16")]
            if c.pager.text_enc() != self.pager.text_enc() {
                c.set_text_enc(self.pager.text_enc());
            }
        }
    }

    /// Apply a transaction statement that succeeded on the main
    /// database to the temp database too.
    pub(super) async fn mirror_temp(&mut self, sql: &[u8]) {
        if let Some(c) = self.temp.as_deref_mut() {
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            let mut tally = super::vtab_db::Tally::new(&self.env);
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            tally.enter(&c.env);
            let _ = run_on(c, sql).await;
            #[cfg(all(feature = "vtab_db", feature = "fts5"))]
            {
                tally.leave(&c.env);
                tally.apply(&self.env);
            }
        }
    }
}

/// The rows of a table read from another database: values (defaults
/// materialised, VIRTUAL columns computed, REAL forced) and rowids.
pub(super) type Rows = AVec<(AVec<OwnedValue>, Option<i64>)>;

/// Every row of table `name` of `c`, as a query reads them (rowid
/// order; defaults materialised, VIRTUAL columns computed, REAL
/// columns forced).
pub(super) async fn table_rows<T: Storage>(
    c: &mut Connection<T>,
    name: &[u8],
) -> Result<Rows, T::Error> {
    let arena =
        Arena::new(Scope::Statement, c.cfg.stmt_init, c.cfg.stmt_max).with_functions(&c.env.notes);
    let ca = &c.catalog_arena;
    let Some(t) = c.catalog.find_readable(ca, name) else {
        return Err(Error::Schema {
            kind: SchemaKind::UnknownTable,
        });
    };
    let t = t.usable::<T::Error>()?;
    // A WITHOUT ROWID table comes in key order, under handles that
    // are no rowids.
    let (root, ncols, rowid_alias, has_rowid) =
        (t.root, t.columns.len(), t.rowid_alias, t.has_rowid());
    let mut affs = AVec::new();
    let mut defaults = AVec::new();
    for col in t.columns.iter() {
        affs.push(col.affinity);
        defaults.push(super::read_default(ca, col));
    }
    let gcols = if t.has_generated() {
        c.table_rules(&arena, t)?.and_then(|r| r.gcols)
    } else {
        None
    };
    let mut rows = AVec::new();
    let mut cursor = crate::btree::ScanCursor::new(root);
    let mut buf = AVec::new();
    while let Some(rowid) = cursor.next_row_into(&mut c.pager, &mut buf).await? {
        let virt = gcols.as_ref().map(|g| g.virt.as_slice());
        let mut rec =
            crate::rules::decode_rec::<T::Error>(buf.as_slice(), ncols, defaults.as_slice(), virt)?;
        if let Some(g) = &gcols {
            g.fill::<T::Error>(rec.as_mut_slice(), rowid, true)?;
        }
        let rd = crate::rules::eval_row(rowid_alias, affs.as_slice(), rec.as_slice(), rowid);
        rows.push((rd.vals, has_rowid.then_some(rowid)));
    }
    Ok(rows)
}

/// The result width of `text` prepared on the temp database, as a
/// statement of the trigger program `nest`.
#[cfg(feature = "temp_triggers")]
pub(super) async fn width_of(
    c: &mut Connection<MemStorage>,
    text: &str,
    nest: Option<super::trigger::xdb::Nest>,
) -> Result<usize, MemError> {
    let e = nest.map(|n| super::trigger::xdb::xdb_enter(c, n, None));
    let prep: Boxed<'_, Result<Statement<'_, MemStorage>, MemError>> = Box::pin(c.prepare(text));
    let width = prep.await.map(|st| st.column_count());
    if let Some(e) = e {
        super::trigger::xdb::xdb_leave(c, e);
    }
    width
}

/// Run one statement on `c`, the temp or an attached database, to
/// completion.
pub(super) async fn run_on<T: Storage>(c: &mut Connection<T>, sql: &[u8]) -> Result<(), T::Error> {
    let Ok(text) = core::str::from_utf8(sql) else {
        return Err(Error::Unsupported);
    };
    let prep: Boxed<'_, Result<Statement<'_, T>, T::Error>> = Box::pin(c.prepare(text));
    let mut st = prep.await?;
    loop {
        let step: Boxed<'_, Result<Step, T::Error>> = Box::pin(st.step());
        if step.await? == Step::Done {
            return Ok(());
        }
    }
}

/// A statement of the temp database, as `Statement::step_temp` runs
/// it.
struct TempRun {
    text: AVec<u8>,
    /// A CREATE TABLE ... AS's CREATE TABLE, run first.
    create: Option<AVec<u8>>,
    /// The rows an INSERT reading main is fed, and `TempFeed::flex`.
    fed: Option<AVec<AVec<OwnedValue>>>,
    flex: AVec<bool>,
    /// `Statement::kept`, of a whole table copied from main.
    kept: AVec<i64>,
    /// `FkState::free`.
    #[cfg(feature = "foreign_keys")]
    free: bool,
    #[cfg(feature = "params")]
    binds: AVec<OwnedValue>,
}

/// What it left: its rows and rowids, the connection's
/// `last_insert_rowid()` / `changes()`, the changes it added, and
/// whether it ended the database's transaction.
#[derive(Default)]
pub(super) struct Ran {
    pub(super) rows: AVec<AVec<OwnedValue>>,
    pub(super) rowids: AVec<Option<i64>>,
    pub(super) last: i64,
    pub(super) changes: i64,
    pub(super) added: i64,
    pub(super) ended: bool,
}

/// Run `t` to its end on the temp database, from the main
/// connection's `last` / `changes`.
#[cfg(feature = "temp_triggers")]
async fn run_fed(
    c: &mut Connection<MemStorage>,
    t: TempRun,
    counts: (i64, i64, i64),
) -> (Ran, Result<(), MemError>) {
    let mut out = Ran::default();
    let in_txn = give_counts(c, counts);
    let r = run_fed_steps(c, &t, &mut out).await;
    take_counts(c, &mut out, in_txn, counts.2);
    (out, r)
}

/// The main connection's counts, given to the temp database for a
/// statement; whether a transaction is open there.
pub(super) fn give_counts<T: Storage>(
    c: &Connection<T>,
    (last, changes, total): (i64, i64, i64),
) -> bool {
    c.env.last_rowid.set(last);
    c.env.changes.set(changes);
    // (A program or expression there reads the connection's count.)
    c.env.total_changes.set(total);
    c.explicit_txn
}

/// The counts the statement left there.
pub(super) fn take_counts<T: Storage>(c: &Connection<T>, out: &mut Ran, in_txn: bool, total: i64) {
    out.last = c.env.last_rowid.get();
    out.changes = c.env.changes.get();
    out.added = c.env.total_changes.get().saturating_sub(total);
    out.ended = in_txn && !c.explicit_txn;
}

impl<S: Storage> Statement<'_, S> {
    /// Take over what a statement run on the temp or an attached
    /// database left: its counters (`total_changes()` was `total`
    /// before it), the end of its transaction, its rows and its error.
    /// `top`: it ends a transaction that spans databases (`cross_end`).
    pub(super) async fn end_routed(
        &mut self,
        ran: &mut Ran,
        r: Result<(), S::Error>,
        top: Option<bool>,
        (last, total): (i64, i64),
    ) -> Result<(), S::Error> {
        let env = &self.conn.env;
        env.last_rowid.set(ran.last);
        env.changes.set(ran.changes);
        env.total_changes.set(total.saturating_add(ran.added));
        #[cfg(all(feature = "vtab_db", feature = "fts5"))]
        self.conn.fts_spread(Some(last)).await?;
        #[cfg(not(all(feature = "vtab_db", feature = "fts5")))]
        let _ = last;
        // A failure that ended that database's transaction (OR
        // ROLLBACK, an I/O-class error) ends every database's.
        if r.is_err() && ran.ended && self.conn.explicit_txn {
            let _ = self.conn.pager.rollback().await;
            self.conn.explicit_txn = false;
            #[cfg(feature = "attach")]
            {
                self.conn.mirror_temp(b"ROLLBACK").await;
                self.conn.mirror_att(b"ROLLBACK").await;
            }
        }
        #[cfg(feature = "temp_triggers")]
        let r = match top {
            Some(keep) => self.cross_end(r, keep).await,
            None => r,
        };
        #[cfg(not(feature = "temp_triggers"))]
        let _ = top;
        // The rows it gave before an error are served first, as on its
        // own database: a RETURNING write that failed at its end (a
        // deferred foreign key), `PRAGMA aux.integrity_check` over a
        // corrupt page.
        if let Err(e) = r {
            if ran.rows.is_empty() {
                return Err(e);
            }
            #[cfg(feature = "temp_triggers")]
            self.conn.xdb_end(false).await?;
            self.deferred = Some(e);
        }
        self.query_rows = core::mem::take(&mut ran.rows);
        self.query_rowids = core::mem::take(&mut ran.rowids);
        self.query_loaded = true;
        self.query_pos = 0;
        Ok(())
    }
}

/// Run `st` to its end with the bindings `binds`, its rows to `out`
/// (not those of a CTAS, `create`: its only row is the count of
/// `PRAGMA count_changes`).
pub(super) async fn run_out<T: Storage>(
    st: &mut Statement<'_, T>,
    binds: &[OwnedValue],
    out: &mut Ran,
    create: bool,
) -> Result<(), T::Error> {
    #[cfg(feature = "params")]
    for (i, v) in binds.iter().enumerate() {
        st.bind_value(i + 1, v.as_value())?;
    }
    #[cfg(not(feature = "params"))]
    let _ = binds;
    loop {
        let step: Boxed<'_, Result<Step, T::Error>> = Box::pin(st.step());
        match step.await {
            Ok(Step::Done) => return Ok(()),
            Ok(_) if create => continue,
            Ok(_) => {}
            Err(e) => {
                #[cfg(feature = "temp_triggers")]
                st.note_program_failure(&e);
                return Err(e);
            }
        }
        out.rows.push(st.current.clone());
        out.rowids.push(st.current_rowid);
    }
}

async fn run_fed_steps(
    c: &mut Connection<MemStorage>,
    t: &TempRun,
    out: &mut Ran,
) -> Result<(), MemError> {
    let TempRun {
        text,
        create,
        fed,
        flex,
        kept,
        ..
    } = t;
    #[cfg(feature = "params")]
    let binds = &t.binds;
    let Ok(text) = core::str::from_utf8(text.as_slice()) else {
        return Err(Error::Unsupported);
    };
    if let Some(ct) = create {
        run_on(c, ct.as_slice()).await?;
    }
    #[cfg(feature = "foreign_keys")]
    {
        c.fk.free = t.free;
    }
    let prep: Boxed<'_, Result<Statement<'_, MemStorage>, MemError>> = Box::pin(c.prepare(text));
    let mut st = prep.await?;
    if let (
        Some(rows),
        Plan::Insert {
            rows_v,
            rows_r,
            select,
            cols,
            ..
        },
    ) = (fed, &mut st.plan)
    {
        st.kept = kept.clone();
        *rows_v = rows.clone();
        *rows_r = None;
        *select = None;
        // A FLEXNUM column keeps a REAL, and gives anything
        // else NUMERIC affinity, here (v0.17: the temp
        // INSERT's NUMERIC column made `2.0` the integer 2).
        for (i, c) in cols.as_mut_slice().iter_mut().enumerate() {
            if flex.as_slice().get(i) == Some(&true) {
                for r in rows_v.as_mut_slice().iter_mut() {
                    if let Some(v) = r.as_mut_slice().get_mut(i)
                        && !matches!(v, OwnedValue::Real(_))
                    {
                        let x = core::mem::replace(v, OwnedValue::Null);
                        *v = crate::record::apply_affinity(x, c.affinity);
                    }
                }
                c.affinity = crate::record::Affinity::Blob;
            }
        }
    }
    #[cfg(not(feature = "params"))]
    let binds: &AVec<OwnedValue> = &AVec::new();
    run_out(&mut st, binds.as_slice(), out, create.is_some()).await
}

impl<'c, S: Storage> Statement<'c, S> {
    /// Run a statement routed to the temp database (see the module
    /// docs): all of it at the first step, its rows kept to serve.
    pub(super) async fn step_temp(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        if !self.query_loaded {
            let Plan::Temp { sql, feed, .. } = &self.plan else {
                return Err(Error::Unsupported);
            };
            let sql = sql.clone();
            // A temp write reading main (v0.16): its rows first, read
            // here; a CTAS's table is created before they go in, and
            // it changes no counter (as on the pin).
            let mut kept = AVec::new();
            #[cfg(feature = "foreign_keys")]
            let mut free = false;
            let (fed, create, flex) = match feed {
                Some(f) => {
                    let (select, create, flex) =
                        (f.select.clone(), f.create.clone(), f.flex.clone());
                    #[cfg(feature = "indexes")]
                    let whole = f
                        .whole
                        .as_ref()
                        .and_then(|w| self.conn.kept_feed(w, &select));
                    #[cfg(feature = "foreign_keys")]
                    {
                        free = matches!(whole, Some((_, _, Rowwise::Free)));
                    }
                    #[cfg(feature = "indexes")]
                    let whole = whole
                        .filter(|w| w.2 == Rowwise::Keep)
                        .map(|(db, name, _)| (db, name));
                    #[cfg(not(feature = "indexes"))]
                    let whole: Option<(u8, AVec<u8>)> = None;
                    let rows = if let Some((db, name)) = whole {
                        #[cfg(feature = "attach")]
                        let rows = self.conn.ext_rows(db, name.as_slice()).await?;
                        #[cfg(not(feature = "attach"))]
                        let rows = {
                            let _ = db;
                            let f: Boxed<'_, Result<Rows, S::Error>> =
                                Box::pin(table_rows(self.conn, name.as_slice()));
                            f.await?
                        };
                        kept = rows.iter().rev().filter_map(|(_, r)| *r).collect();
                        rows.into_iter().map(|(v, _)| v).collect()
                    } else {
                        self.exec_subplan(&select, &RowData::empty()).await?
                    };
                    (Some(rows), create, flex)
                }
                None => (None, None, AVec::new()),
            };
            #[cfg(feature = "params")]
            let binds = self.binds.values.clone();
            let env = &self.conn.env;
            let (last, changes, total) = (
                env.last_rowid.get(),
                env.changes.get(),
                env.total_changes.get(),
            );
            let t = TempRun {
                text: sql,
                create,
                fed,
                flex,
                kept,
                #[cfg(feature = "foreign_keys")]
                free,
                #[cfg(feature = "params")]
                binds,
            };
            let creates = t.create.is_some();
            self.conn.temp_conn().await?;
            // Another database's table a CREATE TRIGGER here is on.
            #[cfg(feature = "temp_triggers")]
            let env = self
                .conn
                .is_alter(t.text.as_slice())
                .then(|| self.conn.alter_env())
                .flatten();
            #[cfg(feature = "temp_triggers")]
            if let (Plan::Temp { on, .. }, Some(c)) = (&self.plan, self.conn.temp.as_deref_mut()) {
                c.trig.create_on.set(*on);
                // What an ALTER TABLE's TEMP texts may name (#97).
                c.trig.env = env;
            }
            // A TEMP trigger's statement joins the firing statement's
            // transaction here (v0.17, #57); so does a write whose
            // triggers reach other databases (#96: `trigger::xdb`).
            #[cfg(feature = "temp_triggers")]
            let ((mut ran, r), top) = {
                let word = if creates { AVec::new() } else { t.text.clone() };
                let f: Boxed<'_, _> = Box::pin(super::trigger::xdb::temp_run(
                    self.conn,
                    word.as_slice(),
                    super::far::Link::default(),
                    move |c| Box::pin(run_fed(c, t, (last, changes, total))),
                ));
                f.await?
            };
            #[cfg(not(feature = "temp_triggers"))]
            let (mut ran, r) = {
                let Some(c) = self.conn.temp.as_deref_mut() else {
                    return Err(Error::Unsupported);
                };
                let mut ran = Ran::default();
                let in_txn = give_counts(c, (last, changes, total));
                let r = run_fed_steps(c, &t, &mut ran).await;
                take_counts(c, &mut ran, in_txn, total);
                (ran, r.map_err(mem_err))
            };
            if creates {
                (ran.last, ran.changes, ran.added) = (last, changes, 0);
            }
            #[cfg(not(feature = "temp_triggers"))]
            let top = None;
            self.end_routed(&mut ran, r, top, (last, total)).await?;
        }
        match self.loaded_row() {
            Step::Done => self.deferred.take().map_or(Ok(Step::Done), Err),
            row => Ok(row),
        }
    }
}

impl<S: Storage> Connection<S> {
    /// A FROM source naming a TEMP table, read by a statement of the
    /// main database (v0.16): its columns as the temp catalog has
    /// them, its rows read from the temp database when the statement
    /// runs (`Statement::scan_temp`). The rows come in rowid order
    /// (no index access path: a temp index is not planned here).
    pub(super) fn plan_temp_source(
        &self,
        s: &crate::sql::FromSource,
        tc: &Connection<MemStorage>,
        t: &crate::schema::TableDef,
        arena: &Arena,
        descs: &mut AVec<crate::query::SourceDesc>,
        plans: &mut AVec<super::SourcePlan>,
    ) -> Result<usize, S::Error> {
        let ca = &tc.catalog_arena;
        let t = t.usable::<MemError>().map_err(mem_err)?;
        // `INDEXED BY` is checked against the temp table's indexes
        // (and, v0.17 with `attach`, followed: `Connection::owner`).
        #[cfg_attr(
            not(all(feature = "attach", feature = "expr_index")),
            allow(unused_variables)
        )]
        let hint = tc.index_hint(arena, t, s.indexed).map_err(mem_err)?;
        let mut cols = AVec::new();
        let mut affs = AVec::new();
        let mut defaults = AVec::new();
        for c in t.columns.iter() {
            cols.push((copy_vec(handle_bytes(ca, c.name)), c.affinity));
            affs.push(c.affinity);
            defaults.push(super::read_default(ca, c));
        }
        let qual = match s.alias {
            Some(a) => copy_vec(handle_bytes(arena, a)),
            None => copy_vec(handle_bytes(arena, s.table)),
        };
        let mut desc = crate::query::SourceDesc::new(qual, cols, t.rowid_alias, t.has_rowid());
        desc.kind = s.kind;
        desc.colls = super::table_colls(t);
        desc.db = 2;
        descs.push(desc);
        let gcols = if t.has_generated() {
            tc.table_rules(arena, t)
                .map_err(mem_err)?
                .and_then(|r| r.gcols)
                .map(Box::new)
        } else {
            None
        };
        plans.push(super::SourcePlan {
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
            rec: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf: 0,
            #[cfg(any(feature = "json", feature = "vtab"))]
            tvf_dead: AVec::new(),
            #[cfg(feature = "vtab")]
            vt: None,
            #[cfg(feature = "expr_index")]
            access: None,
            #[cfg(all(feature = "attach", feature = "expr_index"))]
            hint,
            #[cfg(all(not(feature = "attach"), feature = "expr_index"))]
            hint: crate::query::Hint::Any,
            temp: true,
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
        Ok(t.columns.len())
    }
}

impl<S: Storage> Statement<'_, S> {
    /// The rows of a TEMP table source of a main statement (v0.16;
    /// `Connection::plan_temp_source`), read from the temp database
    /// in rowid order as a query reads them (defaults materialised,
    /// VIRTUAL columns computed, REAL columns forced).
    pub(super) async fn scan_temp(
        &mut self,
        sp: &super::SourcePlan,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // Another database's table (v0.16, `attach`).
        #[cfg(feature = "attach")]
        if sp.ext != 0 {
            return self.scan_ext(sp).await;
        }
        let Some(tc) = self.conn.temp.as_deref_mut() else {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            });
        };
        // The table must still be there as planned (a statement
        // prepared before a temp DROP / re-CREATE is not read from a
        // freed page).
        if !tc
            .catalog
            .tables
            .iter()
            .any(|t| t.root == sp.root && t.columns.len() == sp.ncols)
        {
            return Err(Error::Schema {
                kind: SchemaKind::UnknownTable,
            });
        }
        let mut rows = AVec::new();
        let mut cursor = crate::btree::ScanCursor::new(sp.root);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor
            .next_row_into(&mut tc.pager, &mut buf)
            .await
            .map_err(mem_err)?
        {
            let virt = sp.gcols.as_ref().map(|g| g.virt.as_slice());
            let mut rec = crate::rules::decode_rec::<S::Error>(
                buf.as_slice(),
                sp.ncols,
                sp.defaults.as_slice(),
                virt,
            )?;
            if let Some(g) = &sp.gcols {
                g.fill::<S::Error>(rec.as_mut_slice(), rowid, true)?;
            }
            let rd =
                crate::rules::eval_row(sp.rowid_alias, sp.affs.as_slice(), rec.as_slice(), rowid);
            rows.push((rd.vals, Some(rowid)));
        }
        Ok(rows)
    }
}

impl<S: Storage> Connection<S> {
    /// The two halves of a temp write that reads main (v0.16), or
    /// `None` when the statement is not one: an `INSERT [OR ...] INTO
    /// <temp table> [(cols)] SELECT ...` with no upsert, RETURNING or
    /// leading WITH, or a `CREATE TEMP TABLE x AS SELECT ...`. The
    /// SELECT is the text after the target (its own WITH included);
    /// the temp half is the INSERT with a `VALUES` row in its place.
    pub(super) fn fed_route(
        &self,
        ast: &Ast,
        text: &AVec<u8>,
        t: &[Token],
        create_temp: bool,
        arena: &Arena,
    ) -> Result<Option<FedRoute>, S::Error> {
        let src = text.as_slice();
        match ast {
            Ast::Insert {
                table,
                columns,
                select: Some(_),
                upsert: None,
                returning,
                ..
            } if returning.is_empty() && !self.target_in_main(ast, t, arena) => {
                // With parameters it runs on the temp database, handed
                // the tables it reads (`route_attach`; v0.17, #99).
                #[cfg(all(feature = "attach", feature = "params"))]
                if has_params(t) {
                    return Ok(None);
                }
                let Some(ti) = tok_index(t, *table) else {
                    return Ok(None);
                };
                // (A view's INSTEAD OF triggers take no fed rows.)
                if self.temp_view(handle_bytes(arena, *table)).is_some() {
                    return Ok(None);
                }
                let mut k = ti + 1;
                if matches!(t.get(k).map(|x| x.tok), Some(Tok::LParen)) {
                    while k < t.len() && !matches!(t.get(k).map(|x| x.tok), Some(Tok::RParen)) {
                        k += 1;
                    }
                    k += 1;
                }
                let Some(at) = t.get(k).map(|x| x.offset) else {
                    return Ok(None);
                };
                let width = match columns {
                    Some(c) => c.len(),
                    None => {
                        let Some(tc) = self.temp.as_deref() else {
                            return Ok(None);
                        };
                        let ca = &tc.catalog_arena;
                        let Some(tt) = tc.catalog.find(ca, handle_bytes(arena, *table)) else {
                            return Ok(None);
                        };
                        tt.columns.iter().filter(|c| c.gen_expr.is_none()).count()
                    }
                };
                let mut cuts = AVec::new();
                if qualifier(t, ti, arena) == Some(true)
                    && let Some(c) = qual_cut(t, ti)
                {
                    cuts.push(c);
                }
                let head = src.get(..at).unwrap_or_default();
                let mut insert = apply_cuts(head, &mut cuts);
                // (Two rows: the foreign-key checks tell a one-row
                // INSERT from an INSERT ... SELECT.)
                insert.extend_from_slice(b"VALUES ");
                for row in 0..2 {
                    if row > 0 {
                        insert.push(b',');
                    }
                    insert.push(b'(');
                    for i in 0..width {
                        if i > 0 {
                            insert.push(b',');
                        }
                        insert.extend_from_slice(b"NULL");
                    }
                    insert.push(b')');
                }
                Ok(Some(FedRoute {
                    feed: copy_vec(src.get(at..).unwrap_or_default()),
                    insert: Some(insert),
                    ctas: None,
                    width,
                    #[cfg(feature = "indexes")]
                    whole: super::xfer::Whole::of(ast, arena),
                }))
            }
            Ast::CreateTable {
                name,
                as_select: Some(_),
                ..
            } if create_temp => {
                // The SELECT follows the AS after the name.
                let Some(ni) = tok_index(t, *name) else {
                    return Ok(None);
                };
                let as_at = (ni + 1..t.len()).find(|&i| {
                    matches!(t[i].tok, Tok::Ident(h, false) if eq_ci(handle_bytes(arena, h), b"AS"))
                });
                let Some(at) = as_at.and_then(|i| t.get(i + 1)).map(|x| x.offset) else {
                    return Ok(None);
                };
                Ok(Some(FedRoute {
                    feed: copy_vec(src.get(at..).unwrap_or_default()),
                    insert: None,
                    ctas: Some(copy_vec(handle_bytes(arena, *name))),
                    width: 0,
                    #[cfg(feature = "indexes")]
                    whole: None,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Prepare a temp write that reads main (v0.16; `fed_route`):
    /// the SELECT is planned here, on main (it may read temp tables
    /// too), and the temp half prepared there.
    pub(super) async fn prepare_temp_fed(
        &mut self,
        f: FedRoute,
        arena: &Arena,
    ) -> Result<super::Plan, S::Error> {
        // TEMP views over main the SELECT reads are written in as
        // CTEs, as for a main statement (`inline_temp_views`).
        let routed = match self.route(f.feed.as_slice(), arena)? {
            Route::MainAs(text) => Some(text),
            _ => None,
        };
        let feed = routed.as_ref().unwrap_or(&f.feed);
        #[cfg_attr(not(feature = "temp_triggers"), allow(unused_mut))]
        let mut ast = crate::sql::parse::<S::Error>(feed.as_slice(), arena, self.lim())?;
        #[cfg(feature = "temp_triggers")]
        self.bind_nested(&mut ast, arena)?;
        // Its views and CTEs are expanded as a main statement's are
        // (v0.16 review fix: a view read there was "no such table").
        let expanded = self.expand_ast(arena, &ast)?;
        let Ast::Select(sel) = expanded.as_ref().unwrap_or(&ast) else {
            return Err(Error::Unsupported);
        };
        // Parameters would need binding on both sides.
        #[cfg(feature = "params")]
        if crate::sql::parse_params::<S::Error>(f.feed.as_slice(), arena, self.lim())?
            .1
            .count
            > 0
        {
            return Err(Error::Unsupported);
        }
        let mut width = f.width;
        let mut flex = AVec::new();
        let (select, create, insert) = match &f.ctas {
            Some(name) => {
                if self.temp_has(name.as_slice(), false) {
                    return Err(Error::Schema {
                        kind: SchemaKind::DuplicateTable,
                    });
                }
                let super::Plan::CreateTableAs {
                    select: Some(select),
                    sql,
                    affs,
                    flex: fx,
                } = self.plan_create_as(arena, name.as_slice(), sel)?
                else {
                    return Err(Error::Unsupported);
                };
                flex = fx;
                let mut insert = copy_vec(b"INSERT INTO ");
                insert.extend_from_slice(super::alter::quoted(name.as_slice()).as_slice());
                insert.extend_from_slice(b" VALUES (");
                for i in 0..affs.len() {
                    if i > 0 {
                        insert.push(b',');
                    }
                    insert.extend_from_slice(b"NULL");
                }
                insert.push(b')');
                width = affs.len();
                (select, Some(sql), insert)
            }
            None => {
                let select = self.plan_subquery(sel, arena, &[])?;
                (Box::new(select), None, f.insert.unwrap_or_default())
            }
        };
        #[cfg(feature = "temp_triggers")]
        let nest = self.xdb_nest();
        #[cfg(feature = "foreign_keys")]
        let free = (f.whole.as_ref())
            .and_then(|w| self.kept_feed(w, &select))
            .is_some_and(|w| w.2 == Rowwise::Free);
        let c = self.temp_conn().await?;
        #[cfg(feature = "foreign_keys")]
        {
            c.fk.free = free;
        }
        // The temp half's own prepare errors are the statement's (a
        // CTAS's INSERT names a table that does not exist yet).
        if create.is_none() {
            let Ok(t) = core::str::from_utf8(insert.as_slice()) else {
                return Err(Error::Unsupported);
            };
            #[cfg(feature = "temp_triggers")]
            let e = nest.map(|n| super::trigger::xdb::xdb_enter(c, n, None));
            let prep: Boxed<'_, Result<Statement<'_, MemStorage>, MemError>> =
                Box::pin(c.prepare(t));
            let r = prep.await.map(|_| ());
            #[cfg(feature = "foreign_keys")]
            {
                c.fk.free = false;
            }
            #[cfg(feature = "temp_triggers")]
            if let Some(e) = e {
                super::trigger::xdb::xdb_leave(c, e);
            }
            r.map_err(mem_err)?;
        }
        // Each SELECT row is one VALUES row of the INSERT's width.
        if select.width() != width {
            return Err(Error::Schema {
                kind: SchemaKind::ColumnCountMismatch,
            });
        }
        // (An INSERT's row count, `PRAGMA count_changes`.)
        #[cfg(feature = "pragma_settings")]
        let width =
            usize::from(create.is_none() && self.setting(super::settings::Flag::CountChanges));
        #[cfg(not(feature = "pragma_settings"))]
        let width = 0;
        Ok(super::Plan::Temp {
            sql: insert,
            width,
            #[cfg(feature = "temp_triggers")]
            on: None,
            feed: Some(Box::new(TempFeed {
                select,
                create,
                flex,
                #[cfg(feature = "indexes")]
                whole: f.whole,
            })),
        })
    }
}
