//! Virtual tables in the session (v0.16, leaf `vtab`): the planner
//! and executor side of `crate::vtab`'s module abstraction.
//!
//! - **FROM sources.** A virtual table of the file, or an eponymous
//!   module named in FROM (`generate_series(1, 9)`, `dbstat`), plans
//!   as a source of the module's declared columns (HIDDEN ones are
//!   not in `*`) with a rowid (`plan_vtab_source`). Its rows come
//!   from the module's cursor when the join reaches it: read row by
//!   row by a streamed query (v0.17, `vtab_open` / `vtab_next`,
//!   filtered again for each combination of the sources to its
//!   left), or read whole (`vtab_rows`) by the materialising paths,
//!   once per execution, or once per row of the sources to its left
//!   when a filter argument reads them (the JSON table-valued
//!   functions' lateral machinery).
//! - **xBestIndex.** Once the WHERE clause is resolved
//!   (`plan_vtab_cons`) each `column op expr` term (`=`, `<`, `<=`,
//!   `>`, `>=`, `IS`, either way round; a BETWEEN's two halves) and
//!   each table-valued-function argument (an `=` on the next hidden
//!   column) becomes an `aConstraint` entry, usable when its other
//!   side reads only enclosing queries and sources to the left; the
//!   module picks `argvIndex` / `omit` / `idxNum` / `idxStr`. The
//!   used right-hand sides become the filter's arguments and the
//!   omitted terms leave the WHERE clause, as on the pin.
//! - **Statements.** `CREATE VIRTUAL TABLE` (the pin's stored text;
//!   an R*Tree's shadow tables and root node), DROP TABLE of a
//!   virtual table (its shadow tables with it), and INSERT / UPDATE
//!   / DELETE of a writable one (`xUpdate`: the R*Tree, in
//!   `session::rtree`). Shadow tables are read only, as under the
//!   pin shell's defensive mode.

use super::*;
use crate::error::{Nm, says};
use crate::query::{
    RefRange, SourceDesc, SubPlan, TVF_LATERAL, TVF_VTAB, and_terms, expr_refs_range,
};
use crate::vtab::{BestErr, Cons, IndexInfo, Module, Op, VTab, VtSrc, Vtab};

/// A planned virtual-table statement (`Plan::Vtab`).
pub(super) enum VtPlan {
    /// CREATE VIRTUAL TABLE: the table's name, its stored text and
    /// declared table.
    Create {
        name: AVec<u8>,
        sql: AVec<u8>,
        tab: VTab,
    },
    /// An IF NOT EXISTS / IF EXISTS no-op.
    Noop,
    /// A virtual table's schema row written under `PRAGMA
    /// writable_schema` (a `.dump` replayed): name and text; no
    /// xCreate (the shadow tables follow as ordinary statements).
    RawRow { name: AVec<u8>, sql: AVec<u8> },
    /// DROP TABLE of a virtual table.
    Drop { name: AVec<u8>, tab: Option<VTab> },
    /// CREATE VIRTUAL TABLE of an fts3-family module that refuses its
    /// arguments: the pin's message.
    #[cfg(feature = "fts4")]
    Refused(AVec<u8>),
    /// ALTER TABLE ... RENAME TO of an R*Tree or fts5 table (with
    /// its shadow tables, the pin's xRename).
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    Rename { old: AVec<u8>, new: AVec<u8> },
    /// INSERT / UPDATE / DELETE of a writable virtual table.
    #[cfg(feature = "rtree")]
    Write(Box<super::rtree::RtWrite>),
    /// INSERT / UPDATE / DELETE of an fts5 table (leaf `fts5`).
    #[cfg(feature = "fts5")]
    Fts5Write(Box<super::fts5::FtWrite>),
}

impl VtPlan {
    /// The column `PRAGMA count_changes` gives this write
    /// (`Statement::count_label`).
    #[cfg(all(feature = "pragma_settings", any(feature = "rtree", feature = "fts5")))]
    pub(super) fn count_label(&self) -> Option<&'static str> {
        match self {
            #[cfg(feature = "rtree")]
            VtPlan::Write(w) => w.count_label(),
            #[cfg(feature = "fts5")]
            VtPlan::Fts5Write(w) if w.returning.is_empty() => w.count_label(),
            _ => None,
        }
    }
}

/// `(column values, rowid)` rows a module produced.
pub(super) type VRows = AVec<(AVec<OwnedValue>, Option<i64>)>;

/// An open virtual-table cursor (v0.17; `Statement::vtab_open`).
pub(super) enum VtCur {
    /// generate_series: each value computed when asked for.
    Series(crate::vtab::SeriesCursor),
    /// An R*Tree search, walking the nodes as it reaches them.
    #[cfg(feature = "rtree")]
    Rtree(Box<super::rtree::RtCursor>),
    /// The rows a module computed at its filter, the next one, and
    /// whether an error waits after the last (v0.17: an integrity
    /// check that met a corrupt page, `pragma_integrity_check`; the
    /// error is the statement's `deferred`).
    Rows(VRows, usize, bool),
}

/// Whether `vt`'s module computes its rows at its filter (dbstat,
/// fts5, fts5vocab, rtreecheck: `VtCur::Rows`), not row by row.
pub(super) fn filters_whole(vt: &VtSrc) -> bool {
    match vt.tab.module {
        Module::Series => false,
        #[cfg(feature = "rtree")]
        Module::Rtree { .. } => false,
        // The pin runs the check at each filter, its error after the
        // rows (v0.17).
        #[cfg(feature = "attach")]
        Module::Pragma { .. } => false,
        _ => true,
    }
}

/// Rows read whole with the error met after them: a reader that stops
/// first never meets it (v0.17 review fix: the pin's EXISTS or scalar
/// subquery over a corrupt check answers); else the error, without
/// the rows.
fn whole<E>(rows: VRows, e: Option<Error<E>>, need: Option<usize>) -> Result<VRows, E> {
    match e {
        Some(e) if need.is_none_or(|n| rows.len() < n) => Err(e),
        _ => Ok(rows),
    }
}

fn vt_err<E>(kind: SchemaKind) -> Error<E> {
    Error::Schema { kind }
}

/// The WHERE term (its index) of `wterms` that is an OR whose every
/// branch is a conjunction of full-text constraints on this fts5
/// source (MATCH, `t = q`, `rank MATCH`, `rowid =`), each branch's
/// filter as xBestIndex plans it; `None` when there is none, or when
/// another term holds a MATCH of its own (the pin plans that one).
#[cfg(feature = "fts5")]
#[allow(clippy::type_complexity)]
fn fts_or(
    wterms: &AVec<RExpr>,
    push: &dyn Fn(
        u8,
        usize,
        &RExpr,
        &mut AVec<(Cons, RExpr, u8, usize)>,
        &mut AVec<(Cons, RExpr, u8, usize)>,
    ),
    tab: &VTab,
) -> Option<(usize, AVec<crate::vtab::OrBranch>)> {
    let ncol = tab.visible() as i32;
    #[cfg(feature = "fts4")]
    let three = tab.fts3.is_some();
    #[cfg(not(feature = "fts4"))]
    let three = false;
    let fts_con = |c: &Cons| {
        if three {
            return (c.op == Op::Match && c.col <= ncol)
                || ((c.col < 0 || c.col == ncol + 1)
                    && matches!(c.op, Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge));
        }
        c.op == Op::Match
            || (c.op == Op::Eq && c.col >= ncol)
            || (c.col < 0 && matches!(c.op, Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge))
    };
    let mut found = None;
    for (k, t) in wterms.iter().enumerate() {
        let mut cands = AVec::new();
        let mut virt = AVec::new();
        if !matches!(t, RExpr::Binary(BinOp::Or, ..)) {
            push(0, k, t, &mut cands, &mut virt);
            if cands
                .iter()
                .any(|c| c.0.op == Op::Match || (!three && c.0.op == Op::Eq && c.0.col >= ncol))
            {
                return None;
            }
            continue;
        }
        if found.is_some() {
            continue;
        }
        // (`docid = 1 OR docid = 2` is the pin's `docid IN (1, 2)`.)
        if three {
            push(0, k, t, &mut cands, &mut virt);
            if !cands.is_empty() {
                continue;
            }
        }
        let mut alts: AVec<&RExpr> = AVec::new();
        let mut stack: AVec<&RExpr> = AVec::new();
        stack.push(t);
        while let Some(e) = stack.pop() {
            match e {
                RExpr::Binary(BinOp::Or, l, r) => {
                    stack.push(r);
                    stack.push(l);
                }
                _ => alts.push(e),
            }
        }
        let mut branches = AVec::new();
        let mut ok = true;
        for a in alts.iter() {
            let mut conj = AVec::new();
            and_terms(a, &mut conj);
            let mut bc = AVec::new();
            for c in conj.iter() {
                let n = bc.len();
                push(0, 0, c, &mut bc, &mut virt);
                ok &= bc.len() == n + 1 && virt.is_empty();
            }
            ok &= bc.iter().all(|c| c.0.usable && fts_con(&c.0));
            if !ok {
                break;
            }
            let mut info = IndexInfo::new(bc.iter().map(|c| c.0).collect(), AVec::new());
            // (An fts3 / fts4 branch without a search of its own scans
            // the table, which costs what scanning it once does.)
            if tab.module.best_index(tab, &mut info).is_err()
                || (three && info.idx_num & 0xffff == 0)
            {
                ok = false;
                break;
            }
            let mut argv: AVec<RExpr> = (0..info.nargs())
                .map(|_| RExpr::Literal(OwnedValue::Null))
                .collect();
            let mut eq = AVec::new();
            for (u, c) in info.usage.iter().zip(bc.iter()) {
                let Some(slot) = usize::from(u.argv)
                    .checked_sub(1)
                    .and_then(|j| argv.as_mut_slice().get_mut(j).map(|s| (j, s)))
                else {
                    ok = false;
                    continue;
                };
                *slot.1 = c.1.clone();
                if c.0.col < 0 || (three && c.0.col > ncol) {
                    eq.push((slot.0, c.0.op));
                }
            }
            branches.push((info.idx_num, info.idx_str, argv, eq));
        }
        if ok && !branches.is_empty() {
            found = Some((k, branches));
        }
    }
    found
}

/// Each fts5 source's `content_used` (the pin's `colUsed`): whether
/// `rest` (the core's items and clauses), an ON clause or another
/// source's subplan reads one of its content columns.
#[cfg(feature = "fts5")]
pub(super) fn plan_content_used(sources: &mut [SourcePlan], offsets: &[usize], rest: &[&RExpr]) {
    use crate::query::plan_refs_range;
    for k in 0..sources.len() {
        let Some(n) = sources[k]
            .vt
            .as_deref()
            .filter(|v| v.tab.is_fts())
            .map(|v| v.tab.visible())
        else {
            continue;
        };
        let here = offsets.get(k).copied().unwrap_or(0);
        let reads = |w: (usize, usize)| {
            let r = RefRange { w, s: (0, 0) };
            rest.iter().any(|e| expr_refs_range(e, &r))
                || sources.iter().enumerate().any(|(j, s)| {
                    s.on.as_ref().is_some_and(|e| expr_refs_range(e, &r))
                        || (j != k && s.derived.as_deref().is_some_and(|d| plan_refs_range(d, &r)))
                })
        };
        let used = reads((here, here + n));
        #[cfg(feature = "fts4")]
        let (aux, optimize) = {
            use crate::fts3::aux::AuxFn;
            let opt = |f| matches!(f, crate::query::ScalarFn::Fts3(AuxFn::Optimize));
            let aux = reads((here + n + 3, here + n + 4));
            (
                aux,
                aux && rest.iter().any(|e| crate::query::any_scalar(e, &opt)),
            )
        };
        if let Some(v) = sources[k].vt.as_deref_mut() {
            v.content_used = used;
            #[cfg(feature = "fts4")]
            {
                v.aux_used = aux;
                v.optimize = optimize;
            }
        }
    }
}

impl<S: Storage> Connection<S> {
    /// `INSERT INTO sqlite_schema(type, name, tbl_name, rootpage,
    /// sql) VALUES(...)` under `PRAGMA writable_schema = ON` (v0.16
    /// review fix): the one row a `.dump` writes, the pin shell's and
    /// hipp-cli's, for a virtual table — `'table'`, the name twice, 0
    /// and its `CREATE VIRTUAL TABLE` text, all literals. Other rows
    /// are refused. `None`: not such an INSERT.
    pub(super) fn plan_schema_insert(
        &self,
        arena: &Arena,
        ast: &Ast,
    ) -> Result<Option<Plan>, S::Error> {
        let Ast::Insert {
            table,
            columns,
            rows,
            select: None,
            upsert: None,
            returning,
            ..
        } = ast
        else {
            return Ok(None);
        };
        if !self.prag.writable_schema
            || !crate::schema::Catalog::is_schema_name(handle_bytes(arena, *table))
        {
            return Ok(None);
        }
        let ([row], true) = (rows.as_slice(), returning.is_empty()) else {
            return Err(Error::Unsupported);
        };
        // Each value by the schema column it lands in.
        const COLS: [&[u8]; 5] = [b"type", b"name", b"tbl_name", b"rootpage", b"sql"];
        let mut vals: [OwnedValue; 5] = core::array::from_fn(|_| OwnedValue::Null);
        if row.len() != 5 {
            return Err(Error::Unsupported);
        }
        for (k, e) in row.iter().enumerate() {
            let at = match columns {
                Some(c) => {
                    let n = c.as_slice().get(k).map(|h| handle_bytes(arena, *h));
                    COLS.iter().position(|x| n.is_some_and(|n| eq_ci(n, x)))
                }
                None => Some(k),
            };
            let (Some(at), Expr::Literal(l)) = (at, e) else {
                return Err(Error::Unsupported);
            };
            if let Some(v) = vals.get_mut(at) {
                *v = literal_owned(arena, Some(*l));
            }
        }
        let [
            OwnedValue::Text(ty),
            OwnedValue::Text(name),
            OwnedValue::Text(tbl),
            OwnedValue::Integer(0),
            OwnedValue::Text(sql),
        ] = &vals
        else {
            return Err(Error::Unsupported);
        };
        let ok = ty.as_slice() == b"table"
            && name.as_slice() == tbl.as_slice()
            && matches!(
                crate::sql::parser::parse::<S::Error>(sql.as_slice(), arena, self.lim()),
                Ok(Ast::CreateVirtual { name: h, .. }) if eq_ci(handle_bytes(arena, h), name.as_slice())
            );
        if !ok {
            return Err(Error::Unsupported);
        }
        if self
            .catalog
            .taken(&self.catalog_arena, name.as_slice())
            .is_some()
        {
            return Err(vt_err(SchemaKind::DuplicateTable));
        }
        Ok(Some(Plan::Vtab(Box::new(VtPlan::RawRow {
            name: name.clone(),
            sql: sql.clone(),
        }))))
    }

    /// `name` is not one a virtual table's module claims for a shadow
    /// table (v0.16 review fix: the pin's "object name reserved for
    /// internal use"; hipp created `t_content` beside a contentless
    /// fts5 table `t`).
    pub(super) fn shadow_name_free(&self, arena: &Arena, name: &[u8]) -> Result<(), S::Error> {
        // `writable_schema` lifts it, as the pin shell's `.dump`
        // replay (defensive mode off) does.
        if !self.prag.writable_schema && self.catalog.shadow_reserved(&self.catalog_arena, name) {
            return Err(crate::error::says!(
                arena,
                ReservedName,
                "object name reserved for internal use: {}",
                crate::error::Nm(name)
            ));
        }
        Ok(())
    }

    /// Whether a statement here reads the table-valued functions that
    /// answer from main: main itself, and another database while its
    /// statement can reach main.
    #[cfg(any(feature = "pragma_tables", not(feature = "vtab_db")))]
    fn has_main_fns(&self) -> bool {
        #[cfg(feature = "temp_triggers")]
        if self.reaches_main() {
            return true;
        }
        #[cfg(feature = "attach")]
        if self.alias.is_some() {
            return false;
        }
        !self.is_temp
    }

    /// The virtual table `name` names (a table of the file, or an
    /// eponymous module no table or view shadows): its declared
    /// table and, for a table of the file, its name.
    pub(super) fn vtab_named(&self, name: &[u8]) -> Option<Result<(VTab, bool), S::Error>> {
        let ca = &self.catalog_arena;
        if let Some(v) = self.catalog.find_vtab(ca, name) {
            return Some(match &v.tab {
                #[cfg(feature = "fts4")]
                Ok(t) => self
                    .ft3_complete(handle_bytes(ca, v.name), t.clone())
                    .map(|t| (t, true)),
                #[cfg(not(feature = "fts4"))]
                Ok(t) => Ok((t.clone(), true)),
                Err(k) => {
                    #[cfg(feature = "fts4")]
                    if let Some(m) = Module::lookup(handle_bytes(ca, v.module)) {
                        let args: AVec<&[u8]> =
                            v.args.iter().map(|a| handle_bytes(ca, *a)).collect();
                        self.ft3_explain(m, handle_bytes(ca, v.name), args.as_slice());
                    }
                    Err(vt_err(*k))
                }
            });
        }
        if self.catalog.find_readable(ca, name).is_some()
            || self.catalog.find_view(ca, name).is_some()
        {
            return None;
        }
        // (A statement run on another database's connection that cannot
        // reach main answers a pragma function there, `pragma_source`.)
        #[cfg(feature = "pragma_tables")]
        if self.has_main_fns()
            && let Some(t) = super::pragma::tvf_tab(name)
        {
            return Some(Ok((t, false)));
        }
        let m = Module::lookup(name)?;
        if !m.eponymous() {
            return None;
        }
        Some(
            m.connect(name, &[], false)
                .map(|t| (t, false))
                .map_err(vt_err),
        )
    }

    /// Plan FROM source `s` when it names a virtual table (`None`
    /// otherwise): its description and placeholder plan, as a JSON
    /// table-valued function's. Returns its width.
    pub(super) fn plan_vtab_source(
        &self,
        s: &crate::sql::FromSource,
        arena: &Arena,
        descs: &mut AVec<SourceDesc>,
        plans: &mut AVec<SourcePlan>,
    ) -> Result<Option<usize>, S::Error> {
        let n = handle_bytes(arena, s.table);
        // Without `vtab_db` the temp database has no virtual tables of
        // its own; it computes `generate_series` (v0.17 review fix: a TEMP write
        // reading one failed), and main answers `dbstat`
        // (`temp::eponymous`), or pragma functions, when it can
        // (`trigger::xdb::MainFn`).
        #[cfg(not(feature = "vtab_db"))]
        let main_fn = || {
            self.has_main_fns()
                && self.catalog.taken(&self.catalog_arena, n).is_none()
                && (super::temp::eponymous(n) || super::temp::ic_fn(n) || super::temp::prag_fn(n))
        };
        #[cfg(not(feature = "vtab_db"))]
        if self.is_temp && !eq_ci(n, b"generate_series") && !main_fn() {
            return Ok(None);
        }
        // (A pragma function's qualifier is ignored, as on the pin.)
        #[cfg(all(feature = "attach", not(feature = "vtab_db")))]
        if s.schema
            .is_some_and(|h| !eq_ci(handle_bytes(arena, h), b"main"))
            && !n.get(..7).is_some_and(|p| eq_ci(p, b"pragma_"))
        {
            return Ok(None);
        }
        // Another database's virtual table, read through it.
        #[cfg(feature = "vtab_db")]
        let (found, db, home) = match self.vt_find(s, arena)? {
            Some((t, db, home)) => (Some(Ok((t, true))), db, home),
            None if self.vt_elsewhere(s, arena) => return Ok(None),
            None => (self.vtab_named(n), 0, 0),
        };
        #[cfg(not(feature = "vtab_db"))]
        let found = self.vtab_named(n);
        #[cfg(all(feature = "vtab_alter", not(feature = "vtab_db")))]
        let home = 0;
        let Some(found) = found else {
            return Ok(None);
        };
        let (tab, own) = found?;
        // A table-valued call's arguments bind to the hidden columns
        // (the pin's "too many arguments on X - max N").
        let nargs = s.args.as_ref().map_or(0, |a| a.len());
        if nargs > tab.hidden_cols().len() {
            return Err(says!(
                arena,
                WrongArgumentCount,
                "too many arguments on {}() - max {}",
                Nm(n),
                tab.hidden_cols().len()
            ));
        }
        if let Some(crate::sql::IndexHint::By(ix)) = s.indexed {
            return Err(says!(
                arena,
                UnknownIndex,
                "no such index: {}",
                Nm(handle_bytes(arena, ix))
            ));
        }
        let mut cols = AVec::new();
        let mut names = AVec::new();
        let w = tab.cols.len();
        for c in tab.cols.iter() {
            cols.push((c.name.clone(), c.affinity()));
            names.push(c.name.clone());
        }
        let qual = copy_vec(handle_bytes(arena, s.alias.unwrap_or(s.table)));
        let mut desc = SourceDesc::new(qual, cols, None, true);
        desc.kind = s.kind;
        desc.db = 1;
        // (A three-part name reaches it by its database's.)
        #[cfg(feature = "vtab_db")]
        match home {
            0 => desc.db = self.db_no(),
            1 => desc.db = 2,
            d => {
                desc.db = d.saturating_add(2);
                desc.dbname = self.db_label(d);
            }
        }
        #[cfg(feature = "temp_triggers")]
        if let Some(dbs) = &self.trig.scratch {
            let table = handle_bytes(arena, s.table);
            super::alter::texts::scratch_source(&mut desc, table, dbs.as_slice());
        }
        desc.vt_visible = if tab.visible() < w { tab.visible() } else { 0 };
        #[cfg(feature = "fts5")]
        if tab.is_fts() {
            desc.fts_col = Some(tab.visible());
            #[cfg(feature = "fts4")]
            {
                desc.fts3 = tab.fts3.is_some();
            }
        }
        // An ALTER TABLE RENAME tracing references to its table.
        #[cfg(feature = "vtab_alter")]
        if own
            && home == 0
            && let Some(tr) = &self.alter_trace
            && eq_ci(tr.borrow().table.as_slice(), n)
        {
            tr.borrow_mut().from.push(s.table.pos);
            desc.trace = Some((tr.clone(), s.alias.is_some()));
        }
        descs.push(desc);
        let mut affs = AVec::new();
        let mut defaults = AVec::new();
        let mut result_affs = AVec::new();
        let mut result_named = AVec::new();
        for _ in 0..w {
            affs.push(crate::record::Affinity::Blob);
            defaults.push(OwnedValue::Null);
            result_affs.push(None);
            result_named.push(false);
        }
        let holder = SubPlan {
            sources: AVec::new(),
            items: AVec::new(),
            filter: None,
            group_by: AVec::new(),
            having: None,
            order_by: AVec::new(),
            distinct: false,
            limit: None,
            offset: None,
            has_agg: false,
            compound: AVec::new(),
            values: AVec::new(),
            comp_order: AVec::new(),
            comp_sub: false,
            #[cfg(feature = "planner")]
            nest: AVec::new(),
            #[cfg(feature = "planner")]
            written: None,
            #[cfg(feature = "planner")]
            backwards: false,
            result_names: names,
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
            vchain: false,
            #[cfg(feature = "explain")]
            sel: 0,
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
        let vname = if own { copy_vec(n) } else { AVec::new() };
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
            derived: Some(Box::new(holder)),
            gcols: None,
            rec: 0,
            tvf: TVF_VTAB,
            tvf_dead: AVec::new(),
            vt: Some(Box::new(VtSrc {
                tab,
                name: vname,
                #[cfg(feature = "vtab_db")]
                db,
                idx_num: 0,
                idx_str: AVec::new(),
                nargs,
                in_mask: 0,
                #[cfg(feature = "fts5")]
                content_used: true,
                #[cfg(feature = "fts4")]
                aux_used: true,
                #[cfg(feature = "fts4")]
                optimize: false,
                #[cfg(feature = "fts4")]
                ordered: false,
                #[cfg(feature = "fts5")]
                ors: AVec::new(),
            })),
            #[cfg(feature = "expr_index")]
            access: None,
            #[cfg(feature = "expr_index")]
            hint: crate::query::Hint::Any,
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
        Ok(Some(w))
    }

    /// xBestIndex for every virtual-table source of a core (see the
    /// module docs): the constraints the WHERE clause, the inner
    /// joins' ON clauses and the table-valued-function arguments
    /// give, the module's choice, the filter's arguments, and the
    /// omitted terms taken out of `filter` / the ON clauses.
    pub(super) fn plan_vtab_cons(
        &self,
        sources: &mut [SourcePlan],
        cur: &crate::query::ScopeGroup,
        filter: &mut Option<RExpr>,
        order: Option<(&[u8], bool)>,
    ) -> Result<bool, S::Error> {
        let n = sources.len();
        #[cfg_attr(not(feature = "fts5"), allow(unused_mut))]
        let mut consumed = false;
        if !sources.iter().any(|s| s.vt.is_some()) {
            return Ok(consumed);
        }
        let end = cur.offsets.as_slice().last().copied().unwrap_or(0)
            + cur.sources.as_slice().last().map_or(0, |s| s.columns.len());
        let first = cur.offsets.as_slice().first().copied().unwrap_or(end);
        let any_outer = sources.iter().any(|s| s.kind.pads_left());
        for i in 0..n {
            let Some(sp) = sources.get(i) else {
                continue;
            };
            let Some(vt) = sp.vt.as_deref() else {
                continue;
            };
            let here = cur.offsets.as_slice().get(i).copied().unwrap_or(end);
            let me = cur.first_src + i;
            let later = RefRange {
                w: (here, end),
                s: (me, cur.first_src + n),
            };
            let left = RefRange {
                w: (first, here),
                s: (cur.first_src, me),
            };
            let ncols = sp.ncols;
            #[cfg(feature = "fts5")]
            let is_fts = matches!(vt.tab.module, crate::vtab::Module::Fts5);
            let col_of = |e: &RExpr| -> Option<i32> {
                match e {
                    RExpr::Column(slot, ..) if *slot >= here && *slot < here + ncols => {
                        i32::try_from(*slot - here).ok()
                    }
                    RExpr::Rowid(src) if *src == me => Some(-1),
                    _ => None,
                }
            };
            // (constraint, right-hand side, where it came from:
            // 0 = WHERE term k, 1 = ON term k, 2 = argument, 3 =
            // half of a BETWEEN term k of WHERE).
            let mut cands: AVec<(Cons, RExpr, u8, usize)> = AVec::new();
            let mut virt: AVec<(Cons, RExpr, u8, usize)> = AVec::new();
            let mut wterms: AVec<RExpr> = AVec::new();
            if let Some(f) = filter.as_ref() {
                let mut t = AVec::new();
                and_terms(f, &mut t);
                for x in t.iter() {
                    wterms.push((*x).clone());
                }
            }
            let mut oterms: AVec<RExpr> = AVec::new();
            // The ON of a RIGHT / FULL join stays a join condition:
            // the unmatched rows of the module's every row are emitted
            // after the loop (v0.16 review fix: a RIGHT JOIN's ON
            // became lateral filter arguments, which were refused).
            // A LEFT JOIN's ON constrains the module's rows for each
            // row on its left, the unmatched padded after (v0.16 review
            // fix, `fts5`: `m LEFT JOIN t ON t MATCH m.q` was refused).
            if let Some(o) = sp.on.as_ref()
                && !sp.kind.pads_left()
            {
                let mut t = AVec::new();
                and_terms(o, &mut t);
                for x in t.iter() {
                    oterms.push((*x).clone());
                }
            }
            let hidden = vt.tab.hidden_cols();
            #[cfg(feature = "attach")]
            let in_loops = {
                let m = vt.tab.module;
                #[cfg(feature = "pragma_tables")]
                let m = if m == Module::PragFn {
                    Module::Pragma { quick: false }
                } else {
                    m
                };
                matches!(m, Module::Series | Module::Pragma { .. })
            };
            #[cfg(not(feature = "attach"))]
            let in_loops = vt.tab.module == Module::Series;
            // (An fts3 / fts4 table's docid and language id.)
            #[cfg(feature = "fts4")]
            let docids = vt.tab.fts3.is_some();
            #[cfg(not(feature = "fts4"))]
            let docids = false;
            let in_loops = in_loops || docids;
            let push_term =
                |src: u8,
                 k: usize,
                 t: &RExpr,
                 cands: &mut AVec<(Cons, RExpr, u8, usize)>,
                 virt: &mut AVec<(Cons, RExpr, u8, usize)>| {
                    let usable = |r: &RExpr| !expr_refs_range(r, &later);
                    match t {
                        // `x IN (...)` / `x = a OR x = b ...` on an
                        // argument column of a module that loops over
                        // it (`VtSrc::in_mask`; src 4 / 5 for WHERE /
                        // ON): the pin's IN constraint, an `=`.
                        RExpr::InList(..) | RExpr::InSub(..) | RExpr::Binary(BinOp::Or, ..)
                            if in_loops =>
                        {
                            if let Some((c, rhs)) = super::json_tvf::in_constraint(t, &col_of)
                                && (hidden.as_slice().contains(&(c as usize)) || (docids && c < 0))
                            {
                                cands.push((
                                    Cons {
                                        col: c,
                                        op: Op::Eq,
                                        usable: usable(&rhs),
                                    },
                                    rhs,
                                    src + 4,
                                    k,
                                ));
                            }
                        }
                        // (`fts3auxIsBinary`: fts4aux takes no
                        // constraint compared by another collation.)
                        #[cfg(feature = "fts4")]
                        RExpr::Binary(_, l, r)
                            if vt.tab.module == crate::vtab::Module::Fts4aux
                                && crate::query::binary_coll(l, r)
                                    != crate::record::Coll::Binary => {}
                        RExpr::Binary(op, l, r) => {
                            let o = match op {
                                BinOp::Eq => Op::Eq,
                                BinOp::Lt => Op::Lt,
                                BinOp::Le => Op::Le,
                                BinOp::Gt => Op::Gt,
                                BinOp::Ge => Op::Ge,
                                BinOp::Is => Op::Is,
                                _ => return,
                            };
                            let flip = |o: Op| match o {
                                Op::Lt => Op::Gt,
                                Op::Le => Op::Ge,
                                Op::Gt => Op::Lt,
                                Op::Ge => Op::Le,
                                x => x,
                            };
                            if let Some(c) = col_of(l)
                                && col_of(r).is_none()
                            {
                                cands.push((
                                    Cons {
                                        col: c,
                                        op: o,
                                        usable: usable(r),
                                    },
                                    (**r).clone(),
                                    src,
                                    k,
                                ));
                            } else if let Some(c) = col_of(r)
                                && col_of(l).is_none()
                            {
                                cands.push((
                                    Cons {
                                        col: c,
                                        op: flip(o),
                                        usable: usable(l),
                                    },
                                    (**l).clone(),
                                    src,
                                    k,
                                ));
                            }
                        }
                        // `x MATCH q` (leaf `fts5`): the pin's
                        // SQLITE_INDEX_CONSTRAINT_MATCH on column x.
                        #[cfg(feature = "fts5")]
                        RExpr::Scalar(f, a) if a.len() == 2 && self.env.is_match(*f) => {
                            if let (Some(q), Some(x)) = (a.as_slice().first(), a.as_slice().get(1))
                                && let Some(c) = col_of(x)
                                && col_of(q).is_none()
                            {
                                cands.push((
                                    Cons {
                                        col: c,
                                        op: Op::Match,
                                        usable: usable(q),
                                    },
                                    q.clone(),
                                    src,
                                    k,
                                ));
                            }
                        }
                        // `x LIKE p` / `x GLOB p` (two arguments): the
                        // pin's SQLITE_INDEX_CONSTRAINT_LIKE / _GLOB,
                        // which only fts5 tables use.
                        #[cfg(feature = "fts5")]
                        RExpr::Like(x, p, false) if is_fts => {
                            if let Some(c) = col_of(x)
                                && col_of(p).is_none()
                            {
                                cands.push((
                                    Cons {
                                        col: c,
                                        op: Op::Like,
                                        usable: usable(p),
                                    },
                                    (**p).clone(),
                                    src,
                                    k,
                                ));
                            }
                        }
                        #[cfg(feature = "fts5")]
                        RExpr::Scalar(
                            f @ (crate::query::ScalarFn::Like | crate::query::ScalarFn::Glob),
                            a,
                        ) if is_fts && a.len() == 2 => {
                            if let (Some(p), Some(x)) = (a.as_slice().first(), a.as_slice().get(1))
                                && let Some(c) = col_of(x)
                                && col_of(p).is_none()
                            {
                                let op = if *f == crate::query::ScalarFn::Like {
                                    Op::Like
                                } else {
                                    Op::Glob
                                };
                                cands.push((
                                    Cons {
                                        col: c,
                                        op,
                                        usable: usable(p),
                                    },
                                    p.clone(),
                                    src,
                                    k,
                                ));
                            }
                        }
                        RExpr::Between(x, lo, hi, false) if src == 0 => {
                            if let Some(c) = col_of(x) {
                                virt.push((
                                    Cons {
                                        col: c,
                                        op: Op::Ge,
                                        usable: usable(lo),
                                    },
                                    (**lo).clone(),
                                    3,
                                    k,
                                ));
                                virt.push((
                                    Cons {
                                        col: c,
                                        op: Op::Le,
                                        usable: usable(hi),
                                    },
                                    (**hi).clone(),
                                    3,
                                    k,
                                ));
                            }
                        }
                        _ => {}
                    }
                };
            let pushable = !sp.kind.pads_right() && !any_outer;
            // An OR of full-text constraints (leaf `fts5`).
            #[cfg(feature = "fts5")]
            if vt.tab.is_fts()
                && pushable
                && let Some((k, ors)) = fts_or(&wterms, &push_term, &vt.tab)
            {
                let lateral = ors
                    .iter()
                    .any(|b| b.2.iter().any(|a| expr_refs_range(a, &left)));
                let mut rest = None;
                for (j, t) in wterms.iter().enumerate() {
                    if j != k {
                        rest = Some(and_expr(rest, t.clone()));
                    }
                }
                *filter = rest;
                let Some(sp) = sources.get_mut(i) else {
                    continue;
                };
                sp.tvf = if lateral {
                    TVF_VTAB | TVF_LATERAL
                } else {
                    TVF_VTAB
                };
                if let Some(d) = sp.derived.as_deref_mut() {
                    d.values.clear();
                    d.values.push(AVec::new());
                }
                if let Some(v) = sp.vt.as_deref_mut() {
                    v.ors = ors;
                }
                continue;
            }
            if pushable {
                for (k, t) in wterms.iter().enumerate() {
                    push_term(0, k, t, &mut cands, &mut virt);
                }
            }
            for (k, t) in oterms.iter().enumerate() {
                push_term(1, k, t, &mut cands, &mut virt);
            }
            if let Some(args) = sp
                .derived
                .as_deref()
                .and_then(|d| d.values.as_slice().first())
            {
                for (k, a) in args.iter().enumerate().take(vt.nargs) {
                    let col = hidden.as_slice().get(k).copied().unwrap_or(0);
                    cands.push((
                        Cons {
                            col: i32::try_from(col).unwrap_or(0),
                            op: Op::Eq,
                            usable: !expr_refs_range(a, &later),
                        },
                        a.clone(),
                        2,
                        k,
                    ));
                }
            }
            // The pin's BETWEEN halves come last, later terms' first.
            for pair in virt.as_slice().chunks(2).rev() {
                for c in pair.iter() {
                    cands.push(c.clone());
                }
            }
            let mut cons = AVec::new();
            for c in cands.iter() {
                cons.push(c.0);
            }
            let module = vt.tab.module;
            let mut aorder = AVec::new();
            // Only fts5 (its rank and rowid orders) and generate_series
            // (its value order, v0.16 `explain` parity: the pin's index
            // number says so) read the ORDER BY; hipp sorts every result
            // itself.
            #[cfg(feature = "fts5")]
            let order = order.filter(|_| {
                #[cfg(feature = "fts4")]
                if matches!(module, Module::Fts3 { .. } | Module::Fts4aux) {
                    return true;
                }
                module == Module::Fts5 || module == Module::Series
            });
            #[cfg(not(feature = "fts5"))]
            let order: Option<(&[u8], bool)> = order.filter(|_| module == Module::Series);
            if let Some((name, desc)) = order {
                if let Some(c) = vt
                    .tab
                    .cols
                    .iter()
                    .position(|c| eq_ci(c.name.as_slice(), name))
                {
                    aorder.push((c as i32, desc));
                } else if eq_ci(name, b"rowid") || eq_ci(name, b"oid") || eq_ci(name, b"_rowid_") {
                    aorder.push((-1, desc));
                }
            }
            let mut info = IndexInfo::new(cons.clone(), aorder);
            match module.best_index(&vt.tab, &mut info) {
                Ok(()) => {}
                Err(BestErr::Err(k)) => return Err(vt_err(k)),
                Err(BestErr::Unusable) => return Err(Error::Unsupported),
            }
            // The pin also asks with only what needs no other source
            // (`whereLoopAddVirtual`'s last calls): generate_series
            // errors there when its start needs one.
            let lateral_cons = cands
                .iter()
                .any(|c| c.0.usable && expr_refs_range(&c.1, &left));
            if lateral_cons && module == Module::Series {
                let mut c2 = cons.clone();
                for (c, cand) in c2.as_mut_slice().iter_mut().zip(cands.iter()) {
                    if expr_refs_range(&cand.1, &left) {
                        c.usable = false;
                    }
                }
                let mut i2 = IndexInfo::new(c2, AVec::new());
                if let Err(BestErr::Err(k)) = module.best_index(&vt.tab, &mut i2) {
                    return Err(vt_err(k));
                }
            }
            let nargv = info.nargs();
            let mut argv: AVec<RExpr> = AVec::new();
            for _ in 0..nargv {
                argv.push(RExpr::Literal(OwnedValue::Null));
            }
            let mut drop_w: AVec<usize> = AVec::new();
            let mut drop_o: AVec<usize> = AVec::new();
            let mut between: AVec<(usize, u8)> = AVec::new();
            let mut in_mask = 0u8;
            for (u, c) in info.usage.iter().zip(cands.iter()) {
                if u.argv == 0 {
                    continue;
                }
                let j = usize::from(u.argv) - 1;
                if let Some(slot) = argv.as_mut_slice().get_mut(j) {
                    *slot = c.1.clone();
                }
                if c.2 >= 4 {
                    in_mask |= 1u8.checked_shl(j as u32).unwrap_or(0);
                }
                if u.omit {
                    match c.2 {
                        0 | 4 => drop_w.push(c.3),
                        1 | 5 => drop_o.push(c.3),
                        3 => match between.as_mut_slice().iter_mut().find(|b| b.0 == c.3) {
                            Some(b) => b.1 += 1,
                            None => between.push((c.3, 1)),
                        },
                        _ => {}
                    }
                }
            }
            for (k, cnt) in between.iter() {
                if *cnt >= 2 {
                    drop_w.push(*k);
                }
            }
            let lateral = argv.iter().any(|a| expr_refs_range(a, &left));
            if lateral && sp.kind.pads_left() {
                return Err(Error::Unsupported);
            }
            let rebuild = |terms: &AVec<RExpr>, drop: &AVec<usize>| -> Option<RExpr> {
                let mut out = None;
                for (k, t) in terms.iter().enumerate() {
                    if !drop.iter().any(|d| *d == k) {
                        out = Some(and_expr(out, t.clone()));
                    }
                }
                out
            };
            if !drop_w.is_empty() {
                *filter = rebuild(&wterms, &drop_w);
            }
            let Some(sp) = sources.get_mut(i) else {
                continue;
            };
            if !drop_o.is_empty() {
                sp.on = rebuild(&oterms, &drop_o);
            }
            sp.tvf = if lateral {
                TVF_VTAB | TVF_LATERAL
            } else {
                TVF_VTAB
            };
            if let Some(d) = sp.derived.as_deref_mut() {
                d.values.clear();
                d.values.push(argv);
            }
            // An fts5 table's rank order is its own (the pin's
            // orderByConsumed); hipp sorts every other.
            #[cfg(feature = "fts5")]
            if module == Module::Fts5 && info.idx_num & 1 != 0 {
                consumed = true;
            }
            if let Some(v) = sp.vt.as_deref_mut() {
                v.idx_num = info.idx_num;
                v.idx_str = info.idx_str;
                v.in_mask = in_mask;
                #[cfg(feature = "fts4")]
                {
                    v.ordered = info.consumed;
                }
            }
        }
        Ok(consumed)
    }

    /// Whether `n` names a table every database has without a schema row
    /// for it (`json_each`, `pragma_table_info`), and no object made
    /// here has the name. The answer is the name as the pin gives it.
    #[cfg(feature = "error_text")]
    pub(super) fn eponymous_name<'a>(&self, n: &'a [u8]) -> Option<&'a [u8]> {
        const JSON: [&[u8]; 4] = [b"json_each", b"json_tree", b"jsonb_each", b"jsonb_tree"];
        if self.catalog.taken(&self.catalog_arena, n).is_some() {
            return None;
        }
        #[cfg(feature = "json")]
        if let Some(j) = JSON.iter().find(|j| eq_ci(j, n)) {
            return Some(j);
        }
        #[cfg(not(feature = "json"))]
        let _ = JSON;
        #[cfg(feature = "pragma_tables")]
        if super::pragma::tvf_tab(n).is_some() {
            return Some(n);
        }
        crate::vtab::Module::lookup(n)
            .filter(|m| m.eponymous())
            .map(|_| n)
    }

    /// The pin refuses to write, drop, alter or index such a table, or to
    /// give it a trigger.
    #[cfg(feature = "error_text")]
    fn no_eponymous(&self, arena: &Arena, ast: &Ast) -> Result<(), S::Error> {
        let (h, what) = match ast {
            Ast::Insert { table, .. } | Ast::Update { table, .. } | Ast::Delete { table, .. } => {
                (*table, "modified")
            }
            Ast::DropTable { name, .. } | Ast::DropView { name, .. } => (*name, "dropped"),
            Ast::CreateIndex { table, .. } => (*table, "indexed"),
            Ast::AlterAddColumn { table, .. } => (*table, ""),
            Ast::AlterRename { table, .. }
            | Ast::AlterRenameColumn { table, .. }
            | Ast::AlterDropColumn { table, .. } => (*table, "altered"),
            #[cfg(feature = "triggers")]
            Ast::CreateTrigger(t) => return self.no_eponymous_trigger(arena, t),
            _ => return Ok(()),
        };
        let Some(n) = self.eponymous_name(handle_bytes(arena, h)) else {
            return Ok(());
        };
        let n = Nm(n);
        Err(match what {
            "indexed" if self.is_temp => says!(
                arena,
                VtabNotIndexable,
                "cannot create a TEMP index on non-TEMP table \"{n}\""
            ),
            "indexed" => says!(arena, VtabNotIndexable, "virtual tables may not be indexed"),
            "" => says!(arena, VtabNotAlterable, "virtual tables may not be altered"),
            "altered" => says!(arena, VtabNotAlterable, "table {n} may not be altered"),
            _ => says!(arena, VtabReadOnly, "table {n} may not be {what}"),
        })
    }

    #[cfg(all(feature = "error_text", feature = "triggers"))]
    fn no_eponymous_trigger(
        &self,
        arena: &Arena,
        t: &crate::sql::ast::CreateTrigger,
    ) -> Result<(), S::Error> {
        // (A TEMP trigger's table is another database's:
        // `foreign_trigger_table`.)
        #[cfg(feature = "temp_triggers")]
        if self.trig.create_on.get().is_some() {
            return Ok(());
        }
        match self.eponymous_name(handle_bytes(arena, t.table)) {
            None => Ok(()),
            Some(_) => Err(says!(
                arena,
                VtabNotIndexable,
                "cannot create triggers on virtual tables"
            )),
        }
    }

    /// The statements that name a virtual table or a shadow table
    /// (`None`: any other statement): CREATE VIRTUAL TABLE, DROP
    /// TABLE, writes, and the pin's refusals (a shadow table may
    /// not be written or dropped; a virtual table may not be
    /// indexed or altered).
    pub(super) fn plan_vtab_stmt(
        &self,
        arena: &Arena,
        ast: &Ast,
    ) -> Result<Option<Plan>, S::Error> {
        #[cfg(feature = "error_text")]
        self.no_eponymous(arena, ast)?;
        #[cfg(not(feature = "vtab_db"))]
        if self.is_temp {
            return Ok(None);
        }
        let ca = &self.catalog_arena;
        let name_of = |h: crate::arena::ABytes| handle_bytes(arena, h);
        if let Ast::CreateVirtual {
            name,
            if_not_exists,
            module,
            args,
            text,
        } = ast
        {
            return self
                .plan_create_vtab(
                    arena,
                    name_of(*name),
                    *if_not_exists,
                    name_of(*module),
                    args,
                    *text,
                )
                .map(Some);
        }
        let target = match ast {
            Ast::Insert { table, .. } | Ast::Update { table, .. } | Ast::Delete { table, .. } => {
                Some((*table, 0u8))
            }
            Ast::DropTable { name, .. } => Some((*name, 1)),
            #[cfg(feature = "indexes")]
            Ast::CreateIndex { table, .. } => Some((*table, 2)),
            #[cfg(feature = "triggers")]
            Ast::CreateTrigger(t) => Some((t.table, 4)),
            Ast::AlterAddColumn { table, .. } => Some((*table, 3)),
            Ast::AlterRename { table, .. }
            | Ast::AlterRenameColumn { table, .. }
            | Ast::AlterDropColumn { table, .. } => Some((*table, 3)),
            #[cfg(feature = "alter_constraints")]
            Ast::AlterConstraint { table, .. } => Some((*table, 3)),
            _ => None,
        };
        let Some((h, what)) = target else {
            return Ok(None);
        };
        let t = name_of(h);
        // A shadow table may not be written, dropped, altered or
        // given triggers (the pin shell's defensive mode); nor
        // indexed here (the pin allows it, but hipp's R*Tree writes
        // would not maintain the index).
        // `PRAGMA writable_schema` (a `.dump` replayed) writes them.
        // (A shadow name no table has is "no such table".)
        if self.catalog.is_shadow(ca, t)
            && self.catalog.taken(ca, t).is_some()
            && !(what == 0 && self.prag.writable_schema)
        {
            let n = Nm(t);
            return Err(if what == 1 {
                says!(arena, ShadowNoDrop, "table {n} may not be dropped")
            } else if cfg!(feature = "error_text") && what == 3 {
                says!(arena, ShadowReadOnly, "table {n} may not be altered")
            } else if cfg!(feature = "error_text") && what == 4 {
                says!(
                    arena,
                    ShadowReadOnly,
                    "cannot create triggers on shadow tables"
                )
            } else {
                says!(arena, ShadowReadOnly, "table {n} may not be modified")
            });
        }
        let Some(v) = self.catalog.find_vtab(ca, t) else {
            return Ok(None);
        };
        match what {
            // xDestroy needs the module (the pin's "no such module").
            1 => {
                let tab = v.tab.clone().map_err(vt_err)?;
                #[cfg(feature = "fts4")]
                let tab = self.ft3_complete(t, tab)?;
                Ok(Some(Plan::Vtab(Box::new(VtPlan::Drop {
                    name: copy_vec(t),
                    tab: Some(tab),
                }))))
            }
            4 => Err(says!(
                arena,
                VtabNotIndexable,
                "cannot create triggers on virtual tables"
            )),
            2 => Err(vt_err(SchemaKind::VtabNotIndexable)),
            #[cfg(any(feature = "rtree", feature = "fts5"))]
            3 if matches!(ast, Ast::AlterRename { .. }) => self.plan_vtab_rename(arena, ast, t, v),
            #[cfg(feature = "error_text")]
            3 if matches!(ast, Ast::AlterDropColumn { .. }) => Err(says!(
                arena,
                VtabNotAlterable,
                "cannot drop column from virtual table \"{}\"",
                Nm(t)
            )),
            #[cfg(feature = "error_text")]
            3 if matches!(ast, Ast::AlterRenameColumn { .. }) => Err(says!(
                arena,
                VtabNotAlterable,
                "cannot rename columns of virtual table \"{}\"",
                Nm(t)
            )),
            3 => Err(vt_err(SchemaKind::VtabNotAlterable)),
            _ => {
                let tab = v.tab.clone().map_err(vt_err)?;
                if !tab.module.writable() {
                    return Err(says!(
                        arena,
                        VtabReadOnly,
                        "table {} may not be modified",
                        Nm(t)
                    ));
                }
                #[cfg(feature = "fts4")]
                let tab = self.ft3_complete(t, tab)?;
                // An index on a shadow table (one the pin made) would
                // not be maintained by these writes.
                #[cfg(any(feature = "rtree", feature = "fts5"))]
                for sfx in created_shadows(&tab).iter() {
                    let mut n = copy_vec(t);
                    n.extend_from_slice(sfx);
                    if self
                        .catalog
                        .indexes_for(ca, n.as_slice())
                        .any(|i| i.sql.is_some())
                    {
                        return Err(Error::Unsupported);
                    }
                }
                #[cfg(feature = "fts5")]
                if tab.is_fts() {
                    return self.plan_fts5_write(arena, ast, t, tab).map(Some);
                }
                #[cfg(feature = "rtree")]
                {
                    self.plan_rtree_write(arena, ast, t, tab).map(Some)
                }
                #[cfg(not(feature = "rtree"))]
                {
                    let _ = tab;
                    Err(vt_err(SchemaKind::VtabReadOnly))
                }
            }
        }
    }

    /// Plan `ALTER TABLE vt RENAME TO new` of R*Tree or fts5 table
    /// `vt` (another module's table cannot be renamed here; without
    /// `vtab_alter` neither can one while the schema has views or
    /// triggers, whose text the pin would edit too).
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    fn plan_vtab_rename(
        &self,
        arena: &Arena,
        ast: &Ast,
        t: &[u8],
        v: &crate::schema::VtabDef,
    ) -> Result<Option<Plan>, S::Error> {
        let Ast::AlterRename { to, .. } = ast else {
            return Err(Error::Unsupported);
        };
        let Ok(sfxs) = v.tab.as_ref().map(shadow_suffixes) else {
            return Err(vt_err(SchemaKind::VtabNotAlterable));
        };
        #[cfg(not(feature = "vtab_alter"))]
        {
            #[cfg(feature = "triggers")]
            let trig = !self.catalog.triggers.is_empty();
            #[cfg(not(feature = "triggers"))]
            let trig = false;
            if trig || !self.catalog.views.is_empty() {
                return Err(vt_err(SchemaKind::VtabNotAlterable));
            }
        }
        let new = handle_bytes(arena, *to);
        reserved_name::<S::Error>(arena, new)?;
        self.shadow_name_free(arena, new)?;
        let ca = &self.catalog_arena;
        for sfx in core::iter::once(b"" as &[u8]).chain(sfxs.iter().copied()) {
            let mut n = copy_vec(new);
            n.extend_from_slice(sfx);
            if self.catalog.taken(ca, n.as_slice()).is_some() {
                return Err(vt_err(SchemaKind::DuplicateTable));
            }
        }
        Ok(Some(Plan::Vtab(Box::new(VtPlan::Rename {
            old: copy_vec(t),
            new: copy_vec(new),
        }))))
    }

    /// An INSERT's RETURNING list over virtual table `name`'s new row.
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    pub(super) fn plan_vtab_returning(
        &self,
        arena: &Arena,
        name: &[u8],
        tab: &VTab,
        returning: &AVec<SelectItem>,
    ) -> Result<AVec<RExpr>, S::Error> {
        let mut cols = AVec::new();
        for c in tab.cols.iter() {
            cols.push((c.name.clone(), c.affinity()));
        }
        let mut src = SourceDesc::new(copy_vec(name), cols, None, true);
        if tab.visible() < tab.cols.len() {
            src.vt_visible = tab.visible();
        }
        let (mut srcs, mut offs) = (AVec::new(), AVec::new());
        srcs.push(src);
        offs.push(0);
        self.plan_returning_in(arena, srcs, offs, returning)
    }

    #[cfg(any(feature = "rtree", feature = "fts5"))]
    /// `SELECT *, <extra> FROM <target> WHERE <filter>`, planned: the
    /// rows an UPDATE or DELETE of a virtual table writes. (`own`: how
    /// many of `extra` are the table's own columns.)
    pub(super) fn vt_change_select(
        &self,
        arena: &Arena,
        ast: &Ast,
        alias: Option<crate::arena::ABytes>,
        filter: Option<Expr>,
        extra: AVec<Expr>,
        own: usize,
    ) -> Result<crate::query::SubPlan, S::Error> {
        let (Ast::Update { table, .. } | Ast::Delete { table, .. }) = ast else {
            return Err(Error::Unsupported);
        };
        let mut sel = crate::sql::parser::star_select(*table, alias, filter, extra, arena);
        // UPDATE ... FROM (v0.16 review fix: refused): the table's own
        // columns (`t.*`) and rowid, the FROM sources joined first (the
        // pin's plan probes the table per joined row, so rows are
        // written in the join's order).
        if let Ast::Update { from, .. } = ast
            && !from.is_empty()
        {
            let q = alias.unwrap_or(*table);
            if let Some(it) = sel.items.as_mut_slice().first_mut() {
                *it = SelectItem::TableStar(q);
            }
            for it in sel.items.as_mut_slice().iter_mut().skip(1).take(own) {
                if let SelectItem::Expr(Expr::Column { table: t, .. }, ..) = it {
                    *t = Some(q);
                }
            }
            let mut srcs = from.clone();
            for mut f in core::mem::take(&mut sel.from).into_iter() {
                f.kind = crate::sql::JoinKind::Inner;
                srcs.push(f);
            }
            sel.from = srcs;
        }
        self.plan_subquery(&sel, arena, &[])
    }

    fn plan_create_vtab(
        &self,
        arena: &Arena,
        name: &[u8],
        if_not_exists: bool,
        module: &[u8],
        args: &AVec<crate::arena::ABytes>,
        text: crate::arena::ABytes,
    ) -> Result<Plan, S::Error> {
        reserved_name::<S::Error>(arena, name)?;
        // (An attached or TEMP one needs `vtab_db`.)
        #[cfg(all(feature = "attach", not(feature = "vtab_db")))]
        if self.alias.is_some() {
            return Err(Error::Unsupported);
        }
        let ca = &self.catalog_arena;
        match self.catalog.taken(ca, name) {
            Some(true) => {
                return Err(says!(
                    arena,
                    DuplicateIndex,
                    "there is already an index named {}",
                    Nm(name)
                ));
            }
            Some(false) if if_not_exists => return Ok(Plan::Vtab(Box::new(VtPlan::Noop))),
            Some(false) => {
                return Err(says!(
                    @at name;
                    arena,
                    DuplicateTable,
                    "{} {} already exists",
                    if self.catalog.find_view(ca, name).is_some() {
                        "view"
                    } else {
                        "table"
                    },
                    Nm(name)
                ));
            }
            None => {}
        }
        self.shadow_name_free(arena, name)?;
        let m = Module::lookup(module)
            .filter(|m| m.creatable())
            .ok_or_else(|| says!(arena, NoSuchModule, "no such module: {}", Nm(module)))?;
        let mut spans: AVec<&[u8]> = AVec::new();
        for a in args.iter() {
            spans.push(handle_bytes(arena, *a));
        }
        let tab = m.connect(name, spans.as_slice(), true);
        // (The pin's xCreate runs when the statement does.)
        #[cfg(feature = "fts4")]
        if let Err(SchemaKind::Fts4Definition) = tab
            && let Err(z) = m.fts3_check(name, spans.as_slice())
        {
            return Ok(Plan::Vtab(Box::new(VtPlan::Refused(z))));
        }
        let tab = tab.map_err(|k| {
            #[cfg(feature = "error_text")]
            crate::vtab::note_connect(arena, m, name, spans.as_slice(), k);
            vt_err(k)
        })?;
        #[cfg(feature = "fts4")]
        let tab = match self.ft3_connect(name, tab)? {
            Ok(t) => t,
            Err(z) => return Ok(Plan::Vtab(Box::new(VtPlan::Refused(z)))),
        };
        // `fts5vocab(db, t, type)`, `fts4aux(db, t)`: a TEMP table's.
        #[cfg(feature = "fts5")]
        if tab.vocab.is_some() && !tab.schema.is_empty() && !self.is_temp {
            let (kind, z): (_, &[u8]) = if m == Module::Fts5Vocab {
                (
                    SchemaKind::Fts5Definition,
                    b"wrong number of vtable arguments",
                )
            } else {
                #[cfg(feature = "fts4")]
                {
                    (
                        SchemaKind::Fts4Definition,
                        b"invalid arguments to fts4aux constructor",
                    )
                }
                #[cfg(not(feature = "fts4"))]
                (SchemaKind::Fts5Definition, b"")
            };
            self.env.notes.note(kind, &[z]);
            return Err(vt_err(kind));
        }
        // dbstat's schema argument must name a database (v0.16 review
        // fix: the pin's "no such database"; hipp made a table that
        // read no rows).
        if m == Module::Dbstat && !tab.schema.is_empty() {
            let d = tab.schema.as_slice();
            // (The TEMP or attached database does not see the others:
            // `route_attach` checked it.)
            #[cfg(feature = "attach")]
            let attached = self.is_temp || self.alias.is_some() || self.att_index(d).is_some();
            #[cfg(not(feature = "attach"))]
            let attached = false;
            if !(eq_ci(d, b"main") || eq_ci(d, b"temp") || attached) {
                return Err(says!(arena, UnknownDatabase, "no such database: {}", Nm(d)));
            }
        }
        // The shadow tables xCreate makes must be free (v0.16 review
        // fix: hipp wrote a second `r_node` beside the user's table,
        // a schema the pin refuses as malformed).
        #[cfg(any(feature = "rtree", feature = "fts5"))]
        for sfx in created_shadows(&tab).iter() {
            let mut n = copy_vec(name);
            n.extend_from_slice(sfx);
            if self.catalog.taken(ca, n.as_slice()).is_some() {
                return Err(says!(
                    arena,
                    DuplicateTable,
                    "table \"{}\" already exists",
                    Nm(n.as_slice())
                ));
            }
        }
        let mut stored = copy_vec(b"CREATE VIRTUAL TABLE ");
        stored.extend_from_slice(handle_bytes(arena, text));
        Ok(Plan::Vtab(Box::new(VtPlan::Create {
            name: copy_vec(name),
            sql: stored,
            tab,
        })))
    }
}

impl VtPlan {
    /// How many columns the statement returns (RETURNING).
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    pub(super) fn returns(&self) -> usize {
        match self {
            #[cfg(feature = "rtree")]
            VtPlan::Write(w) => w.returning.len(),
            #[cfg(feature = "fts5")]
            VtPlan::Fts5Write(w) => w.returning.len(),
            _ => 0,
        }
    }
}

impl<S: Storage> Statement<'_, S> {
    /// Run a `Plan::Vtab` statement.
    pub(super) async fn step_vtab(&mut self) -> Result<Step, S::Error> {
        if self.phase == Phase::Done {
            return Ok(Step::Done);
        }
        // An INSERT ... RETURNING: its rows, served one per step.
        #[cfg(any(feature = "rtree", feature = "fts5"))]
        if matches!(&self.plan, Plan::Vtab(p) if p.returns() > 0) {
            if !self.ret_loaded {
                if let Err(e) = self.exec_vtab().await {
                    return Err(self.write_failed(e).await);
                }
                self.ret_loaded = true;
                self.ret_pos = 0;
            }
            return Ok(self.serve_returning());
        }
        let r = self.exec_vtab().await;
        match r {
            Ok(()) => {
                self.phase = Phase::Done;
                Ok(Step::Done)
            }
            #[cfg(feature = "rtree")]
            Err(e) if matches!(&self.plan, Plan::Vtab(p) if matches!(**p, VtPlan::Write(_))) => {
                Err(self.write_failed(e).await)
            }
            #[cfg(feature = "fts5")]
            Err(e) if matches!(&self.plan, Plan::Vtab(p) if matches!(**p, VtPlan::Fts5Write(_))) => {
                Err(self.write_failed(e).await)
            }
            Err(e) => {
                abort_write!(self, &e);
                // (A rename's checks read the catalog of the new names.)
                #[cfg(any(feature = "rtree", feature = "fts5"))]
                if matches!(&self.plan, Plan::Vtab(p) if matches!(**p, VtPlan::Rename { .. })) {
                    let _ = self.conn.rebuild_catalog().await;
                }
                Err(e)
            }
        }
    }

    async fn exec_vtab(&mut self) -> Result<(), S::Error> {
        let Plan::Vtab(p) = &self.plan else {
            return Err(Error::Unsupported);
        };
        match &**p {
            VtPlan::Noop => Ok(()),
            #[cfg(feature = "fts4")]
            VtPlan::Refused(z) => {
                let kind = SchemaKind::Fts4Definition;
                self.conn.env.notes.note(kind, &[z.as_slice()]);
                Err(vt_err(kind))
            }
            VtPlan::RawRow { name, sql } => {
                let (name, sql) = (name.clone(), sql.clone());
                self.insert_schema_row(
                    b"table",
                    name.as_slice(),
                    name.as_slice(),
                    0,
                    Some(sql.as_slice()),
                )
                .await?;
                self.conn.pager.bump_schema_cookie();
                if !self.conn.explicit_txn {
                    auto_commit!(self.conn)?;
                }
                Ok(())
            }
            VtPlan::Create { name, sql, tab } => {
                let (name, sql, tab) = (name.clone(), sql.clone(), tab.clone());
                self.insert_schema_row(
                    b"table",
                    name.as_slice(),
                    name.as_slice(),
                    0,
                    Some(sql.as_slice()),
                )
                .await?;
                #[cfg(feature = "rtree")]
                if let Module::Rtree { .. } = tab.module {
                    self.rtree_create(name.as_slice(), &tab).await?;
                }
                #[cfg(feature = "fts5")]
                if tab.is_fts() {
                    self.fts5_create(name.as_slice(), &tab).await?;
                }
                let _ = tab;
                self.conn.pager.bump_schema_cookie();
                if !self.conn.explicit_txn {
                    auto_commit!(self.conn)?;
                }
                Ok(())
            }
            VtPlan::Drop { name, tab } => {
                let (name, tab) = (name.clone(), tab.clone());
                self.drop_vtab(name.as_slice(), tab.as_ref()).await
            }
            #[cfg(feature = "rtree")]
            VtPlan::Write(_) => self.exec_rtree_write().await,
            #[cfg(feature = "fts5")]
            VtPlan::Fts5Write(_) => self.exec_fts5_write().await,
            #[cfg(any(feature = "rtree", feature = "fts5"))]
            VtPlan::Rename { old, new } => {
                let (old, new) = (old.clone(), new.clone());
                let r = self.rename_vtab(old.as_slice(), new.as_slice()).await;
                #[cfg(feature = "fts5")]
                if r.is_err() {
                    self.conn.fts5_renamed(new.as_slice(), old.as_slice());
                }
                r
            }
        }
    }

    /// Rename R*Tree or fts5 table `old` and its shadow tables: each
    /// schema row's name and the name token of its text, which takes
    /// the pin's quoted form (`CREATE VIRTUAL TABLE "new" USING ...`,
    /// `CREATE TABLE "new_node"(...)`). An fts5 table's pending terms
    /// follow it. The views, triggers and foreign keys that name the
    /// table are edited as for an ordinary one (`session::alter`,
    /// leaf `vtab_alter`).
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    async fn rename_vtab(&mut self, old: &[u8], new: &[u8]) -> Result<(), S::Error> {
        let tab = self
            .conn
            .catalog
            .find_vtab(&self.conn.catalog_arena, old)
            .and_then(|v| v.tab.as_ref().ok())
            .cloned()
            .ok_or(vt_err(SchemaKind::VtabNotAlterable))?;
        let sfxs = shadow_suffixes(&tab);
        // fts5's xRename syncs the table first.
        #[cfg(feature = "fts5")]
        if let Some(cfg) = tab.fts.as_deref() {
            self.conn.fts5_sync_one(old, cfg).await?;
            self.conn.fts5_renamed(old, new);
        }
        #[cfg(feature = "fts4")]
        if tab.fts3.is_some() {
            self.conn.ft3_sync_one(old).await?;
            self.conn.fts5_renamed(old, new);
        }
        let arena = Arena::new(
            crate::error::Scope::Statement,
            self.conn.cfg.stmt_init,
            self.conn.cfg.stmt_max,
        )
        .with_functions(&self.conn.env.notes);
        // `PRAGMA legacy_alter_table`: no other object's body changes.
        #[cfg(feature = "pragma_settings")]
        let legacy = self.conn.setting(super::settings::Flag::LegacyAlterTable);
        #[cfg(not(feature = "pragma_settings"))]
        let legacy = false;
        #[cfg(not(all(feature = "temp_triggers", feature = "vtab_alter")))]
        {
            // TEMP texts that may read it (`temp_views_read`).
            #[cfg(feature = "temp_triggers")]
            let (read, _) = (self.conn.alter_env().is_some(), &arena);
            #[cfg(not(feature = "temp_triggers"))]
            let read = self.conn.temp_views_read(old, &arena);
            if !legacy && read {
                return Err(Error::Unsupported);
            }
        }
        #[cfg(feature = "vtab_alter")]
        let op = super::alter::AlterOp::Rename { new: copy_vec(new) };
        // (As in `exec_alter16`: functions are not asked whether they
        // are safe, and the TEMP database's texts change too.)
        #[cfg(any(feature = "functions", feature = "pragma_settings"))]
        let any_fn = self.conn.env.notes.allow_any();
        #[cfg(all(feature = "temp_triggers", feature = "vtab_alter"))]
        let (mut own, side) = (
            Box::pin(self.conn.own_texts(legacy)).await?,
            Box::pin(self.conn.alter_temp(old, &op, legacy)).await?,
        );
        let named = |sfx: &[u8]| {
            let mut n = copy_vec(new);
            n.extend_from_slice(sfx);
            n
        };
        // `t`'s or a shadow table's: the suffix.
        let sfx_of = |n: &[u8]| -> Option<AVec<u8>> {
            let rest = n.get(old.len()..)?;
            let ours = rest.is_empty() || sfxs.iter().any(|s| eq_ci(s, rest));
            (eq_ci(&n[..old.len()], old) && ours).then(|| copy_vec(rest))
        };
        // (the row, its new name, table and text).
        type Edit = (usize, AVec<u8>, AVec<u8>, Option<AVec<u8>>);
        let mut edits: AVec<Edit> = AVec::new();
        let rows = Box::pin(super::alter::schema_rows(self.conn)).await?;
        for (i, row) in rows.iter().enumerate() {
            let sfx = sfx_of(row.tbl.as_slice());
            let Some(sql) = &row.sql else {
                // A shadow table's automatic index (fts4's `%_segdir`).
                if let Some(sfx) = sfx {
                    let tbl = named(sfx.as_slice());
                    let mut n = copy_vec(b"sqlite_autoindex_");
                    n.extend_from_slice(tbl.as_slice());
                    let at = (n.len() + old.len()).saturating_sub(new.len());
                    n.extend_from_slice(row.name.as_slice().get(at..).unwrap_or(&[]));
                    edits.push((i, n, tbl, None));
                }
                continue;
            };
            let sql = sql.as_slice();
            if eq_ci(row.ty.as_slice(), b"table")
                && let Some(sfx) = &sfx
            {
                let head: &[u8] = if sfx.is_empty() {
                    b"CREATE VIRTUAL TABLE "
                } else {
                    b"CREATE TABLE "
                };
                let end = crate::sql::parser::token_end(sql, head.len().min(sql.len()));
                let name = named(sfx.as_slice());
                let mut text = copy_vec(head);
                text.extend_from_slice(super::alter::quoted(name.as_slice()).as_slice());
                text.extend_from_slice(sql.get(end..).unwrap_or(&[]));
                edits.push((i, name.clone(), name, Some(text)));
                continue;
            }
            // An index the pin made on a shadow table.
            #[cfg(not(feature = "vtab_alter"))]
            if sfx.is_some() {
                return Err(Error::Unsupported);
            }
            #[cfg(feature = "vtab_alter")]
            {
                #[cfg(feature = "temp_triggers")]
                if let Some(t) = own.as_mut().filter(|_| super::alter::texts::is_text(row)) {
                    let (tbl, text) = t.edit(row, old, &op).await?;
                    edits.push((i, row.name.clone(), tbl, Some(text)));
                    continue;
                }
                let ckpt = arena.checkpoint();
                // An index on a shadow table (made by the pin).
                if eq_ci(row.ty.as_slice(), b"index")
                    && let Some(sfx) = &sfx
                {
                    let tbl = named(sfx.as_slice());
                    let op = super::alter::AlterOp::Rename { new: tbl.clone() };
                    let text = self.edit_row(&arena, row, sql, row.tbl.as_slice(), &op, legacy)?;
                    arena.rewind(ckpt);
                    edits.push((i, row.name.clone(), tbl, text));
                    continue;
                }
                let text = self.edit_row(&arena, row, sql, old, &op, legacy)?;
                arena.rewind(ckpt);
                if text.as_ref().is_some_and(|t| t.as_slice() != sql) {
                    edits.push((i, row.name.clone(), row.tbl.clone(), text));
                }
            }
        }
        super::alter::write_rows(self.conn, rows.as_slice(), edits.as_slice(), None).await?;
        self.conn.rebuild_catalog().await?;
        #[cfg(feature = "vtab_alter")]
        {
            #[cfg(feature = "temp_triggers")]
            let own = match own {
                Some(t) => {
                    Box::pin(self.conn.own_texts_end(t, &op)).await?;
                    true
                }
                None => false,
            };
            #[cfg(not(feature = "temp_triggers"))]
            let own = false;
            if !own && !legacy {
                self.conn.check_texts(
                    &arena,
                    rows.as_slice(),
                    #[cfg(feature = "error_text")]
                    op.after(),
                )?;
            }
            #[cfg(feature = "temp_triggers")]
            if let Some(t) = side {
                Box::pin(self.conn.alter_temp_end(t, &op)).await?;
            }
        }
        #[cfg(any(feature = "functions", feature = "pragma_settings"))]
        drop(any_fn);
        if !self.conn.explicit_txn {
            auto_commit!(self.conn)?;
        }
        Ok(())
    }

    /// DROP TABLE of a virtual table: its schema row, then (xDestroy)
    /// each shadow table in the pin's order.
    async fn drop_vtab(&mut self, name: &[u8], tab: Option<&VTab>) -> Result<(), S::Error> {
        let mut gone = AVec::new();
        {
            let mut cursor = ScanCursor::new(1);
            let mut buf = AVec::new();
            while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
                let hit = matches!(values.as_slice().first(), Some(Value::Text(t)) if eq_ci(t, b"table"))
                    && matches!(values.as_slice().get(1), Some(Value::Text(n)) if eq_ci(n, name));
                if hit {
                    gone.push(rowid);
                }
            }
        }
        for r in gone.iter() {
            btree::btree_delete(&mut self.conn.pager, 1, *r).await?;
        }
        #[cfg(feature = "rtree")]
        if tab.is_some_and(|t| matches!(t.module, Module::Rtree { .. })) {
            for sfx in [b"_node" as &[u8], b"_rowid", b"_parent"] {
                let mut sname = copy_vec(name);
                sname.extend_from_slice(sfx);
                self.drop_plain_table(sname.as_slice()).await?;
            }
        }
        #[cfg(feature = "fts5")]
        if let Some(t) = tab
            && t.is_fts()
        {
            self.fts5_forget(name);
            for sfx in Self::fts5_shadows(t).iter() {
                let mut sname = copy_vec(name);
                sname.extend_from_slice(sfx);
                self.drop_plain_table(sname.as_slice()).await?;
            }
        }
        let _ = tab;
        self.drop_table_end().await
    }

    /// The tree at root page `from` moved to `to`, for the shadow
    /// tables (and their index) still to drop.
    #[cfg(all(feature = "autovacuum", any(feature = "rtree", feature = "fts5")))]
    fn root_moved(&mut self, from: u32, to: u32) {
        let c = &mut self.conn.catalog;
        if let Some(t) = c.tables.as_mut_slice().iter_mut().find(|t| t.root == from) {
            t.root = to;
        }
        #[cfg(feature = "fts4")]
        if let Some(i) = c.indexes.as_mut_slice().iter_mut().find(|i| i.root == from) {
            i.root = to;
        }
    }

    /// Drop the ordinary table `name` (no indexes but an automatic
    /// one, no triggers): its schema row and its pages, as DROP TABLE
    /// does.
    #[cfg(any(feature = "rtree", feature = "fts5"))]
    async fn drop_plain_table(&mut self, name: &[u8]) -> Result<(), S::Error> {
        #[cfg(feature = "fts4")]
        self.drop_autoindex(name).await?;
        let Some(root) = self
            .conn
            .catalog
            .find(&self.conn.catalog_arena, name)
            .map(|t| t.root)
        else {
            return Ok(());
        };
        let mut gone = AVec::new();
        {
            let mut cursor = ScanCursor::new(1);
            let mut buf = AVec::new();
            while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
                let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
                if matches!(values.as_slice().get(1), Some(Value::Text(n)) if eq_ci(n, name)) {
                    gone.push(rowid);
                }
            }
        }
        for r in gone.iter() {
            btree::btree_delete(&mut self.conn.pager, 1, *r).await?;
        }
        #[cfg(feature = "autovacuum")]
        if self.conn.pager.autovac() {
            let moved = crate::autovac::drop_tree(&mut self.conn.pager, root).await?;
            if moved != 0 {
                crate::autovac::schema_set_root(&mut self.conn.pager, moved, root).await?;
                self.root_moved(moved, root);
            }
            return Ok(());
        }
        btree::clear_tree(&mut self.conn.pager, root, true).await?;
        Ok(())
    }

    /// Drop the automatic index of table `name`, if it has one (an
    /// fts3 / fts4 table's `%_segdir`).
    #[cfg(feature = "fts4")]
    async fn drop_autoindex(&mut self, name: &[u8]) -> Result<(), S::Error> {
        let ca = &self.conn.catalog_arena;
        let Some(root) = self
            .conn
            .catalog
            .indexes_for(ca, name)
            .map(|i| i.root)
            // (A WITHOUT ROWID table's key is the table itself.)
            .find(|r| {
                self.conn
                    .catalog
                    .find(ca, name)
                    .is_none_or(|t| t.root != *r)
            })
        else {
            return Ok(());
        };
        let mut gone = None;
        let mut cursor = ScanCursor::new(1);
        let mut buf = AVec::new();
        while let Some(rowid) = cursor.next_row_into(&mut self.conn.pager, &mut buf).await? {
            let values = crate::record::decode_record::<S::Error>(buf.as_slice(), 5)?;
            if matches!(values.as_slice(), [Value::Text(ty), _, Value::Text(t), ..]
                if eq_ci(ty, b"index") && eq_ci(t, name))
            {
                gone = Some(rowid);
            }
        }
        if let Some(r) = gone {
            btree::btree_delete(&mut self.conn.pager, 1, r).await?;
        }
        #[cfg(feature = "autovacuum")]
        if self.conn.pager.autovac() {
            let moved = crate::autovac::drop_tree(&mut self.conn.pager, root).await?;
            if moved != 0 {
                crate::autovac::schema_set_root(&mut self.conn.pager, moved, root).await?;
                self.root_moved(moved, root);
            }
            return Ok(());
        }
        btree::clear_tree(&mut self.conn.pager, root, true).await?;
        Ok(())
    }

    /// The rows of virtual-table source `sp` for the row `row`
    /// (enclosing values, the sources before it, the rest NULL):
    /// its filter arguments evaluated, then its module's cursor read
    /// to the end (at most `need` rows).
    pub(super) async fn vtab_rows(
        &mut self,
        sp: &SourcePlan,
        vt: &VtSrc,
        row: &RowData,
        need: Option<usize>,
    ) -> Result<VRows, S::Error> {
        if vt.in_mask != 0 {
            let (rows, e) = Box::pin(self.vtab_in(sp, vt, row, need)).await?;
            return whole(rows, e, need);
        }
        let argv = self.vtab_argv(sp, row).await?;
        self.vtab_rows_of(vt, argv, row, need).await
    }

    /// The rows of source `sp` with IN arguments (`VtSrc::in_mask`):
    /// one filter per combination of their values, the last
    /// argument's fastest, the loop stopping at `need` rows; with the
    /// error a filter met after the rows before it (v0.17 review fix:
    /// `arg IN ('t')` read nothing).
    async fn vtab_in(
        &mut self,
        sp: &SourcePlan,
        vt: &VtSrc,
        row: &RowData,
        need: Option<usize>,
    ) -> Result<(VRows, Option<Error<S::Error>>), S::Error> {
        let mut argv = self.vtab_argv(sp, row).await?;
        // Each IN argument's distinct non-NULL values, sorted (the
        // pin's ephemeral IN index), and the one in use.
        let mut lists: AVec<(usize, AVec<OwnedValue>, usize)> = AVec::new();
        let args = sp
            .derived
            .as_deref()
            .and_then(|d| d.values.as_slice().first());
        for (k, e) in args.into_iter().flat_map(|a| a.iter()).enumerate() {
            if (vt.in_mask >> k.min(7)) & 1 == 0 || k > 7 {
                continue;
            }
            let vs = self.in_values(e, row).await?;
            if vs.is_empty() {
                return Ok((AVec::new(), None));
            }
            lists.push((k, vs, 0));
        }
        let mut out = AVec::new();
        loop {
            for (k, vs, i) in lists.iter() {
                if let (Some(s), Some(v)) = (argv.as_mut_slice().get_mut(*k), vs.as_slice().get(*i))
                {
                    *s = v.clone();
                }
            }
            let r = match vt.tab.module {
                #[cfg(feature = "temp_triggers")]
                Module::Pragma { .. } if self.asks_main(vt) => {
                    self.ask_main(vt, argv.clone(), None).await
                }
                #[cfg(feature = "attach")]
                Module::Pragma { quick } => self.integrity_tvf(argv.as_slice(), quick).await,
                #[cfg(feature = "vtab_db")]
                _ if vt.db != 0 => self.vt_away(vt, argv.as_slice(), need).await,
                #[cfg(feature = "fts4")]
                Module::Fts3 { .. } => self.ft3_filter(vt, argv.as_slice(), need).await,
                _ => {
                    let a = argv.clone();
                    self.vtab_rows_of(vt, a, row, need).await.map(|r| (r, None))
                }
            };
            match r {
                Ok((rows, e)) => {
                    for x in rows {
                        out.push(x);
                    }
                    if e.is_some() {
                        return Ok((out, e));
                    }
                }
                Err(e) if out.is_empty() => return Err(e),
                Err(e) => return Ok((out, Some(e))),
            }
            if need.is_some_and(|n| out.len() >= n) {
                return Ok((out, None));
            }
            // The next combination.
            let mut j = lists.len();
            loop {
                let Some(l) = j
                    .checked_sub(1)
                    .and_then(|i| lists.as_mut_slice().get_mut(i))
                else {
                    return Ok((out, None));
                };
                j -= 1;
                l.2 += 1;
                if l.2 < l.1.len() {
                    break;
                }
                l.2 = 0;
            }
        }
    }

    /// Keep the error `e` to report after a cursor's rows (an earlier
    /// cursor's comes first): whether one waits.
    fn defer(&mut self, e: Option<Error<S::Error>>) -> bool {
        let some = e.is_some();
        if self.deferred.is_none() {
            self.deferred = e;
        }
        some
    }

    /// Source `sp`'s filter arguments (the pin's xFilter `argv`),
    /// evaluated for the row `row`.
    async fn vtab_argv(
        &mut self,
        sp: &SourcePlan,
        row: &RowData,
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let mut argv = AVec::new();
        if let Some(d) = sp.derived.as_deref()
            && let Some(r) = d.values.as_slice().first()
        {
            for a in r.iter() {
                argv.push(self.eval_row_sub(a, row).await?);
            }
        }
        Ok(argv)
    }

    /// Open a cursor on virtual-table source `sp` for the row `row`
    /// (v0.17, the pin's xFilter): its arguments evaluated now, its
    /// rows read one at a time by `vtab_next` — generate_series
    /// computes each value as it is asked for, an R*Tree walks its
    /// nodes as its search reaches them; the other modules compute
    /// their rows here (at most `need`) and hand them out in order.
    pub(super) async fn vtab_open(
        &mut self,
        sp: &SourcePlan,
        vt: &VtSrc,
        row: &RowData,
        need: Option<usize>,
    ) -> Result<VtCur, S::Error> {
        if vt.in_mask != 0 {
            let (rows, e) = Box::pin(self.vtab_in(sp, vt, row, need)).await?;
            return Ok(VtCur::Rows(rows, 0, self.defer(e)));
        }
        let argv = self.vtab_argv(sp, row).await?;
        #[cfg(feature = "vtab_db")]
        if vt.away() {
            let (rows, e) = self.vt_away(vt, argv.as_slice(), need).await?;
            return Ok(VtCur::Rows(rows, 0, self.defer(e)));
        }
        Ok(match vt.tab.module {
            Module::Series => VtCur::Series(crate::vtab::SeriesCursor::filter(
                vt.idx_num,
                argv.as_slice(),
            )),
            #[cfg(feature = "rtree")]
            Module::Rtree { .. } => {
                VtCur::Rtree(Box::new(self.rtree_open(vt, argv.as_slice()).await?))
            }
            #[cfg(feature = "attach")]
            Module::Pragma { quick } => {
                #[cfg(feature = "temp_triggers")]
                let (rows, e) = if self.asks_main(vt) {
                    self.ask_main(vt, argv, need).await?
                } else {
                    self.integrity_tvf(argv.as_slice(), quick).await?
                };
                #[cfg(not(feature = "temp_triggers"))]
                let (rows, e) = self.integrity_tvf(argv.as_slice(), quick).await?;
                VtCur::Rows(rows, 0, self.defer(e))
            }
            // (Rows before a damaged one are read.)
            #[cfg(feature = "fts4")]
            Module::Fts3 { .. } if vt.ors.is_empty() => {
                let (rows, e) = self.ft3_filter(vt, argv.as_slice(), need).await?;
                VtCur::Rows(rows, 0, self.defer(e))
            }
            _ => VtCur::Rows(self.vtab_rows_of(vt, argv, row, need).await?, 0, false),
        })
    }

    /// The cursor's next row appended to `out` (its columns, then its
    /// rowid; the pin's xColumn / xRowid, then xNext), or false at
    /// its end (xEof).
    pub(super) async fn vtab_next(
        &mut self,
        c: &mut VtCur,
        ncols: usize,
        out: &mut RowData,
    ) -> Result<bool, S::Error> {
        use crate::vtab::VtCursor;
        match c {
            VtCur::Series(c) => {
                if c.eof() {
                    return Ok(false);
                }
                for i in 0..ncols {
                    out.vals.push(c.column(i));
                }
                out.rowids.push(Some(c.rowid()));
                c.next();
            }
            #[cfg(feature = "rtree")]
            VtCur::Rtree(c) => {
                let Some((vals, rowid)) = self.rtree_next(c).await? else {
                    return Ok(false);
                };
                for v in vals {
                    out.vals.push(v);
                }
                out.rowids.push(rowid);
            }
            VtCur::Rows(rows, pos, err) => {
                let Some((vals, rowid)) = rows.as_slice().get(*pos) else {
                    if core::mem::take(err) {
                        return Err(self.deferred.take().unwrap_or(Error::Unsupported));
                    }
                    return Ok(false);
                };
                *pos += 1;
                for v in vals.iter() {
                    out.vals.push(v.clone());
                }
                out.rowids.push(*rowid);
            }
        }
        Ok(true)
    }

    /// Whether main computes the rows of `vt`, a table-valued function
    /// that reads every database, for this statement of another one
    /// (`trigger::xdb::MainFn`).
    #[cfg(feature = "temp_triggers")]
    fn asks_main(&self, vt: &VtSrc) -> bool {
        self.conn.reaches_main()
            && match vt.tab.module {
                Module::Dbstat | Module::Pragma { .. } => true,
                #[cfg(feature = "pragma_tables")]
                Module::PragFn => true,
                _ => false,
            }
    }

    #[cfg(feature = "temp_triggers")]
    async fn ask_main(
        &mut self,
        vt: &VtSrc,
        argv: AVec<OwnedValue>,
        need: Option<usize>,
    ) -> Result<(VRows, Option<Error<S::Error>>), S::Error> {
        let vt = vt.clone();
        self.conn
            .call_main(super::trigger::xdb::MainFn { vt, argv, need })
            .await
    }

    /// The rows of `f`, whose statement runs on another database, and
    /// an error met after them (on main).
    #[cfg(feature = "temp_triggers")]
    pub(super) async fn main_fn_rows(
        &mut self,
        f: &super::trigger::xdb::MainFn,
    ) -> Result<(VRows, Option<Error<S::Error>>), S::Error> {
        let argv = f.argv.as_slice();
        match f.vt.tab.module {
            Module::Pragma { quick } => self.integrity_tvf(argv, quick).await,
            Module::Dbstat => Ok((self.dbstat_source(&f.vt, argv, f.need).await?, None)),
            #[cfg(feature = "pragma_tables")]
            Module::PragFn => Ok((self.pragma_tvf(&f.vt.tab, argv, f.need).await?, None)),
            _ => Err(Error::Unsupported),
        }
    }

    /// `vtab_rows` once the arguments are evaluated.
    pub(super) async fn vtab_rows_of(
        &mut self,
        vt: &VtSrc,
        argv: AVec<OwnedValue>,
        row: &RowData,
        need: Option<usize>,
    ) -> Result<VRows, S::Error> {
        let _ = row;
        #[cfg(feature = "temp_triggers")]
        if self.asks_main(vt) {
            let (rows, e) = self.ask_main(vt, argv, need).await?;
            return whole(rows, e, need);
        }
        #[cfg(feature = "vtab_db")]
        if vt.away() {
            let (rows, e) = self.vt_away(vt, argv.as_slice(), need).await?;
            return whole(rows, e, need);
        }
        match vt.tab.module {
            Module::Series => {
                let mut c = crate::vtab::SeriesCursor::filter(vt.idx_num, argv.as_slice());
                crate::vtab::drain(&mut c, 4, need, self.conn.cfg.max_vtab_rows)
                    .map_err(|kind| Error::Schema { kind })
            }
            Module::Dbstat => self.dbstat_source(vt, argv.as_slice(), need).await,
            #[cfg(feature = "rtree")]
            Module::Rtree { .. } => self.rtree_rows(vt, argv.as_slice(), need).await,
            #[cfg(feature = "rtree")]
            Module::Check => self.rtreecheck_rows(argv.as_slice()).await,
            #[cfg(feature = "fts5")]
            _ if !vt.ors.is_empty() => self.fts5_or_rows(vt, row).await,
            #[cfg(feature = "fts4")]
            Module::Fts3 { .. } => {
                let (rows, e) = self.ft3_filter(vt, argv.as_slice(), need).await?;
                whole(rows, e, need)
            }
            #[cfg(feature = "fts4")]
            Module::Fts4aux => self.ft3_aux_rows(vt, argv.as_slice(), need).await,
            #[cfg(feature = "fts4")]
            Module::Fts3tokenize => super::fts3::ft3_tokens(vt, argv.as_slice()),
            #[cfg(feature = "fts5")]
            Module::Fts5 => self.fts5_rows(vt, argv.as_slice(), need).await,
            #[cfg(feature = "fts5")]
            Module::Fts5Vocab => self.vocab_rows(vt).await,
            #[cfg(feature = "attach")]
            Module::Pragma { quick } => {
                let (rows, e) = self.integrity_tvf(argv.as_slice(), quick).await?;
                whole(rows, e, need)
            }
            #[cfg(feature = "pragma_tables")]
            Module::PragFn => self.pragma_tvf(&vt.tab, argv.as_slice(), need).await,
        }
    }

    /// dbstat's rows: `sqlite_schema` and every b-tree the schema
    /// names, in its rowid order (name order when asked), each
    /// walked as `statNext` walks it — of `main`, `temp` (v0.16
    /// review fix: no rows came for it) or an attached database.
    async fn dbstat_source(
        &mut self,
        vt: &VtSrc,
        argv: &[OwnedValue],
        need: Option<usize>,
    ) -> Result<VRows, S::Error> {
        let a = crate::vtab::stat_args(vt.idx_num, argv);
        let schema: AVec<u8> = match &a.schema {
            Some(s) => s.clone(),
            None if !vt.tab.schema.is_empty() => vt.tab.schema.clone(),
            None => copy_vec(b"main"),
        };
        // `name = NULL`: no rows.
        let null_name =
            a.name.is_none() && argv.len() > usize::from(a.schema.is_some()) && vt.idx_num & 2 != 0;
        if eq_ci(schema.as_slice(), b"main") {
            return dbstat_db(&mut self.conn.pager, &a, null_name, b"main", need).await;
        }
        if eq_ci(schema.as_slice(), b"temp") {
            return match self.conn.temp.as_deref_mut() {
                Some(c) => dbstat_db(&mut c.pager, &a, null_name, b"temp", need)
                    .await
                    .map_err(super::temp::mem_err),
                None => Ok(AVec::new()),
            };
        }
        #[cfg(feature = "attach")]
        if let Some(i) = self.conn.att_index(schema.as_slice())
            && let Some(at) = self.conn.attached.as_mut_slice().get_mut(i)
        {
            if self.conn.explicit_txn {
                at.used.set(true);
            }
            let label = at.name.clone();
            return dbstat_db(&mut at.conn.pager, &a, null_name, label.as_slice(), need).await;
        }
        // A database not attached: no rows (the pin's too).
        Ok(AVec::new())
    }
}

/// `dbstat_source` over one database's pager (`label` is its name in
/// the `schema` column).
async fn dbstat_db<T: Storage>(
    pager: &mut Pager<T>,
    a: &crate::vtab::StatArgs,
    null_name: bool,
    label: &[u8],
    need: Option<usize>,
) -> Result<VRows, T::Error> {
    // A database not yet written has no pages.
    if pager.pristine() || null_name {
        return Ok(AVec::new());
    }
    let mut trees: AVec<(AVec<u8>, u32)> = AVec::new();
    trees.push((copy_vec(b"sqlite_schema"), 1));
    if pager.page_count() > 0 {
        let mut cursor = ScanCursor::new(1);
        let mut buf = AVec::new();
        while cursor.next_row_into(pager, &mut buf).await?.is_some() {
            let values = crate::record::decode_record::<T::Error>(buf.as_slice(), 5)?;
            let (Some(Value::Text(n)), Some(Value::Integer(r))) =
                (values.as_slice().get(1), values.as_slice().get(3))
            else {
                continue;
            };
            if *r != 0 {
                trees.push((copy_vec(n), u32::try_from(*r).unwrap_or(0)));
            }
        }
    }
    if let Some(n) = &a.name {
        let mut kept = AVec::new();
        for t in trees.iter() {
            if t.0.as_slice() == n.as_slice() {
                kept.push(t.clone());
            }
        }
        trees = kept;
    }
    if a.ordered {
        crate::arena::sort_by(trees.as_mut_slice(), &mut |x, y| {
            x.0.as_slice().cmp(y.0.as_slice())
        });
    }
    crate::vtab::dbstat_rows(pager, trees.as_slice(), label, a.agg, need).await
}

/// The suffixes of the shadow tables xCreate makes for `t` (v0.16
/// review fix): an R*Tree's three; an fts5 table's `_data`, `_idx`,
/// `_config`, and `_content` / `_docsize` when its options keep them.
#[cfg(any(feature = "rtree", feature = "fts5"))]
fn created_shadows(t: &VTab) -> AVec<&'static [u8]> {
    let mut out: AVec<&'static [u8]> = AVec::new();
    #[cfg(feature = "fts5")]
    if let Some(c) = t.fts.as_deref() {
        out.extend_from_slice(&[b"_data", b"_idx", b"_config"]);
        if c.has_content() {
            out.push(b"_content");
        }
        if c.columnsize {
            out.push(b"_docsize");
        }
        return out;
    }
    #[cfg(feature = "fts4")]
    if let Some(c) = &t.fts3 {
        out.extend_from_slice(&[b"_segments", b"_segdir"]);
        for (sfx, on) in [
            (&b"_docsize"[..], c.docsize),
            (b"_stat", c.fts4),
            (b"_content", c.content.is_none()),
        ] {
            if on {
                out.push(sfx);
            }
        }
        return out;
    }
    out.extend_from_slice(shadow_suffixes(t));
    out
}

/// The shadow tables' suffixes of a module whose tables can be
/// renamed (R*Tree, fts5); none for the others, which own no table.
#[cfg(any(feature = "rtree", feature = "fts5"))]
fn shadow_suffixes(t: &VTab) -> &'static [&'static [u8]] {
    #[cfg(feature = "rtree")]
    if matches!(t.module, Module::Rtree { .. }) {
        return &[b"_node", b"_parent", b"_rowid"];
    }
    #[cfg(feature = "fts5")]
    if let Some(c) = t.fts.as_deref() {
        // (The pin renames no `%_content` that keeps only UNINDEXED
        // columns: the renamed table has lost it.)
        let all: &[&[u8]] = &[b"_content", b"_data", b"_idx", b"_docsize", b"_config"];
        return if c.keeps_unindexed() { &all[1..] } else { all };
    }
    #[cfg(feature = "fts4")]
    if t.fts3.is_some() {
        return &crate::vtab::FTS3_SHADOWS;
    }
    let _ = t;
    &[]
}
