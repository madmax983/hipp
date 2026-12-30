//! The pin's query flattener and its neighbours (v0.17, `planner`).
//!
//! The view / CTE expansion (`session::cte`) marks each FROM
//! subquery the pin's `sqlite3FlattenSubquery` merges into its reader
//! (`FromSource::flat`: its numbered restrictions, the ones hipp's
//! flattener follows); the planner plans such a body without access
//! paths or join order (`Connection::flat_raw`) and, once the
//! reader's own clauses are resolved, `flatten_core` splices it in:
//! the body's sources take the subquery's place in the FROM clause
//! (the first one its join and ON clause), its WHERE clause joins the
//! reader's (or, on a LEFT JOIN's right side, the ON clause), every
//! reference to one of its columns becomes the column's expression
//! (under a LEFT JOIN guarded by the right side's NULL row, the pin's
//! `TK_IF_NULL_ROW`), its LIMIT and an ORDER BY the reader keeps move
//! out, and every slot past it is renumbered — so the merged tables
//! join the join planner's order as ordinary sources and EXPLAIN
//! QUERY PLAN shows their loops. A subquery the splice cannot take
//! (`splice` says why) is planned again as usual.
//!
//! Then, for the subqueries that stay co-routines or
//! materialisations, the result columns the reader never reads are
//! not computed (`prune`; the pin's column-usage omission, so an
//! error in such a column is never raised), and an `EXISTS
//! (SELECT ... FROM t WHERE ...)` term of the WHERE clause becomes a
//! semi-join loop over `t` (`exists_join`; the pin's `existsToJoin`,
//! `SEARCH t EXISTS`).

use super::*;
use crate::query::{RExpr, SourceDesc, SubPlan, remap_expr};

/// What `flatten_core` rewrites of one SELECT core.
pub(super) struct Parts<'a> {
    pub sources: &'a mut AVec<SourcePlan>,
    pub cur: &'a mut crate::query::ScopeGroup,
    pub items: &'a mut AVec<RExpr>,
    pub filter: &'a mut Option<RExpr>,
    pub group_by: &'a mut AVec<RExpr>,
    pub having: &'a mut Option<RExpr>,
    pub order_by: &'a mut AVec<(RExpr, crate::sql::SortOrder)>,
    pub limit: &'a mut Option<RExpr>,
    pub result_names: &'a [AVec<u8>],
    pub result_named: &'a [bool],
    pub has_agg: bool,
    /// The core is a body planned raw for its reader's splice
    /// (`Connection::flat_raw`): its sources may join the reader's,
    /// so their shared materializations are settled there.
    pub raw: bool,
}

/// Where a merged subquery's column `c` waits for its expression
/// while the reader is renumbered (`SENT + c`; no real slot is that
/// large).
const SENT: usize = usize::MAX / 4;

/// Whether core `q` is a window query.
fn windowed(q: &SubPlan) -> bool {
    q.items
        .iter()
        .chain(q.order_by.iter().map(|(e, _)| e))
        .any(has_win)
}

/// The PARTITION BY every window of core `q` has (`window::partition`).
fn partition(q: &SubPlan) -> &[RExpr] {
    #[cfg(feature = "window")]
    return crate::window::partition(q.items.as_slice(), q.order_by.as_slice());
    #[cfg(not(feature = "window"))]
    {
        let _ = q;
        &[]
    }
}

/// Whether `e` calls a window function (`window`).
fn has_win(e: &RExpr) -> bool {
    #[cfg(feature = "window")]
    return crate::window::has_win(e);
    #[cfg(not(feature = "window"))]
    {
        let _ = e;
        false
    }
}

/// A virtual table or table-valued function, whose `derived` plan is
/// only its arguments' placeholder.
fn tvf_source(sp: &SourcePlan) -> bool {
    #[cfg(feature = "vtab")]
    if sp.vt.is_some() {
        return true;
    }
    #[cfg(any(feature = "json", feature = "vtab"))]
    if sp.tvf != 0 {
        return true;
    }
    let _ = sp;
    false
}

/// A FROM subquery the splice may merge: a plain core (no compound,
/// VALUES, aggregate, DISTINCT, OFFSET, window function or recursion,
/// no shared materialization) over tables and FROM subqueries, with a
/// RIGHT / FULL join only as the reader's `first` source.
fn mergeable(dp: &SubPlan, first: bool) -> bool {
    dp.compound.is_empty()
        && dp.values.is_empty()
        && !dp.has_agg
        && dp.group_by.is_empty()
        && dp.having.is_none()
        && !dp.distinct
        && dp.offset.is_none()
        && dp.rec.is_none()
        && dp.mat == 0
        && !dp.sources.is_empty()
        && !dp
            .items
            .iter()
            .any(|e| has_win(e) || crate::query::has_agg(e))
        && dp.sources.iter().all(|s| {
            !tvf_source(s) && s.rec == 0 && (first || !s.kind.pads_left()) && s.access.is_none()
        })
}

/// Whether the rows of source `i` may be padded with NULLs, for a
/// merge: the right side of a LEFT JOIN, or left of a RIGHT / FULL JOIN
/// (the pin's `isOuterJoin`).
fn padded(sources: &[SourcePlan], i: usize) -> bool {
    sources.get(i).is_some_and(|s| s.kind.pads_right()) || super::join::ltorj(sources, i)
}

/// Whether the joins of a reader (`distinct`: a DISTINCT one), once
/// simplified, let the flattener merge its FROM subquery `i`: not the
/// right operand of a RIGHT / FULL JOIN (26), and one whose rows may be
/// padded only as one source (3a) of a reader that is not DISTINCT
/// (3d). hipp's own limit: a column of such a one that is an expression
/// needs a table of its own, whose rowid or key tells the NULL row
/// (`if_null_row`).
fn joins_allow(sources: &[SourcePlan], i: usize, distinct: bool, base: (usize, usize)) -> bool {
    let Some(dp) = sources.get(i).and_then(|s| s.derived.as_deref()) else {
        return false;
    };
    if sources.get(i).is_some_and(|s| s.kind.pads_left()) {
        return false;
    }
    if !padded(sources, i) {
        return true;
    }
    let [s] = dp.sources.as_slice() else {
        return false;
    };
    let columns = || {
        dp.items.iter().all(|e| match e {
            RExpr::Column(c, ..) => (base.0..base.0.saturating_add(s.ncols)).contains(c),
            _ => false,
        })
    };
    !distinct && (s.derived.is_none() || columns())
}

/// The NULL-row guard of a LEFT JOIN's merged column (the pin's
/// `TK_IF_NULL_ROW`): NULL while its table's `key` (the rowid, or a
/// WITHOUT ROWID table's NOT NULL column) is,
/// else `x`, evaluated only then. The guard goes under a CAST, COLLATE or
/// unary plus, which a comparison reads the affinity and collation of
/// (#89: `ON s.n = w.g` over `CAST(x AS INTEGER) n` lost both), and
/// around no column of its own source (`is_col`), NULL there anyway.
fn if_null_row(key: &RExpr, x: RExpr, is_col: &dyn Fn(&RExpr) -> bool) -> RExpr {
    let x = match x {
        RExpr::Cast(y, a) => return RExpr::Cast(Box::new(if_null_row(key, *y, is_col)), a),
        RExpr::Collate(y, c, i) => {
            return RExpr::Collate(Box::new(if_null_row(key, *y, is_col)), c, i);
        }
        RExpr::Pos(y) => return RExpr::Pos(Box::new(if_null_row(key, *y, is_col))),
        x if is_col(&x) => return x,
        x => x,
    };
    RExpr::Case {
        base: None,
        whens: {
            let mut w = AVec::new();
            w.push((
                RExpr::IsNull(Box::new(key.clone()), false),
                RExpr::Literal(OwnedValue::Null),
            ));
            w
        },
        otherwise: Some(Box::new(x)),
    }
}

/// Replace every waiting column (`SENT + c`) of `e` by `xs[c]`.
/// False when an expression holding a subquery would land inside a
/// nested subquery (its own slots would collide there; the splice is
/// then given up).
fn fill_expr(e: &mut RExpr, xs: &[RExpr], nested: bool) -> bool {
    let f = |x: &mut RExpr| fill_expr(x, xs, nested);
    #[cfg(all(feature = "json", feature = "functions"))]
    let user = matches!(e, RExpr::Scalar(crate::query::ScalarFn::User(_), _));
    #[cfg(all(feature = "json", not(feature = "functions")))]
    let user = false;
    #[cfg(feature = "json")]
    let json = user
        || matches!(e, RExpr::Scalar(crate::query::ScalarFn::Json(j), _)
        if j.op.reads_subtype()
            || matches!(
                j.op,
                crate::json::Op::Frag | crate::json::Op::ObjFrag | crate::json::Op::Mark
            ));
    match e {
        RExpr::Column(slot, ..) => {
            if let Some(c) = slot.checked_sub(SENT) {
                let Some(x) = xs.get(c) else {
                    return false;
                };
                if nested && crate::query::has_sub(x) {
                    return false;
                }
                *e = x.clone();
            }
            true
        }
        RExpr::SubScalar(p) | RExpr::SubExists(p) => fill_plan(p, xs),
        RExpr::InSub(x, p, _) => f(x) && fill_plan(p, xs),
        RExpr::Literal(_) | RExpr::AffLiteral(..) | RExpr::Raise(_) | RExpr::Rowid(_) => true,
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => f(a) && f(b),
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => f(a),
        RExpr::InList(x, l, ..) => f(x) && l.as_mut_slice().iter_mut().all(f),
        RExpr::Between(x, a, b, _) => f(x) && f(a) && f(b),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.iter_mut().chain(otherwise.iter_mut()).all(|b| f(b))
                && whens.as_mut_slice().iter_mut().all(|(w, t)| f(w) && f(t))
        }
        RExpr::Scalar(_, args) | RExpr::Agg { args, .. } | RExpr::Win(_, args) => {
            // (A JSON function sees no subtype of the subquery's
            // expressions: the pin's `OP_ClrSubtype`.)
            #[cfg(feature = "json")]
            if json {
                for a in args.as_mut_slice() {
                    crate::jsub::hide(a, &|x| match x {
                        RExpr::Column(slot, ..) => {
                            slot.checked_sub(SENT).and_then(|c| xs.get(c)).cloned()
                        }
                        _ => None,
                    });
                }
            }
            args.as_mut_slice().iter_mut().all(f)
        }
    }
}

/// `fill_expr` over an access path's probes and bounds.
fn fill_access(a: &mut crate::xplan::IdxAccess, xs: &[RExpr]) -> bool {
    let f = |x: &mut RExpr| fill_expr(x, xs, true);
    for p in a.eq.as_mut_slice() {
        if !p.vals.as_mut_slice().iter_mut().all(f) || !p.sub.iter_mut().all(f) {
            return false;
        }
    }
    for b in a.lo.iter_mut().chain(a.hi.iter_mut()) {
        if !f(&mut b.e) {
            return false;
        }
    }
    if let Some(x) = &mut a.auto
        && !x.keys.as_mut_slice().iter_mut().all(|k| f(&mut k.val))
    {
        return false;
    }
    if let Some(o) = &mut a.or {
        for sub in o.subs.as_mut_slice() {
            if !f(&mut sub.cond) || !sub.acc.iter_mut().all(|x| fill_access(x, xs)) {
                return false;
            }
        }
    }
    if let Some(x) = &mut a.first
        && !f(&mut x.0)
    {
        return false;
    }
    true
}

/// `fill_expr` over every part of a nested plan that reads the
/// combined row (as `query::remap_plan` walks it).
fn fill_plan(p: &mut SubPlan, xs: &[RExpr]) -> bool {
    let f = |x: &mut RExpr| fill_expr(x, xs, true);
    for s in p.sources.as_mut_slice() {
        if !s.on.iter_mut().all(f) || !s.derived.iter_mut().all(|d| fill_plan(d, xs)) {
            return false;
        }
        for a in [&mut s.access, &mut s.unmatched] {
            if !a.iter_mut().all(|a| fill_access(a, xs)) {
                return false;
            }
        }
        #[cfg(feature = "fts5")]
        if let Some(vt) = &mut s.vt {
            for (_, _, args, _) in vt.ors.as_mut_slice() {
                if !args.as_mut_slice().iter_mut().all(f) {
                    return false;
                }
            }
        }
    }
    p.items.as_mut_slice().iter_mut().all(f)
        && p.filter.iter_mut().all(f)
        && p.group_by.as_mut_slice().iter_mut().all(f)
        && p.having.iter_mut().all(f)
        && p.order_by.as_mut_slice().iter_mut().all(|(e, _)| f(e))
        && p.values
            .as_mut_slice()
            .iter_mut()
            .all(|r| r.as_mut_slice().iter_mut().all(f))
        && p.compound
            .as_mut_slice()
            .iter_mut()
            .all(|(_, t)| fill_plan(t, xs))
}

/// The AND terms of `e`, in order.
pub(super) fn and_terms(e: RExpr, out: &mut AVec<RExpr>) {
    match e {
        RExpr::Binary(crate::sql::BinOp::And, a, b) => {
            and_terms(*a, out);
            and_terms(*b, out);
        }
        e => out.push(e),
    }
}

/// The terms joined by AND again, left-deep.
fn and_all(terms: AVec<RExpr>) -> Option<RExpr> {
    let mut out: Option<RExpr> = None;
    for t in terms {
        out = Some(and_expr(out, t));
    }
    out
}

/// `a AND b`, either side possibly absent.
fn and_opt(a: Option<RExpr>, b: Option<RExpr>) -> Option<RExpr> {
    match (a, b) {
        (Some(a), Some(b)) => Some(and_expr(Some(a), b)),
        (a, b) => a.or(b),
    }
}

/// Merge FROM subquery `i` (marked `flat`, planned raw) into the
/// core; the number of sources it brought, or `None` when the splice
/// cannot take it (nothing is changed then).
/// (`wr`: a NOT NULL column of a source's WITHOUT ROWID table.)
fn splice(
    p: &mut Parts<'_>,
    i: usize,
    base: (usize, usize),
    wr: &dyn Fn(&SourcePlan) -> Option<usize>,
) -> Option<usize> {
    let sp = p.sources.as_slice().get(i)?;
    let dp = sp.derived.as_deref()?;
    if tvf_source(sp) || !mergeable(dp, i == 0) {
        return None;
    }
    // hipp's own limits: no virtual table or table-valued function
    // beside it (their constraints were planned for the old layout),
    // and no subquery LIMIT under a reader with one.
    if p.sources.iter().any(tvf_source) || (dp.limit.is_some() && p.limit.is_some()) {
        return None;
    }
    // A body that took a LIMIT from one merged into it (v0.17 fix: a
    // view over a view with LIMIT lost the LIMIT's order under a
    // WHERE): the pin's restrictions (8), (9), (16) and (19), checked
    // again, as its flattener meets that LIMIT only once the body is
    // merged.
    if dp.limit.is_some()
        && (p.filter.is_some()
            || p.sources.len() > 1
            || p.has_agg
            || (!dp.order_by.is_empty() && !p.order_by.is_empty()))
    {
        return None;
    }
    let kind = sp.kind;
    let left = padded(p.sources.as_slice(), i);
    if left && dp.sources.len() != 1 {
        return None;
    }
    let n = p.sources.len();
    let o_k = p.cur.offsets.as_slice().get(i).copied()?;
    let nk = sp.ncols;
    let w1: usize = dp.sources.iter().map(|s| s.ncols).sum();
    let n1 = dp.sources.len();
    let wo: usize = p.sources.iter().map(|s| s.ncols).sum();
    let w_new = wo.checked_sub(nk)?.checked_add(w1)?;
    let n_new = n.checked_sub(1)?.checked_add(n1)?;
    let (b0, b1) = base;
    // Band ends (slot numbers are small; saturating keeps the
    // arithmetic total).
    let (s_sub, s_new) = (b1.saturating_add(n1), b1.saturating_add(n_new));
    let (w_sub, w_end) = (b0.saturating_add(w1), b0.saturating_add(w_new));
    let (s_here, w_here) = (b1.saturating_add(i), o_k.saturating_add(nk));
    // The body's slots: its own sources move to the subquery's place,
    // its nested subqueries' own slots past the merged core.
    let ms = |v: usize, src: bool| -> usize {
        if src {
            if v < b1 {
                v
            } else if v < s_sub {
                v.saturating_add(i)
            } else {
                (v - s_sub).saturating_add(s_new)
            }
        } else if v < b0 {
            v
        } else if v < w_sub {
            (v - b0).saturating_add(o_k)
        } else {
            (v - w_sub).saturating_add(w_end)
        }
    };
    // The reader's: the subquery's columns wait at `SENT + c`, the
    // slots past it move by the body's extra width.
    let mo = |v: usize, src: bool| -> usize {
        if src {
            if v <= s_here {
                v
            } else {
                (v - 1).saturating_add(n1)
            }
        } else if v < o_k {
            v
        } else if v < w_here {
            SENT.saturating_add(v - o_k)
        } else {
            (v - nk).saturating_add(w1)
        }
    };
    let key = match dp.sources.as_slice().first().and_then(wr) {
        Some(c) => RExpr::Column(o_k.saturating_add(c), crate::record::Affinity::Blob, None),
        None => RExpr::Rowid(s_here),
    };
    let mut dp = dp.clone();
    // The column expressions, in the merged layout.
    let mut xs: AVec<RExpr> = AVec::new();
    for mut x in core::mem::take(&mut dp.items) {
        remap_expr(&mut x, &ms);
        let coll = crate::query::expr_coll(&x).unwrap_or_default();
        if left {
            let is_col = |x: &RExpr| match x {
                RExpr::Column(s, ..) => (o_k..o_k.saturating_add(w1)).contains(s),
                RExpr::Rowid(s) => *s == s_here,
                _ => false,
            };
            let aff = crate::query::item_result_affinity(&x);
            x = if_null_row(&key, x, &is_col);
            // (A scalar subquery's affinity the guard would hide.)
            if crate::query::item_result_affinity(&x) != aff {
                return None;
            }
        }
        // The column's collation, kept as an implicit one (`substExpr`):
        // the reader's other operand takes over only an expression that
        // has none (#108).
        if !matches!(x, RExpr::Column(..) | RExpr::Rowid(_)) {
            x = RExpr::Collate(Box::new(x), coll, crate::record::Implicit::YES);
        }
        xs.push(x);
    }
    let mut sub_filter = dp.filter.take();
    if let Some(f) = sub_filter.as_mut() {
        remap_expr(f, &ms);
    }
    let mut sub_order = core::mem::take(&mut dp.order_by);
    for (e, _) in sub_order.as_mut_slice() {
        remap_expr(e, &ms);
    }
    let mut body = core::mem::take(&mut dp.sources);
    for s in body.as_mut_slice() {
        if let Some(on) = s.on.as_mut() {
            remap_expr(on, &ms);
        }
    }
    // The reader, renumbered and filled in, on copies.
    let mut items = p.items.clone();
    let mut filter = p.filter.clone();
    let mut group_by = p.group_by.clone();
    let mut having = p.having.clone();
    let mut order_by = p.order_by.clone();
    let mut ons: AVec<Option<RExpr>> = AVec::new();
    for s in p.sources.iter() {
        ons.push(s.on.clone());
    }
    let mut ok = true;
    {
        let mut one = |e: &mut RExpr| {
            remap_expr(e, &mo);
            ok &= fill_expr(e, xs.as_slice(), false);
        };
        for e in items.as_mut_slice() {
            one(e);
        }
        for e in filter.iter_mut() {
            one(e);
        }
        for e in group_by.as_mut_slice() {
            one(e);
        }
        for e in having.iter_mut() {
            one(e);
        }
        for (e, _) in order_by.as_mut_slice() {
            one(e);
        }
        for e in ons.as_mut_slice().iter_mut().flatten() {
            one(e);
        }
    }
    if !ok {
        return None;
    }
    // The subquery's ORDER BY survives only under a lone reader
    // without its own (the pin drops one that orders nothing; the
    // marking refused the rest).
    if !sub_order.is_empty() && order_by.is_empty() && n == 1 && !p.has_agg {
        order_by = sub_order;
    }
    // Commit.
    let mut own_on = None;
    for (j, (s, on)) in p.sources.as_mut_slice().iter_mut().zip(ons).enumerate() {
        if j == i {
            own_on = on;
        } else {
            s.on = on;
        }
    }
    if let Some(first) = body.as_mut_slice().first_mut() {
        first.kind = kind;
        first.nullable |= left;
        first.on = if left {
            and_opt(sub_filter.take(), own_on)
        } else {
            own_on
        };
    }
    *p.items = items;
    *p.filter = and_opt(sub_filter, filter);
    *p.group_by = group_by;
    *p.having = having;
    *p.order_by = order_by;
    if dp.limit.is_some() {
        *p.limit = dp.limit.take();
    }
    let mut descs: AVec<SourceDesc> = AVec::new();
    for s in body.iter() {
        let mut cols = AVec::new();
        for a in s.affs.iter() {
            cols.push((AVec::new(), *a));
        }
        descs.push(SourceDesc::new(AVec::new(), cols, s.rowid_alias, true));
    }
    p.sources.remove_at(i);
    for (j, s) in body.into_iter().enumerate() {
        p.sources.insert_at(i + j, s);
    }
    p.cur.sources.remove_at(i);
    for (j, d) in descs.into_iter().enumerate() {
        p.cur.sources.insert_at(i + j, d);
    }
    let mut offs = AVec::new();
    let mut at = b0;
    for s in p.sources.as_mut_slice() {
        offs.push(at);
        #[cfg(feature = "explain")]
        {
            s.eqp.base = at;
        }
        at += s.ncols;
    }
    p.cur.offsets = offs;
    Some(n1)
}

impl<S: Storage> Connection<S> {
    /// The flattener and its neighbours over one SELECT core (see the
    /// module docs); the names a view gives the core's columns when a
    /// subquery was merged (`SubPlan::view_names`), else empty.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn flatten_core(
        &self,
        arena: &Arena,
        stmt: &SelectStmt,
        enclosing: &[crate::query::ScopeGroup],
        base: (usize, usize),
        mut p: Parts<'_>,
    ) -> Result<AVec<AVec<u8>>, S::Error> {
        let mut names = AVec::new();
        // The pin's LEFT JOIN simplification comes first (v0.17
        // review fix): before a body is merged, before a term is
        // pushed down, before an EXISTS body's WHERE joins the core's.
        let first_src = p.cur.first_src;
        // Source by source, a subquery merged where the pin's loop over
        // the FROM clause meets it (the loop then starts again): each
        // one's joins are those simplified by then.
        // (In the table's own database: another one's root pages are not
        // this one's.)
        let wr = |s: &SourcePlan| {
            let o = self.owner(s)?;
            let t = o.table(s.root).filter(|t| !t.has_rowid())?;
            o.not_null_cols(t).iter().position(|n| *n)
        };
        let mut flat: AVec<Option<bool>> = AVec::new();
        for _ in stmt.from.iter() {
            flat.push(None);
        }
        let aligned = p.sources.len() == stmt.from.len();
        for i in 0..p.sources.len() {
            let n = padded(p.sources.as_slice(), i);
            if let Some(s) = p.sources.as_mut_slice().get_mut(i) {
                s.nullable |= n;
            }
        }
        // The sources that may be a NULL row when they are merged.
        let mut pads: AVec<usize> = AVec::new();
        let mut front = false;
        let mut i = 0;
        while i < p.sources.len() {
            super::join::simplify_at(
                p.sources.as_mut_slice(),
                p.cur.offsets.as_slice(),
                first_src,
                p.filter.as_ref(),
                i,
                front,
            );
            if let (Some(f), Some(m)) =
                (stmt.from.as_slice().get(i), flat.as_mut_slice().get_mut(i))
                && m.is_none()
            {
                let ok = f.flat
                    && (!aligned || joins_allow(p.sources.as_slice(), i, stmt.distinct, base));
                *m = Some(ok);
                if ok {
                    if padded(p.sources.as_slice(), i) {
                        pads.push(i);
                    }
                    front |= f.derived.as_deref().is_some_and(|d| d.filter.is_some());
                    i = 0;
                    continue;
                }
            }
            i += 1;
        }
        let flat = |k: usize| flat.as_slice().get(k).copied().flatten().unwrap_or(false);
        // A VALUES co-routine on a DISTINCT reader's LEFT JOIN right
        // side stays a subquery of its own (the flattener's 3c; v0.17,
        // #60).
        if stmt.distinct && p.sources.len() == stmt.from.len() {
            for (sp, f) in p.sources.as_mut_slice().iter_mut().zip(stmt.from.iter()) {
                if sp.vclause && sp.kind == crate::sql::JoinKind::Left {
                    sp.vclause = false;
                    #[cfg(feature = "explain")]
                    {
                        (sp.eqp.scan, sp.eqp.mat) = super::eqp::source_names(f, arena);
                    }
                    #[cfg(not(feature = "explain"))]
                    let _ = f;
                }
            }
        }
        // The subqueries marked for a merge that the joins forbid are
        // planned as the others.
        for (k, f) in stmt.from.iter().enumerate() {
            if f.flat && !flat(k) {
                self.replan_flat(arena, f, enclosing, &mut p, k)?;
            }
        }
        let exprs = self.merged_exprs(arena, &p, &flat, pads.as_slice());
        self.push_down(arena, stmt, enclosing, &mut p, &flat, exprs.as_slice())?;
        if (0..stmt.from.len()).any(flat) {
            names = self.col_names_of(
                p.items.as_slice(),
                p.sources.as_slice(),
                p.result_names,
                p.result_named,
                p.items.len(),
                base,
            )?;
            // Each source's FROM clause entry (None: brought in by a
            // merge).
            let mut ast: AVec<Option<usize>> = AVec::new();
            let same = p.sources.len() == stmt.from.len();
            for k in 0..p.sources.len() {
                ast.push(same.then_some(k));
            }
            let mut merged = false;
            let mut i = 0;
            while i < p.sources.len() {
                let f = ast
                    .as_slice()
                    .get(i)
                    .copied()
                    .flatten()
                    .filter(|k| flat(*k))
                    .and_then(|k| stmt.from.as_slice().get(k));
                let Some(f) = f else {
                    i += 1;
                    continue;
                };
                match splice(&mut p, i, base, &wr) {
                    Some(n1) => {
                        merged = true;
                        if let Some(x) = ast.as_mut_slice().get_mut(i) {
                            *x = None;
                        }
                        for _ in 1..n1 {
                            ast.insert_at(i + 1, None);
                        }
                        i += n1;
                    }
                    None => {
                        self.replan_flat(arena, f, enclosing, &mut p, i)?;
                        i += 1;
                    }
                }
            }
            // A body planned raw whose source the count lost track of:
            // planned again as usual.
            if !same {
                for (k, f) in stmt.from.iter().enumerate() {
                    if f.flat {
                        self.replan_flat(arena, f, enclosing, &mut p, k)?;
                    }
                }
            }
            if merged {
                // (The WHERE now reads the merged tables: it may reject
                // the NULL rows of the joins they came with.)
                for (i, k) in ast.iter().enumerate() {
                    if k.is_none() {
                        super::join::simplify_at(
                            p.sources.as_mut_slice(),
                            p.cur.offsets.as_slice(),
                            first_src,
                            p.filter.as_ref(),
                            i,
                            front,
                        );
                    }
                }
            } else {
                names.clear();
            }
            // The pin's `sqlite3WhereBegin` counts the sources after
            // the flattener merged them (v0.17 review fix: past 64 the
            // join's source masks overflowed).
            if p.sources.len() > 64 {
                return Err(Error::Schema {
                    kind: SchemaKind::TooManyTables,
                });
            }
        }
        self.replan_pruned(arena, enclosing, &mut p)?;
        exists_join(&mut p, base, stmt);
        Ok(names)
    }

    /// `prune`, then the subqueries it dropped a column of planned
    /// again where that frees one of their tables of the column: the
    /// pin counts what a table is read for again when it merges a
    /// subquery (`recomputeColumnsUsed`), after the reader's unread
    /// columns became NULL, so a covering index serves an arm written
    /// `SELECT a, b FROM (SELECT * FROM t)` (but not one written over
    /// `t` itself, counted when its names were resolved).
    fn replan_pruned(
        &self,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
        p: &mut Parts<'_>,
    ) -> Result<(), S::Error> {
        let dropped = prune(p);
        // (A body its reader merges is settled there.)
        if p.raw {
            return Ok(());
        }
        let mut again = false;
        for (i, cols) in dropped.iter() {
            let Some(mut f) = p
                .sources
                .as_mut_slice()
                .get_mut(*i)
                .and_then(|s| s.derived.as_deref_mut())
                .and_then(|d| d.written.take())
            else {
                continue;
            };
            if let Some(d) = f.derived.as_deref_mut() {
                d.unread = cols.clone();
                for (_, c) in d.compound.as_mut_slice() {
                    c.unread = cols.clone();
                }
            }
            self.replan_flat(arena, &f, enclosing, p, *i)?;
            again = true;
        }
        if again {
            prune(p);
        }
        Ok(())
    }

    /// `flatten_core` for an UPDATE ... FROM (v0.17, #99): the pin runs
    /// it as `SELECT <SET expressions>, rowid FROM target, <FROM>
    /// WHERE ...`, so its FROM subqueries, views and CTEs flatten and
    /// take WHERE terms as a SELECT's do. `ast` is the FROM clause,
    /// `plans` the target and its sources, `items` the SET expressions
    /// and the target's rowid.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn flatten_update(
        &self,
        arena: &Arena,
        target: crate::sql::FromSource,
        ast: &[crate::sql::FromSource],
        plans: &mut AVec<SourcePlan>,
        cur: &mut crate::query::ScopeGroup,
        items: &mut AVec<RExpr>,
        filter: &mut Option<RExpr>,
    ) -> Result<(), S::Error> {
        if ast.iter().all(|f| f.derived.is_none()) {
            return Ok(());
        }
        let mut stmt =
            crate::sql::parser::star_select(target.table, None, None, AVec::new(), arena);
        stmt.from.clear();
        stmt.from.push(target);
        for f in ast {
            stmt.from.push(f.clone());
        }
        let mut p = Parts {
            sources: plans,
            cur,
            items,
            filter,
            group_by: &mut AVec::new(),
            having: &mut None,
            order_by: &mut AVec::new(),
            limit: &mut None,
            result_names: &[],
            result_named: &[],
            has_agg: false,
            raw: false,
        };
        // (The bodies to merge were planned with access paths, for the
        // executor that joins them to each target row.)
        for (i, f) in ast.iter().enumerate().filter(|(_, f)| f.flat) {
            self.flat_raw.set(true);
            let r = self.replan_flat(arena, f, &[], &mut p, i + 1);
            self.flat_raw.set(false);
            r?;
        }
        self.flatten_core(arena, &stmt, &[], (0, 0), p)?;
        Ok(())
    }

    /// The pin's `pushDownWhereTerms`: a WHERE term (or a term of the
    /// subquery's own inner / LEFT JOIN ON clause) that reads only the
    /// columns of a FROM subquery that is not flattened, by
    /// deterministic expressions with no subquery, is copied into the
    /// subquery (each column replaced by its expression, into every
    /// arm of a compound), into its WHERE — its HAVING when it
    /// aggregates and the term reads more than its GROUP BY terms
    /// (`havingToWhere` moves the rest) — and the subquery is planned
    /// again, so its loops can use the term. Each arm compares with
    /// its own affinity (v0.17 fix: arms of different affinities took
    /// no term). Not into a LIMITed, recursive, MATERIALIZED
    /// or shared subquery, a UNION / INTERSECT / EXCEPT with a
    /// non-BINARY column, a VALUES body, or one left of a RIGHT / FULL
    /// join or its right side; the term stays in the reader too.
    /// `flat`: whether the flattener merges a source; `exprs`: see
    /// `merged_exprs`.
    fn push_down(
        &self,
        arena: &Arena,
        stmt: &SelectStmt,
        enclosing: &[crate::query::ScopeGroup],
        p: &mut Parts<'_>,
        flat: &dyn Fn(usize) -> bool,
        exprs: &[(usize, Option<Expr>)],
    ) -> Result<(), S::Error> {
        use crate::sql::JoinKind;
        if p.sources.len() != stmt.from.len() {
            return Ok(());
        }
        let right_join = p.sources.iter().any(|s| s.kind.pads_left());
        let mut planner = self.sub_planner(arena);
        let bodies = if stmt.from.iter().any(|f| f.derived.is_some()) {
            self.exists_bodies(arena, stmt, enclosing, p.cur)?
        } else {
            AVec::new()
        };
        for (k, f) in stmt.from.iter().enumerate() {
            let Some(d) = f.derived.as_deref() else {
                continue;
            };
            // (A subquery the flattener merges takes the term only to
            // pass it on to the one FROM subquery it reads, as the pin
            // pushes it once the merge brought that subquery up: v0.17
            // review fix, `SELECT x FROM (SELECT * FROM (compound))`.)
            if (flat(k) && !passes_on(d))
                || f.cte
                    .as_ref()
                    .is_some_and(|c| c.mat != 0 || !matches!(c.rec, crate::sql::RecMark::None))
                || d.limit.is_some()
                || p.sources.as_slice().get(k).is_none_or(|s| s.kind.pads_left())
                || super::join::ltorj(p.sources.as_slice(), k)
                // (A VALUES chain of one-row selects throughout, the
                // pin's `SF_MultiValue`, takes no term: v0.17, probed.)
                || (d.vchain && d.compound.iter().all(|(_, c)| c.vchain))
            {
                continue;
            }
            let (Some(sp), Some(&o_k)) =
                (p.sources.as_slice().get(k), p.cur.offsets.as_slice().get(k))
            else {
                continue;
            };
            let Some(dp) = sp.derived.as_deref() else {
                continue;
            };
            if tvf_source(sp) || dp.rec.is_some() || dp.mat != 0 {
                continue;
            }
            // (The UNION ALL subqueries its arms read were unfolded into
            // them, if that planned: `session::unfold`.)
            let unfolded = self.unfold(d, arena, enclosing);
            let d = match unfolded.as_deref() {
                Some(u) if u.compound.len() == dp.compound.len() => u,
                _ => d,
            };
            // Its arms: the head core, then a UNION ALL's others, each
            // as written and as planned.
            let mut arms: AVec<(&SelectStmt, &SubPlan)> = AVec::new();
            arms.push((d, dp));
            let mut ok = d.compound.len() == dp.compound.len();
            let mut union_all = true;
            for ((op, c), (_, t)) in d.compound.iter().zip(dp.compound.iter()) {
                union_all &= *op == crate::sql::CompoundOp::UnionAll;
                arms.push((c, t));
            }
            // (A UNION / INTERSECT / EXCEPT takes the terms only when
            // no arm's column has a collation other than BINARY: the
            // pin's restriction (8); v0.17 fix.)
            #[cfg(feature = "functions")]
            if ok && !union_all && (stmt.filter.is_some() || f.on.is_some()) {
                // (It asks each arm's columns, the last arm first, up to
                // one that is not BINARY; an undefined one fails.)
                'arms: for (_, q) in arms.iter().rev() {
                    for it in arm_row(q) {
                        crate::query::lead_row::<S::Error>(core::slice::from_ref(it))?;
                        if crate::query::expr_coll(it).unwrap_or_default()
                            != crate::record::Coll::Binary
                        {
                            break 'arms;
                        }
                    }
                }
            }
            ok &= arms.iter().all(|(a, q)| {
                (a.items.iter().all(|it| matches!(it, SelectItem::Expr(..))) || star_arm(a, q))
                    && (!windowed(q) || d.compound.is_empty() && !partition(q).is_empty())
                    && !q.values.iter().flat_map(|r| r.iter()).any(has_win)
                    && (union_all
                        || q.items
                            .iter()
                            .chain(q.values.iter().flat_map(|r| r.iter()))
                            .all(|it| {
                                crate::query::expr_coll(it).unwrap_or_default()
                                    == crate::record::Coll::Binary
                            }))
            });
            if !ok {
                continue;
            }
            let nk = sp.ncols;
            // The candidate terms.
            let mut subst: AVec<Option<Expr>> = AVec::new();
            let mut cand: AVec<&Expr> = AVec::new();
            // (How many of them are the WHERE's.)
            let mut nwhere = 0;
            // The scopes of those an EXISTS brings, the last ones.
            let mut scopes: AVec<&[crate::query::ScopeGroup]> = AVec::new();
            fn conj<'e>(e: &'e Expr, out: &mut AVec<&'e Expr>) {
                match e {
                    Expr::Binary(crate::sql::BinOp::And, a, b) => {
                        conj(a, out);
                        conj(b, out);
                    }
                    e => out.push(e),
                }
            }
            // (One the WHERE does not reach takes its own ON clause's;
            // any other the WHERE's and every inner join's, a LEFT JOIN
            // the WHERE made inner included.)
            if sp.kind == JoinKind::Left {
                if let Some(on) = &f.on {
                    conj(on, &mut cand);
                }
            } else {
                if let Some(w) = &stmt.filter {
                    conj(w, &mut cand);
                }
                nwhere = cand.len();
                // (Not from before a RIGHT / FULL join: restriction 9.)
                for (j, (g, s)) in stmt.from.iter().zip(p.sources.iter()).enumerate() {
                    if matches!(s.kind, JoinKind::Inner | JoinKind::Cross)
                        && !super::join::ltorj(p.sources.as_slice(), j)
                        && let Some(on) = &g.on
                    {
                        conj(on, &mut cand);
                    }
                }
                let own = cand.len();
                for (w, groups) in bodies.iter() {
                    conj(w, &mut cand);
                    while scopes.len() < cand.len() - own {
                        scopes.push(groups.as_slice());
                    }
                }
            }
            let own = cand.len() - scopes.len();
            // Candidate `i`'s expression `e`, resolved where it stands.
            let cur: &crate::query::ScopeGroup = p.cur;
            let mut resolve = |i: usize, e: &Expr| {
                let body = i.checked_sub(own).and_then(|j| scopes.as_slice().get(j));
                let (cur, enclosing) = match body.and_then(|g| g.split_first()) {
                    Some(x) => x,
                    None => (cur, enclosing),
                };
                crate::query::resolve_scoped::<S::Error>(e, arena, cur, enclosing, &mut planner)
            };
            // The pin merges before it pushes down: a merged subquery's
            // constant column stands in the term as that constant (v0.17
            // fix: `s2.x <= s1.x` over `(SELECT 1 x FROM b) s2` was not
            // pushed, and compared with a TEXT arm's '0' as a number).
            for (i, e) in cand.iter().enumerate() {
                let mut x = (*e).clone();
                let mut hit = false;
                if !exprs.is_empty() {
                    subst_cols(&mut x, Place::Other, &mut |c, _| {
                        let Ok(RExpr::Column(slot, ..)) = resolve(i, c) else {
                            return None;
                        };
                        let v = exprs.iter().find(|(s, _)| *s == slot)?;
                        let v = v.1.clone()?;
                        hit = true;
                        Some(v)
                    });
                }
                subst.push(hit.then_some(x));
            }
            for (e, x) in cand.as_mut_slice().iter_mut().zip(subst.iter()) {
                if let Some(x) = x {
                    *e = x;
                }
            }
            // Per arm: the terms for its WHERE and its HAVING.
            let mut adds: AVec<(AVec<Expr>, AVec<Expr>)> = AVec::new();
            for _ in arms.iter() {
                adds.push((AVec::new(), AVec::new()));
            }
            // A term the pin's constant propagation rewrites (over the
            // WHERE and the inner joins' ON clauses; an outer join's ON
            // is left alone) is pushed with its fixed columns as
            // constants (v0.17 fix: `x == 3 AND x >= '2'` compared an
            // untyped arm's `+i` with '2' as text and lost its rows).
            // One left with no column of the subquery filters an arm
            // wholly or not at all, as the term in the reader does: not
            // pushed here.
            let mut fixed: AVec<Option<core::result::Result<Expr, ()>>> = AVec::new();
            if sp.kind != JoinKind::Left {
                let mut rs: AVec<RExpr> = AVec::new();
                // (Beside a RIGHT / FULL join an inner join's ON takes no
                // part.)
                let part = |i: usize| !right_join || i < nwhere || i >= own;
                for (i, e) in cand.iter().enumerate() {
                    if !part(i) {
                        rs.push(RExpr::Literal(OwnedValue::Null));
                        continue;
                    }
                    rs.push(resolve(i, e).unwrap_or(RExpr::Literal(OwnedValue::Null)));
                }
                let mut refs: AVec<&RExpr> = AVec::new();
                for r in rs.iter() {
                    refs.push(r);
                }
                let binds = crate::query::prop_columns::<S::Error>(refs.as_slice(), &self.env);
                for (i, c) in cand.iter().enumerate() {
                    if !part(i) {
                        fixed.push(None);
                        continue;
                    }
                    let mut x = (*c).clone();
                    let mut state = Ok(false);
                    subst_cols(&mut x, Place::Other, &mut |e, place| {
                        // (The operands `query::propagate` names.)
                        let operand = match place {
                            Place::Other => false,
                            Place::Left => true,
                            Place::Right(l) => resolve(i, l).is_ok_and(|l| {
                                crate::query::item_result_affinity(&l)
                                    != Some(crate::record::Affinity::Text)
                            }),
                            Place::In(c) => {
                                resolve(i, c).is_ok_and(|c| crate::query::factorable(&c))
                            }
                        };
                        let r = resolve(i, e).ok()?;
                        // (A merged expression is no column to fix.)
                        if let RExpr::Column(slot, ..) = r
                            && exprs.iter().any(|(s, _)| *s == slot)
                        {
                            return None;
                        }
                        match crate::query::prop_value(binds.as_slice(), i, &r, operand) {
                            Ok(None) => None,
                            Ok(Some((v, aff, coll))) => {
                                let lit = literal(arena, v);
                                state = state.and(lit.map(|_| true).ok_or(()));
                                Some(Expr::TrigValue(lit?, Some(aff), coll, None, false))
                            }
                            Err(()) => {
                                state = Err(());
                                None
                            }
                        }
                    });
                    fixed.push(match state {
                        Ok(false) => None,
                        Ok(true) => Some(Ok(x)),
                        Err(()) => Some(Err(())),
                    });
                }
            }
            let mut any = false;
            for (ci, t) in cand.iter().enumerate() {
                let t = match fixed.as_slice().get(ci) {
                    Some(Some(Ok(x))) => x,
                    Some(Some(Err(()))) => continue,
                    _ => *t,
                };
                let subq = crate::rules::expr_any(t, &mut |x| {
                    matches!(
                        x,
                        Expr::ScalarSubquery(_) | Expr::ExistsSubquery(_) | Expr::InSubquery(..)
                    )
                });
                if subq {
                    continue;
                }
                let Ok(r) = resolve(ci, t) else {
                    continue;
                };
                let band = crate::query::RefRange {
                    w: (o_k, o_k.saturating_add(nk)),
                    s: (0, 0),
                };
                let everything = crate::query::RefRange {
                    w: (0, usize::MAX),
                    s: (0, usize::MAX),
                };
                let mut outside = r.clone();
                // Whether anything but the band is read.
                let other = {
                    let hit = core::cell::Cell::new(false);
                    remap_expr(&mut outside, &|v, src| {
                        if src || !(o_k..o_k.saturating_add(nk)).contains(&v) {
                            hit.set(true);
                        }
                        v
                    });
                    hit.get()
                };
                if other
                    || !crate::query::expr_refs_range(&r, &band)
                    || !crate::query::expr_refs_range(&r, &everything)
                    || crate::query::has_agg(&r)
                    || has_win(&r)
                    || crate::query::any_scalar(&r, &|f| f.nondeterministic())
                {
                    continue;
                }
                // The term in each arm's own words. A one-row VALUES arm
                // is the pin's one-row select (v0.17 review fix: a
                // VALUES arm no longer keeps the term from every arm);
                // a multi-row one takes none (`None`): as a co-routine
                // its column is untyped, so the term in the reader is
                // the same test (a chain's rows are an honest gap).
                let mut per: AVec<Option<Expr>> = AVec::new();
                let mut cols: AVec<usize> = AVec::new();
                // (An arm's column the term reads whose collation is not
                // defined: `substExpr` looks it up.)
                #[cfg(feature = "functions")]
                let mut undefined = Ok(());
                for (a, q) in arms.iter() {
                    if a.values.len() > 1 {
                        per.push(None);
                        continue;
                    }
                    let row = a.values.as_slice().first();
                    let mut x = t.clone();
                    let mut fine = true;
                    subst_cols(&mut x, Place::Other, &mut |e, _| {
                        let Ok(RExpr::Column(slot, ..)) = resolve(ci, e) else {
                            fine = false;
                            return None;
                        };
                        let c = slot.checked_sub(o_k).filter(|c| *c < nk);
                        let it = c.and_then(|c| match row {
                            Some(r) => r.as_slice().get(c).map(|e| (c, e.clone())),
                            None => match a.items.as_slice() {
                                // (`SELECT * FROM (...)`: the column by
                                // its name, v0.17 review fix.)
                                [SelectItem::Star(_)] => {
                                    let n = q.result_names.as_slice().get(c)?;
                                    Some((
                                        c,
                                        Expr::Column {
                                            table: None,
                                            name: arena.alloc_copy_handle(n.as_slice()).ok()?,
                                            schema: None,
                                            dquoted: false,
                                        },
                                    ))
                                }
                                items => match items.get(c) {
                                    Some(SelectItem::Expr(e, ..)) => Some((c, e.clone())),
                                    _ => None,
                                },
                            },
                        });
                        match it {
                            Some((c, ie)) => {
                                cols.push(c);
                                #[cfg(feature = "functions")]
                                if undefined.is_ok() {
                                    undefined = crate::query::lead_row::<S::Error>(
                                        arm_row(q).get(c..=c).unwrap_or(&[]),
                                    );
                                }
                                // The column's collating sequence is
                                // the leftmost arm's (the pin's
                                // `pCList`): an arm whose expression
                                // has another — or is no column — gets it
                                // implicitly
                                // (`substExpr`; v0.17 fix: a plain
                                // column has BINARY there, an
                                // expression none, so `x IS NOT NULL`
                                // pushed under an `i+0` arm is no
                                // index range).
                                let coll = |q: &SubPlan| {
                                    arm_row(q).get(c).and_then(|e| match e {
                                        RExpr::Column(_, _, k) => Some(k.unwrap_or_default()),
                                        e => crate::query::expr_coll(e),
                                    })
                                };
                                let want = coll(dp);
                                Some(if want == coll(q) && matches!(ie, Expr::Column { .. }) {
                                    ie
                                } else {
                                    Expr::Collate(
                                        Box::new(ie),
                                        want.unwrap_or_default(),
                                        crate::record::Implicit::YES,
                                    )
                                })
                            }
                            _ => {
                                fine = false;
                                None
                            }
                        }
                    });
                    if !fine {
                        break;
                    }
                    per.push(Some(x));
                }
                if per.len() != arms.len() || per.iter().all(Option::is_none) {
                    continue;
                }
                // (Into a window query only over its PARTITION BY terms.)
                if windowed(dp)
                    && !cols.iter().all(|c| {
                        dp.items.as_slice().get(*c).is_some_and(|it| {
                            partition(dp).iter().any(|k| {
                                crate::query::same_expr(k, it)
                                    && crate::query::expr_coll(k).unwrap_or_default()
                                        == crate::record::Coll::Binary
                            })
                        })
                    })
                {
                    continue;
                }
                #[cfg(feature = "functions")]
                undefined?;
                for ((x, (a, q)), add) in per
                    .into_iter()
                    .zip(arms.iter())
                    .zip(adds.as_mut_slice().iter_mut())
                {
                    let Some(x) = x else { continue };
                    let agg = q.has_agg || !q.group_by.is_empty() || a.having.is_some();
                    let grouped = cols.iter().all(|c| {
                        q.items.as_slice().get(*c).is_some_and(|it| {
                            !crate::query::has_agg(it)
                                && q.group_by.iter().any(|g| crate::query::same_expr(g, it))
                        })
                    });
                    if agg && !grouped {
                        add.1.push(x);
                    } else {
                        add.0.push(x);
                    }
                }
                any = true;
            }
            if !any {
                continue;
            }
            let mut d2 = d.clone();
            let and = |a: Option<Expr>, b: Expr| -> Expr {
                match a {
                    None => b,
                    Some(a) => Expr::Binary(crate::sql::BinOp::And, Box::new(a), Box::new(b)),
                }
            };
            let mut it = adds.into_iter();
            if let Some((w, h)) = it.next() {
                if !w.is_empty() {
                    values_as_select::<S::Error>(arena, &mut d2)?;
                }
                for x in w {
                    d2.filter = Some(and(d2.filter.take(), x));
                }
                for x in h {
                    d2.having = Some(and(d2.having.take(), x));
                }
            }
            for ((_, c), (w, h)) in d2.compound.as_mut_slice().iter_mut().zip(it) {
                if !w.is_empty() {
                    values_as_select::<S::Error>(arena, c)?;
                }
                for x in w {
                    c.filter = Some(and(c.filter.take(), x));
                }
                for x in h {
                    c.having = Some(and(c.having.take(), x));
                }
            }
            let mut f2 = f.clone();
            f2.derived = Some(Box::new(d2));
            // (A merged body is planned for its splice again, and keeps
            // its own WHERE: the term stays in the reader once.)
            let old = flat(k).then(|| dp.filter.clone());
            self.flat_raw.set(flat(k));
            drop(arms);
            let r = self.replan_flat(arena, &f2, enclosing, p, k);
            self.flat_raw.set(false);
            r?;
            if let (Some(w), Some(d)) = (
                old,
                p.sources
                    .as_mut_slice()
                    .get_mut(k)
                    .and_then(|s| s.derived.as_deref_mut()),
            ) {
                d.filter = w;
            }
        }
        Ok(())
    }

    /// The columns of the subqueries the flattener merges (`flat`) that
    /// are expressions, no columns of a table: each one's slot, and if it
    /// is constant its value with its affinity and (implicit) collation.
    /// One an outer join pads (`pads`), that fails to compute or that
    /// calls an application's function counts as not constant.
    #[inline(never)]
    fn merged_exprs(
        &self,
        arena: &Arena,
        p: &Parts<'_>,
        flat: &dyn Fn(usize) -> bool,
        pads: &[usize],
    ) -> AVec<(usize, Option<Expr>)> {
        let everything = crate::query::RefRange {
            w: (0, usize::MAX),
            s: (0, usize::MAX),
        };
        let mut out = AVec::new();
        for (k, (s, o)) in p.sources.iter().zip(p.cur.offsets.iter()).enumerate() {
            let Some(d) = s.derived.as_deref().filter(|_| flat(k)) else {
                continue;
            };
            if !d.compound.is_empty() || !d.values.is_empty() {
                continue;
            }
            for (c, e) in d.items.iter().enumerate() {
                if matches!(e, RExpr::Column(..) | RExpr::Rowid(_)) {
                    continue;
                }
                let constant = !pads.contains(&k)
                    && !crate::query::expr_refs_range(e, &everything)
                    && !crate::query::has_sub(e)
                    && !crate::query::has_agg(e)
                    && !has_win(e)
                    && !crate::query::any_scalar(e, &|f| f.nondeterministic());
                let lit = constant
                    .then(|| crate::query::plan_const::<S::Error>(e, &self.env))
                    .flatten()
                    .and_then(|v| literal(arena, &v));
                let coll = crate::query::expr_coll(e).unwrap_or_default();
                // (One without an affinity as it is, for constant
                // propagation to take.)
                let x = lit.map(|lit| match crate::query::item_result_affinity(e) {
                    None => Expr::Collate(
                        Box::new(Expr::Literal(lit)),
                        coll,
                        crate::record::Implicit::YES,
                    ),
                    aff => Expr::TrigValue(lit, aff, Some(coll), None, false),
                });
                out.push((o.saturating_add(c), x));
            }
        }
        out
    }

    /// The WHERE clause of each EXISTS of `stmt`'s own that the pin
    /// makes a join before it pushes terms down (`existsToJoin`; see
    /// `exists_join`), so that its terms over one FROM subquery alone go
    /// there too (v0.17, #111: `EXISTS (SELECT 1 FROM t WHERE s.a <>
    /// s.b)` compared the columns of UNION ALL arms by the compound's
    /// affinity, not each arm's). With the scopes it reads, its own
    /// table's first.
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn exists_bodies<'e>(
        &self,
        arena: &Arena,
        stmt: &'e SelectStmt,
        enclosing: &[crate::query::ScopeGroup],
        cur: &crate::query::ScopeGroup,
    ) -> Result<AVec<(&'e Expr, AVec<crate::query::ScopeGroup>)>, S::Error> {
        fn walk<'e>(e: &'e Expr, out: &mut AVec<&'e SelectStmt>) {
            match e {
                Expr::Binary(crate::sql::BinOp::And, a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
                Expr::ExistsSubquery(q) => out.push(q),
                _ => {}
            }
        }
        let mut found = AVec::new();
        if let Some(w) = &stmt.filter {
            walk(w, &mut found);
        }
        let mut out = AVec::new();
        let end = cur
            .sources
            .iter()
            .zip(cur.offsets.iter())
            .map(|(d, o)| o.saturating_add(d.columns.len()))
            .max()
            .unwrap_or(0);
        for q in found {
            let ([f], Some(w)) = (q.from.as_slice(), &q.filter) else {
                continue;
            };
            if f.derived.is_some()
                || f.args.is_some()
                || q.limit.is_some()
                || !q.compound.is_empty()
                || super::cte::core_is_agg(q, arena)
            {
                continue;
            }
            let (mut descs, mut offs, mut plans) = (AVec::new(), AVec::new(), AVec::new());
            self.plan_from(
                q.from.as_slice(),
                arena,
                enclosing,
                end,
                &mut descs,
                &mut offs,
                &mut plans,
            )?;
            if !matches!(plans.as_slice(), [s] if s.derived.is_none() && s.rec == 0) {
                continue;
            }
            let mut groups = AVec::new();
            groups.push(crate::query::ScopeGroup::new(
                descs,
                offs,
                cur.first_src.saturating_add(cur.sources.len()),
            ));
            groups.push(cur.clone());
            for g in enclosing {
                groups.push(g.clone());
            }
            out.push((w, groups));
        }
        Ok(out)
    }

    /// A subquery marked `flat` that the splice gave up: planned again
    /// with its own access paths, in place of source `i` (its join and
    /// ON clause kept).
    fn replan_flat(
        &self,
        arena: &Arena,
        f: &crate::sql::FromSource,
        enclosing: &[crate::query::ScopeGroup],
        p: &mut Parts<'_>,
        i: usize,
    ) -> Result<(), S::Error> {
        let Some(d) = f.derived.as_deref() else {
            return Ok(());
        };
        let Some(old) = p.sources.as_mut_slice().get_mut(i) else {
            return Ok(());
        };
        if old.derived.is_none() {
            return Ok(());
        }
        let mut descs = AVec::new();
        let mut plans = AVec::new();
        self.plan_derived_source(f, d, arena, enclosing, &mut descs, &mut plans)?;
        if let Some(mut sp) = plans.pop() {
            sp.kind = old.kind;
            sp.nullable = old.nullable;
            sp.on = old.on.take();
            #[cfg(feature = "explain")]
            {
                sp.eqp = core::mem::take(&mut old.eqp);
            }
            *old = sp;
        }
        Ok(())
    }
}

/// The result columns of one arm: its items, or its only VALUES row.
#[cfg(feature = "planner")]
fn arm_row(q: &SubPlan) -> &[RExpr] {
    match q.values.as_slice() {
        [r] => r.as_slice(),
        _ => q.items.as_slice(),
    }
}

/// Whether a core of FROM subquery `d` reads a merged subquery, so that
/// its unread columns may free that one's tables of a column
/// (`replan_pruned`; not one planned for that).
pub(super) fn over_merged(d: &SelectStmt) -> bool {
    d.unread.is_empty()
        && core::iter::once(d)
            .chain(d.compound.iter().map(|(_, c)| c))
            .any(|c| c.from.iter().any(|f| f.flat || f.uflat))
}

/// A body the flattener merges that reads one FROM subquery that a
/// pushed term reaches (one not merged itself, or such a body).
fn passes_on(d: &SelectStmt) -> bool {
    match d.from.as_slice() {
        [g] => {
            d.compound.is_empty()
                && d.values.is_empty()
                // (Not to a LIMITed body merged into it: the term would
                // filter before the LIMIT, the pin's restriction (19);
                // v0.17 fix.)
                && g.derived
                    .as_deref()
                    .is_some_and(|x| !g.flat || (x.limit.is_none() && passes_on(x)))
        }
        _ => false,
    }
}

/// An arm written `SELECT * FROM (...)` over one FROM item whose
/// columns' names are distinct (v0.17 review fix): a pushed term names
/// each column by its name (a later VALUES chain's wrapper, a view or
/// subquery that reads a compound).
fn star_arm(a: &SelectStmt, q: &SubPlan) -> bool {
    let n = q.result_names.as_slice();
    matches!(a.items.as_slice(), [SelectItem::Star(_)])
        && a.from.len() == 1
        && n.iter().enumerate().all(|(i, x)| {
            !n.iter()
                .skip(i + 1)
                .any(|y| x.as_slice().eq_ignore_ascii_case(y.as_slice()))
        })
}

/// Value `v` as a literal; `None` when memory runs out.
fn literal(arena: &Arena, v: &OwnedValue) -> Option<crate::sql::Literal> {
    use crate::sql::Literal;
    Some(match v {
        OwnedValue::Null => Literal::Null,
        OwnedValue::Integer(i) => Literal::Integer(*i),
        OwnedValue::Real(r) => Literal::Real(*r),
        OwnedValue::Text(t) => Literal::Text(arena.alloc_copy_handle(t.as_slice()).ok()?),
        OwnedValue::Blob(b) => Literal::Blob(arena.alloc_copy_handle(b.as_slice()).ok()?),
    })
}

/// A one-row VALUES core as the pin's one-row select (`SF_Values`), so
/// a pushed term can be its WHERE (v0.17 review fix): its values as
/// result items named `column1`, `column2`, ... as the VALUES names
/// them. Anything else is left as it is.
fn values_as_select<E>(arena: &Arena, c: &mut SelectStmt) -> Result<(), E> {
    if c.values.len() != 1 {
        return Ok(());
    }
    let Some(row) = c.values.pop() else {
        return Ok(());
    };
    for (i, e) in row.into_iter().enumerate() {
        let mut name = AVec::new();
        name.extend_from_slice(b"column");
        crate::record::render_int((i as i64).saturating_add(1), &mut name);
        let h = arena.alloc_copy_handle(name.as_slice())?;
        c.items.push(SelectItem::Expr(e, Some(h), h));
    }
    Ok(())
}

/// The columns of the co-routines and materialisations of the core
/// that nothing reads become NULL (the pin computes only the result
/// columns its reader uses, unless the subquery is a CTE's reference
/// or correlated, DISTINCT, an aggregate, windowed, MATERIALIZED, a
/// compound other than UNION ALL, or its ORDER BY names the column).
fn prune(p: &mut Parts<'_>) -> AVec<(usize, AVec<usize>)> {
    let offs = p.cur.offsets.clone();
    let (items, filter, group_by, having, order_by) = (
        &mut *p.items,
        &mut *p.filter,
        &mut *p.group_by,
        &mut *p.having,
        &mut *p.order_by,
    );
    prune_sources(
        p.sources.as_mut_slice(),
        offs.as_slice(),
        !p.raw,
        &mut |mark: &dyn Fn(usize, bool) -> usize| {
            for e in items.as_mut_slice() {
                remap_expr(e, mark);
            }
            for e in filter.iter_mut() {
                remap_expr(e, mark);
            }
            for e in group_by.as_mut_slice() {
                remap_expr(e, mark);
            }
            for e in having.iter_mut() {
                remap_expr(e, mark);
            }
            for (e, _) in order_by.as_mut_slice() {
                remap_expr(e, mark);
            }
        },
    )
}

/// A slot marker `prune_sources` hands its reader walk.
pub(super) type Mark<'m> = &'m dyn Fn(usize, bool) -> usize;

/// `prune` over FROM sources `sources` (their columns at `offs`), of
/// which `reads` walks every expression outside the sources
/// themselves — the SELECT core's clauses, or an UPDATE ... FROM's
/// SET expressions and WHERE clause (v0.17 review fix: there every
/// column was computed). Then the pin's reuse of one view's
/// materialization by its copies in one FROM clause
/// (`isSelfJoinView`) is settled: a copy that lost a column computes
/// its own rows (the pin marks it changed, `SF_PushDown`), the copies
/// left share one, and a lone one is materialized when a later copy
/// stands beside it (`fromClauseTermCanBeCoroutine`'s rule 5), else
/// planned on its own (`settle`; not for a body its reader merges).
/// A NOT MATERIALIZED CTE's reference the pin runs as a co-routine is
/// computed alone. Returns the sources with unread
/// columns, and those.
pub(super) fn prune_sources(
    sources: &mut [SourcePlan],
    offs: &[usize],
    settle: bool,
    reads: &mut dyn FnMut(Mark<'_>),
) -> AVec<(usize, AVec<usize>)> {
    let n = sources.len();
    let mut dropped = AVec::new();
    for i in 0..n {
        let (Some(sp), Some(&o)) = (sources.get(i), offs.get(i)) else {
            continue;
        };
        let Some(dp) = sp.derived.as_deref() else {
            continue;
        };
        if tvf_source(sp)
            || sp.rec != 0
            || dp.is_cte
            || !dp.uncorrelated
            || dp.distinct
            || dp.has_agg
            || !dp.group_by.is_empty()
            || dp.rec.is_some()
            || !dp.values.is_empty()
            || dp.items.iter().any(has_win)
            || dp.compound.iter().any(|(op, t)| {
                *op != crate::sql::CompoundOp::UnionAll
                    || !t.values.is_empty()
                    || t.distinct
                    || t.has_agg
                    || t.items.iter().any(has_win)
            })
        {
            continue;
        }
        let nk = sp.ncols;
        // Which of its columns any part of the core reads.
        let used = core::cell::RefCell::new({
            let mut v: AVec<bool> = AVec::new();
            for _ in 0..nk {
                v.push(false);
            }
            v
        });
        {
            let mark = |v: usize, src: bool| -> usize {
                if !src
                    && let Some(c) = v.checked_sub(o).filter(|c| *c < nk)
                    && let Ok(mut u) = used.try_borrow_mut()
                    && let Some(x) = u.as_mut_slice().get_mut(c)
                {
                    *x = true;
                }
                v
            };
            reads(&mark);
            for (j, s) in sources.iter_mut().enumerate() {
                if let Some(on) = s.on.as_mut() {
                    remap_expr(on, &mark);
                }
                for a in s.access.iter_mut().chain(s.unmatched.iter_mut()) {
                    crate::query::remap_access(a, &mark);
                }
                // A table-valued function's arguments may read it; a
                // FROM subquery's own plan never does.
                if j != i
                    && tvf_source(s)
                    && let Some(d) = s.derived.as_deref_mut()
                {
                    crate::query::remap_plan(d, &mark);
                }
                #[cfg(feature = "fts5")]
                if let Some(vt) = &mut s.vt {
                    for (_, _, args, _) in vt.ors.as_mut_slice() {
                        for a in args.as_mut_slice() {
                            remap_expr(a, &mark);
                        }
                    }
                }
            }
        }
        let used = used.into_inner();
        let Some(dp) = sources.get_mut(i).and_then(|s| s.derived.as_deref_mut()) else {
            continue;
        };
        let mut lost: AVec<usize> = AVec::new();
        let mut changed = false;
        for c in 0..nk {
            if used.as_slice().get(c).copied().unwrap_or(true) {
                continue;
            }
            // A column its ORDER BY names is computed for the sort.
            let named = dp.comp_order.iter().any(|(j, _)| *j == c)
                || dp.items.as_slice().get(c).is_some_and(|it| {
                    dp.order_by
                        .iter()
                        .any(|(e, _)| crate::query::same_expr(e, it))
                });
            if named {
                continue;
            }
            if let Some(it) = dp.items.as_mut_slice().get_mut(c) {
                changed |= !matches!(it, RExpr::Literal(OwnedValue::Null));
                *it = RExpr::Literal(OwnedValue::Null);
            }
            for (_, t) in dp.compound.as_mut_slice() {
                if let Some(it) = t.items.as_mut_slice().get_mut(c) {
                    changed |= !matches!(it, RExpr::Literal(OwnedValue::Null));
                    *it = RExpr::Literal(OwnedValue::Null);
                }
            }
            lost.push(c);
        }
        // A view's copy that lost a column computes its own rows.
        if changed && dp.grp != 0 {
            dp.mat = 0;
        }
        if !lost.is_empty() {
            dropped.push((i, lost));
        }
    }
    if !settle {
        return dropped;
    }
    // A NOT MATERIALIZED CTE's reference in a co-routine's place (no
    // later reference of this FROM clause shares it) is one.
    for i in 0..n {
        let lazy = match sources.get(i).and_then(|s| s.derived.as_deref()) {
            Some(d) if d.lazy && d.mat != 0 => d.mat,
            _ => continue,
        };
        let later = sources
            .iter()
            .skip(i + 1)
            .any(|s| s.derived.as_deref().is_some_and(|d| d.mat == lazy));
        if !later
            && coroutine_at(sources, i)
            && let Some(d) = sources.get_mut(i).and_then(|s| s.derived.as_deref_mut())
        {
            d.mat = 0;
        }
    }
    // The copies of each view group left sharing.
    for i in 0..n {
        let g = match sources.get(i).and_then(|s| s.derived.as_deref()) {
            Some(d) if d.grp != 0 && d.mat != 0 => d.grp,
            _ => continue,
        };
        let member = |s: &SourcePlan| s.derived.as_deref().is_some_and(|d| d.grp == g);
        let sharing = |s: &SourcePlan| {
            s.derived
                .as_deref()
                .is_some_and(|d| d.grp == g && d.mat != 0)
        };
        let before = sources.iter().take(i).any(sharing);
        if before {
            continue;
        }
        let others = sources.iter().skip(i + 1).any(sharing);
        let later = sources.iter().skip(i + 1).any(member);
        if !others
            && !later
            && let Some(d) = sources.get_mut(i).and_then(|s| s.derived.as_deref_mut())
        {
            d.mat = 0;
        }
    }
    dropped
}

/// Whether FROM subquery `i` of `sources` runs as a co-routine.
pub(super) fn is_coroutine(sources: &[SourcePlan], i: usize) -> bool {
    sources
        .get(i)
        .and_then(|s| s.derived.as_deref())
        .is_some_and(|d| d.mat == 0)
        && coroutine_at(sources, i)
}

/// Whether source `i` of `sources` stands where the pin's
/// `fromClauseTermCanBeCoroutine` allows a co-routine: no RIGHT /
/// FULL join, and the first source, or one after plain tables of
/// inner joins only (no LEFT or CROSS JOIN up to it: v0.17 fix).
pub(super) fn coroutine_at(sources: &[SourcePlan], i: usize) -> bool {
    !sources.iter().any(|s| s.kind.pads_left())
        && (i == 0
            || sources.iter().take(i + 1).enumerate().all(|(j, s)| {
                !matches!(
                    s.kind,
                    crate::sql::JoinKind::Left
                        | crate::sql::JoinKind::Full
                        | crate::sql::JoinKind::Cross
                ) && (j == i || s.derived.is_none())
            }))
}

/// Whether nested plan `q` of an `EXISTS` term is one the pin's
/// `existsToJoin` turns into a join loop: one table (no view,
/// CTE, subquery, virtual table or table-valued function), no
/// aggregate, compound, window function or LIMIT / OFFSET of its own
/// (only the implicit first-row LIMIT 1 every EXISTS gets).
fn exists_ok(q: &SubPlan) -> bool {
    let [s] = q.sources.as_slice() else {
        return false;
    };
    let implicit = matches!(&q.limit, Some(RExpr::Literal(OwnedValue::Integer(1))));
    implicit
        && q.offset.is_none()
        && !q.has_agg
        && q.group_by.is_empty()
        && q.having.is_none()
        && q.compound.is_empty()
        && q.values.is_empty()
        && q.rec.is_none()
        && !q.items.iter().any(has_win)
        && !q.filter.as_ref().is_some_and(crate::query::has_agg)
        && s.derived.is_none()
        && !tvf_source(s)
        && s.rec == 0
        // (A table of another database read in place: v0.17 `attach`,
        // `Connection::owner`; one read whole has root 0.)
        && (cfg!(feature = "attach") || !s.temp)
        && s.root > 1
        && s.kind == crate::sql::JoinKind::Inner
        && s.on.is_none()
}

/// The pin's `existsToJoin`: each `EXISTS (SELECT ... FROM t WHERE
/// w)` AND term of the WHERE clause becomes the literal 1, `t` a
/// semi-join source after the core's (`SubSource::exists`: its loop
/// stops at its first row that makes a joined row) and `w` a term of
/// the WHERE clause. Not under OR / NOT, nor from an ON clause; not
/// with a RIGHT / FULL join.
fn exists_join(p: &mut Parts<'_>, base: (usize, usize), stmt: &SelectStmt) {
    let Some(w) = stmt.filter.as_ref() else {
        return;
    };
    if p.sources.iter().any(|s| s.kind.pads_left()) {
        return;
    }
    // The WHERE clause's own terms are the last of the resolved
    // filter's (an inner join's hoisted ON terms come first).
    // Per AND term of the WHERE as written: an EXISTS over one table
    // (the pin rewrites it before flattening the subquery's own FROM
    // subqueries, so one over a view or FROM subquery stays).
    let mut ast: AVec<bool> = AVec::new();
    {
        fn walk(e: &Expr, out: &mut AVec<bool>) {
            match e {
                Expr::Binary(crate::sql::BinOp::And, a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
                Expr::ExistsSubquery(q) => out.push(
                    q.compound.is_empty()
                        && matches!(q.from.as_slice(), [f] if f.derived.is_none()
                            && f.args.is_none()),
                ),
                // A row value's `=` / `IS` resolves to one term per
                // element (v0.17 review fix: the count lost its place).
                Expr::Binary(crate::sql::BinOp::Eq | crate::sql::BinOp::Is, l, r) => {
                    let n = match (&**l, &**r) {
                        (Expr::Vector(v), _) | (_, Expr::Vector(v)) => v.len().max(1),
                        _ => 1,
                    };
                    for _ in 0..n {
                        out.push(false);
                    }
                }
                _ => out.push(false),
            }
        }
        walk(w, &mut ast);
    }
    if !ast.iter().any(|x| *x) {
        return;
    }
    let ast_terms = ast.len();
    let Some(f) = p.filter.take() else {
        return;
    };
    let mut terms = AVec::new();
    and_terms(f, &mut terms);
    // (Fewer terms than written: the count cannot place them.)
    if terms.len() < ast_terms {
        *p.filter = and_all(terms);
        return;
    }
    let first_where = terms.len().saturating_sub(ast_terms);
    let mut added: AVec<RExpr> = AVec::new();
    for t in first_where..terms.len() {
        if p.sources.len() >= 64 {
            break;
        }
        let written = ast
            .as_slice()
            .get(t - first_where)
            .copied()
            .unwrap_or(false);
        let ok =
            written && matches!(terms.as_slice().get(t), Some(RExpr::SubExists(q)) if exists_ok(q));
        if !ok {
            continue;
        }
        let Some(slot) = terms.as_mut_slice().get_mut(t) else {
            continue;
        };
        let RExpr::SubExists(q) = core::mem::replace(slot, RExpr::Literal(OwnedValue::Integer(1)))
        else {
            continue;
        };
        let mut q = *q;
        let Some(mut src) = q.sources.pop() else {
            continue;
        };
        // The new source's slots are the subquery's own (past the
        // core); every other nested subquery's move past it.
        let w_now: usize = p.sources.iter().map(|s| s.ncols).sum();
        let at = (
            base.0.saturating_add(w_now),
            base.1.saturating_add(p.sources.len()),
        );
        let by = src.ncols;
        let shift = |v: usize, s: bool| -> usize {
            if s {
                if v >= at.1 { v.saturating_add(1) } else { v }
            } else if v >= at.0 {
                v.saturating_add(by)
            } else {
                v
            }
        };
        for e in p.items.as_mut_slice() {
            remap_expr(e, &shift);
        }
        for e in terms.as_mut_slice() {
            remap_expr(e, &shift);
        }
        for e in added.as_mut_slice() {
            remap_expr(e, &shift);
        }
        for e in p.group_by.as_mut_slice() {
            remap_expr(e, &shift);
        }
        for e in p.having.iter_mut() {
            remap_expr(e, &shift);
        }
        for (e, _) in p.order_by.as_mut_slice() {
            remap_expr(e, &shift);
        }
        for s in p.sources.as_mut_slice() {
            if let Some(on) = s.on.as_mut() {
                remap_expr(on, &shift);
            }
            if tvf_source(s)
                && let Some(d) = s.derived.as_deref_mut()
            {
                crate::query::remap_plan(d, &shift);
            }
        }
        if let Some(qf) = q.filter.take() {
            added.push(qf);
        }
        src.access = None;
        src.exists = true;
        #[cfg(feature = "explain")]
        {
            src.eqp.base = at.0;
            src.eqp.joined = false;
            src.eqp.omit = false;
            src.eqp.bloom_lines = 0;
        }
        let mut cols = AVec::new();
        for a in src.affs.iter() {
            cols.push((AVec::new(), *a));
        }
        p.cur.offsets.push(at.0);
        p.cur
            .sources
            .push(SourceDesc::new(AVec::new(), cols, src.rowid_alias, true));
        p.sources.push(src);
    }
    for a in added {
        terms.push(a);
    }
    *p.filter = and_all(terms);
}

/// Where an expression stands in its parent, for `subst_cols`.
#[derive(Clone, Copy)]
enum Place<'e> {
    /// The left operand of `=`, `<`, `<=`, `>`, `>=` or IS.
    Left,
    /// Their right one, beside this left one.
    Right(&'e Expr),
    /// The left operand of an IN over this one item.
    In(&'e Expr),
    Other,
}

/// Replace each column reference of `e` (outside subqueries, which
/// the caller has none of) for which `f` gives an expression; `place`
/// is where `e` stands.
fn subst_cols(e: &mut Expr, place: Place<'_>, f: &mut dyn FnMut(&Expr, Place<'_>) -> Option<Expr>) {
    if matches!(e, Expr::Column { .. }) {
        if let Some(x) = f(e, place) {
            *e = x;
        }
        return;
    }
    use crate::sql::BinOp;
    match e {
        Expr::Binary(
            BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Is,
            a,
            c,
        ) => {
            subst_cols(a, Place::Left, f);
            subst_cols(c, Place::Right(a), f);
        }
        Expr::Binary(_, a, c) | Expr::Like(a, c, _) => {
            subst_cols(a, Place::Other, f);
            subst_cols(c, Place::Other, f);
        }
        Expr::Neg(a)
        | Expr::Pos(a)
        | Expr::Not(a)
        | Expr::IsNull(a, _)
        | Expr::Cast(a, _)
        | Expr::Collate(a, ..)
        | Expr::BitNot(a)
        | Expr::RowItem(a, ..) => subst_cols(a, Place::Other, f),
        Expr::Vector(l) => {
            for x in l.as_mut_slice() {
                subst_cols(x, Place::Other, f);
            }
        }
        Expr::InList(a, l, _) => {
            let place = match l.as_slice() {
                [c] => Place::In(c),
                _ => Place::Other,
            };
            subst_cols(a, place, f);
            for x in l.as_mut_slice() {
                subst_cols(x, Place::Other, f);
            }
        }
        Expr::Between(a, c, d, _) => {
            subst_cols(a, Place::Other, f);
            subst_cols(c, Place::Other, f);
            subst_cols(d, Place::Other, f);
        }
        Expr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(x) = base {
                subst_cols(x, Place::Other, f);
            }
            for (w, t) in whens.as_mut_slice() {
                subst_cols(w, Place::Other, f);
                subst_cols(t, Place::Other, f);
            }
            if let Some(x) = otherwise {
                subst_cols(x, Place::Other, f);
            }
        }
        Expr::Func { args, clause, .. } => {
            for x in args.as_mut_slice() {
                subst_cols(x, Place::Other, f);
            }
            if let Some(c) = clause {
                for (x, _) in c.order_by.as_mut_slice() {
                    subst_cols(x, Place::Other, f);
                }
                if let Some(x) = &mut c.filter {
                    subst_cols(x, Place::Other, f);
                }
            }
        }
        #[cfg(feature = "triggers")]
        Expr::Raise(_, Some(a), _) => subst_cols(a, Place::Other, f),
        _ => {}
    }
}
