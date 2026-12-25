//! UNION ALL subqueries flattened into their reader (#60, `planner`).
//!
//! The pin's `flattenSubquery` turns `SELECT x FROM (a UNION ALL b)
//! WHERE w` into `SELECT x FROM a WHERE w UNION ALL SELECT x FROM b
//! WHERE w` (its restriction 17): each arm is then planned with the
//! reader's own clauses, so an arm's index serves the reader's WHERE,
//! join and ORDER BY. The view / CTE expansion marks the subqueries
//! its restrictions allow (`FromSource::uflat`, settled in
//! `session::cte`); this pass rewrites the statement before it is
//! planned, as the pin rewrites its parse tree:
//!
//! - The reader is copied once per arm, the subquery replaced by that
//!   arm alone, which the ordinary flattener (`session::flatten`) then
//!   merges. The copies keep the reader's select numbers, and the
//!   subquery's columns the leftmost arm's names.
//! - A plain subquery the reader merges is unfolded where it is
//!   written only if the reader could be unfolded itself: the pin
//!   merges it first and meets the UNION ALL as the reader's own.
//! - Each column's affinity must agree over the arms (17h). Its
//!   collation is the leftmost arm's, which an arm with another takes
//!   as an implicit one.
//! - An ORDER BY of the reader must name result columns (18): the
//!   rewritten compound fails to plan otherwise, and the statement is
//!   planned as it was written.
//! - A reader that is itself a member of a compound gives its copies
//!   to that compound, under its own operator. `SelectStmt::nest`
//!   remembers which cores one reader became, for EXPLAIN QUERY PLAN
//!   (the pin codes them as a compound inside the member's place).

use super::*;
use crate::record::Coll;
use crate::sql::{CompoundOp, CteUse, Expr, FromSource, JoinKind, Literal, RecMark, SelectItem};

/// The FROM subquery `f` reads, unless it is a recursive CTE's body
/// (its setup and steps are planned, and unfolded, one by one).
fn body(f: &FromSource) -> Option<&SelectStmt> {
    match f.cte.as_deref() {
        Some(c) if !matches!(c.rec, RecMark::None) => None,
        _ => f.derived.as_deref(),
    }
}

/// Whether `s` holds a FROM subquery to unfold, itself or in the FROM
/// subqueries it merges or unfolds (any other is planned, and unfolded,
/// on its own).
fn marked(s: &SelectStmt) -> bool {
    core::iter::once(s)
        .chain(s.compound.iter().map(|(_, c)| c))
        .any(|c| {
            c.from
                .iter()
                .any(|f| f.uflat || f.flat && body(f).is_some_and(marked))
        })
}

/// Whether the pin turns core `c` over its UNION ALL subquery into the
/// sum of its arms' counts (`countOfViewOptimization`): `SELECT
/// count(*) FROM (a UNION ALL b)`, no other clause, the arms with no
/// WHERE, LIMIT, aggregate or DISTINCT, not a CTE's body; plain
/// subqueries around the UNION ALL are merged first (`f.flat`). The
/// expansion marks such a source (`FromSource::uflat`).
pub(super) fn counts(c: &SelectStmt, arena: &Arena) -> bool {
    let call = match c.items.as_slice() {
        [
            SelectItem::Expr(
                Expr::Func {
                    name,
                    star: true,
                    clause: None,
                    ..
                },
                ..,
            ),
        ] => eq_ci(handle_bytes(arena, *name), b"count"),
        _ => false,
    };
    let bare = c.filter.is_none()
        && c.group_by.is_empty()
        && c.having.is_none()
        && c.order_by.is_empty()
        && c.compound.is_empty();
    let [f] = c.from.as_slice() else {
        return false;
    };
    call && bare && counted(f, arena).is_some()
}

/// The UNION ALL `counts` sums the arms of, under source `f`.
fn counted<'x>(mut f: &'x FromSource, arena: &Arena) -> Option<&'x SelectStmt> {
    loop {
        let d = body(f)?;
        if !d.compound.is_empty() {
            let arm = |c: &SelectStmt| {
                c.filter.is_none()
                    && !c.distinct
                    && c.values.is_empty()
                    && !cte::core_is_agg(c, arena)
            };
            return (f.cte.as_ref().is_none_or(|c| c.view && c.mat == 0)
                && d.limit.is_none()
                && arm(d)
                && d.compound
                    .iter()
                    .all(|(op, c)| *op == CompoundOp::UnionAll && arm(c)))
            .then_some(d);
        }
        match d.from.as_slice() {
            [g] if f.flat && d.filter.is_none() && d.limit.is_none() => f = g,
            _ => return None,
        }
    }
}

/// Rewrite core `c` (`counts`) as `(SELECT count(*) FROM a) + ...`.
fn count_arms(c: &mut SelectStmt, arena: &Arena) {
    let Some(d) = c.from.as_slice().first().and_then(|f| counted(f, arena)) else {
        return;
    };
    let Some(SelectItem::Expr(call, _, text)) = c.items.as_slice().first() else {
        return;
    };
    let mut d = d.clone();
    let tails = core::mem::take(&mut d.compound);
    let mut arms = AVec::new();
    arms.push(d);
    for (_, t) in tails {
        arms.push(t);
    }
    let mut sum: Option<Expr> = None;
    while let Some(mut a) = arms.pop() {
        a.items = AVec::new();
        a.items.push(SelectItem::Expr(call.clone(), None, *text));
        a.order_by = AVec::new();
        a.nest = AVec::new();
        a.first_row = 1;
        // (An arm that reads a UNION ALL of its own counts it as it is,
        // unless this rewriting applies again.)
        if !counts(&a, arena) {
            for f in a.from.as_mut_slice() {
                f.uflat = false;
            }
        }
        let x = Expr::ScalarSubquery(Box::new(a));
        sum = Some(match sum {
            None => x,
            Some(r) => Expr::Binary(crate::sql::BinOp::Add, Box::new(x), Box::new(r)),
        });
    }
    if let (Some(sum), Some(SelectItem::Expr(e, ..))) = (sum, c.items.as_mut_slice().first_mut()) {
        *e = sum;
        c.from = AVec::new();
    }
}

/// Clear every mark of `s`.
pub(super) fn unmark(s: &mut SelectStmt) {
    clear(s);
    for (_, c) in s.compound.as_mut_slice() {
        clear(c);
    }
}

fn clear(c: &mut SelectStmt) {
    for f in c.from.as_mut_slice() {
        f.uflat = false;
        if body(f).is_some()
            && let Some(d) = f.derived.as_deref_mut()
        {
            unmark(d);
        }
    }
}

/// Whether core `c`, a member of a compound when `compound`, may be
/// unfolded over its source `i` (the reader's half of restriction 17,
/// and the LIMIT ones: 8, 9, 13, 15, 19, 21; the source's own LIMIT is
/// `lim`).
fn may(c: &SelectStmt, i: usize, compound: bool, lim: bool, arena: &Arena) -> bool {
    !c.distinct
        && !cte::core_is_agg(c, arena)
        && !cte::core_win(c)
        && !c
            .from
            .iter()
            .skip(i)
            .any(|f| matches!(f.kind, JoinKind::Right | JoinKind::Full))
        && c.from
            .as_slice()
            .get(i)
            .is_some_and(|f| f.kind != JoinKind::Left)
        && !(lim && (compound || c.from.len() > 1 || c.filter.is_some() || c.limit.is_some()))
}

/// How many cores `s` could unfold into.
fn size(s: &SelectStmt) -> usize {
    core::iter::once(s)
        .chain(s.compound.iter().map(|(_, c)| c))
        .fold(0, |n, c| {
            n.saturating_add(c.from.iter().fold(1, |m, f| match f.derived.as_deref() {
                Some(d) if f.uflat || f.flat => m.saturating_mul(size(d)),
                _ => m,
            }))
        })
}

/// The most cores a statement is unfolded into: a join of several long
/// UNION ALL subqueries stays as written past it.
const MAX_CORES: usize = 1000;

/// The cores a reader became, joined by UNION ALL, and the groups of
/// them (`SelectStmt::nest`).
struct Cores {
    cores: AVec<SelectStmt>,
    nest: AVec<(usize, usize)>,
}

/// `stmt` with none of its cores to be unfolded, planned as written.
/// The subqueries they do not merge keep their marks: each is unfolded
/// (or not) when it is planned.
#[inline(never)]
pub(super) fn unmarked(stmt: &SelectStmt) -> Box<SelectStmt> {
    fn own(c: &mut SelectStmt) {
        for f in c.from.as_mut_slice() {
            f.uflat = false;
            if f.flat
                && body(f).is_some()
                && let Some(d) = f.derived.as_deref_mut()
            {
                own(d);
                for (_, c) in d.compound.as_mut_slice() {
                    own(c);
                }
            }
        }
    }
    let mut s = Box::new(stmt.clone());
    own(&mut s);
    for (_, c) in s.compound.as_mut_slice() {
        own(c);
    }
    s
}

impl<S: Storage> Connection<S> {
    /// `stmt` with its marked UNION ALL subqueries unfolded, or None
    /// when it has none. `enclosing`: the scopes its FROM subqueries
    /// resolve in.
    #[inline(never)]
    pub(super) fn unfold(
        &self,
        stmt: &SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Option<Box<SelectStmt>> {
        if !marked(stmt) {
            return None;
        }
        if size(stmt) > MAX_CORES {
            return Some(unmarked(stmt));
        }
        let mut s = Box::new(stmt.clone());
        self.unfold_in(&mut s, arena, enclosing, true);
        Some(s)
    }

    /// Unfold `s` in place, its FROM subqueries first; `allow`: its own
    /// cores may become several.
    fn unfold_in(
        &self,
        s: &mut SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
        allow: bool,
    ) {
        self.unfold_count(s, arena, enclosing);
        for (_, c) in s.compound.as_mut_slice() {
            self.unfold_count(c, arena, enclosing);
        }
        let n = s.compound.len();
        // (The statement's LIMIT is its last core's on the pin.)
        let lim = s.limit.is_some() || s.offset.is_some() || s.first_row != 0;
        self.unfold_subs(s, arena, enclosing, allow, n > 0);
        for (_, c) in s.compound.as_mut_slice() {
            self.unfold_subs(c, arena, enclosing, allow, true);
        }
        if !allow
            || !core::iter::once(&*s)
                .chain(s.compound.iter().map(|(_, c)| c))
                .any(|c| c.from.iter().any(|f| f.uflat))
        {
            return;
        }
        // The members, the head's core without what belongs to the
        // statement.
        let tails = core::mem::take(&mut s.compound);
        let order = core::mem::take(&mut s.order_by);
        let (limit, offset) = (s.limit.take(), s.offset.take());
        let with = s.with.take();
        // The ORDER BY by result-column number, which every member's
        // plan can sort (or read in order) by.
        let order = self.by_number(s, order, tails.as_slice(), arena);
        let old = core::mem::take(&mut s.nest);
        let first_row = core::mem::take(&mut s.first_row);
        let mut members = AVec::new();
        members.push((CompoundOp::UnionAll, s.clone()));
        for t in tails {
            members.push(t);
        }
        let mut out: AVec<(CompoundOp, SelectStmt)> = AVec::new();
        let mut nest: AVec<(usize, usize)> = AVec::new();
        // Where each member starts now, and one past the last.
        let mut at: AVec<usize> = AVec::new();
        let mut body_limit = None;
        for (op, mut c) in members {
            let first = out.len();
            at.push(first);
            let r = if op == CompoundOp::Intersect {
                // (`x INTERSECT (a UNION ALL b)` is no chain of
                // members: it stays a subquery.)
                clear(&mut c);
                one(c)
            } else {
                self.unfold_core(c, arena, enclosing, (n > 0, lim), &mut body_limit)
            };
            let m = r.cores.len();
            for c in r.cores {
                out.push((op, c));
            }
            for (a, b) in r.nest.iter() {
                nest.push((first + a, first + b));
            }
            if m > 1 && n > 0 {
                nest.push((first, first + m - 1));
            }
        }
        at.push(out.len());
        for (a, b) in old.iter() {
            let i = at.as_slice().get(*a).copied().unwrap_or(0);
            let j = at.as_slice().get(*b + 1).copied().unwrap_or(1);
            nest.push((i, j.saturating_sub(1)));
        }
        let mut it = out.into_iter();
        if let Some((_, c)) = it.next() {
            *s = c;
        }
        let mut compound = AVec::new();
        for t in it {
            compound.push(t);
        }
        s.compound = compound;
        s.nest = nest;
        s.order_by = order;
        s.limit = limit.or(body_limit);
        s.offset = offset;
        s.with = with;
        s.first_row = first_row;
    }

    /// Rewrite core `c` when `counts` holds, once its subquery is known
    /// to plan (the rewriting drops its result columns).
    fn unfold_count(
        &self,
        c: &mut SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) {
        if let Some(f) = c.from.as_slice().first()
            && f.uflat
            && counts(c, arena)
        {
            if self.body_shape(f, arena, enclosing).is_some() {
                count_arms(c, arena);
            } else {
                clear(c);
            }
        }
    }

    /// Unfold the FROM subqueries of core `c`. A plain one the core
    /// merges is unfolded only when the core could be.
    fn unfold_subs(
        &self,
        c: &mut SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
        allow: bool,
        compound: bool,
    ) {
        for i in 0..c.from.len() {
            let (flat, lim) = match c.from.as_slice().get(i) {
                Some(f) if (f.flat || f.uflat) && body(f).is_some() => (
                    f.flat,
                    f.derived.as_ref().is_some_and(|d| d.limit.is_some()),
                ),
                _ => continue,
            };
            let ok = allow && may(c, i, compound, lim, arena);
            let Some(f) = c.from.as_mut_slice().get_mut(i) else {
                continue;
            };
            if !allow {
                f.uflat = false;
            }
            let Some(d) = f.derived.as_deref_mut() else {
                continue;
            };
            let was = if flat { Some(d.clone()) } else { None };
            self.unfold_in(d, arena, enclosing, !flat || ok);
            // The body became a UNION ALL: the core's own subquery now,
            // if the pin's flattener would take it.
            if let Some(mut was) = was
                && !d.compound.is_empty()
            {
                // (Its ORDER BY would be the core's: such a body stays
                // as written.)
                if d.order_by.is_empty() && self.uniform(f, arena, enclosing).is_some() {
                    f.flat = false;
                    f.uflat = true;
                } else {
                    unmark(&mut was);
                    f.derived = Some(Box::new(was));
                }
            }
        }
    }

    /// Core `c` copied over the arms of its first marked subquery (each
    /// copy then over its next one).
    fn unfold_core(
        &self,
        mut c: SelectStmt,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
        (compound, lim): (bool, bool),
        body_limit: &mut Option<Box<Expr>>,
    ) -> Cores {
        for i in 0..c.from.len() {
            let Some(f) = c.from.as_mut_slice().get_mut(i) else {
                continue;
            };
            if !core::mem::take(&mut f.uflat) {
                continue;
            }
            // (Restriction 13: one LIMIT.)
            let sub_lim = f.derived.as_ref().is_some_and(|d| d.limit.is_some());
            if sub_lim && (lim || compound) {
                continue;
            }
            let Some((names, colls)) = self.uniform(f, arena, enclosing) else {
                continue;
            };
            let Some(body) = f.derived.take() else {
                continue;
            };
            let mut body = *body;
            if sub_lim {
                *body_limit = body.limit.take();
            }
            let mut arms: AVec<SelectStmt> = AVec::new();
            let tails = core::mem::take(&mut body.compound);
            let nest = core::mem::take(&mut body.nest);
            body.with = None;
            arms.push(body);
            for ((_, mut t), own) in tails.into_iter().zip(colls.iter()) {
                for (it, c) in t.items.as_mut_slice().iter_mut().zip(own.iter()) {
                    if let (SelectItem::Expr(e, ..), Some(c)) = (it, c) {
                        let x = core::mem::replace(e, Expr::Literal(Literal::Null));
                        *e = Expr::Collate(Box::new(x), *c, crate::record::Implicit::YES);
                    }
                }
                arms.push(t);
            }
            let u = f.cte.get_or_insert_with(|| {
                Box::new(CteUse {
                    #[cfg(feature = "error_text")]
                    name: f.table,
                    columns: AVec::new(),
                    rec: RecMark::None,
                    view: false,
                    mat: 0,
                    is_cte: false,
                    lazy: false,
                    grp: 0,
                })
            });
            u.columns = names;
            u.grp = 0;
            f.flat = true;
            let mut out = Cores {
                cores: AVec::new(),
                nest: AVec::new(),
            };
            let mut at: AVec<usize> = AVec::new();
            for a in arms {
                let mut copy = c.clone();
                if let Some(f) = copy.from.as_mut_slice().get_mut(i) {
                    f.derived = Some(Box::new(a));
                }
                let first = out.cores.len();
                at.push(first);
                let r = self.unfold_core(copy, arena, enclosing, (true, lim), body_limit);
                let m = r.cores.len();
                for x in r.cores {
                    out.cores.push(x);
                }
                for (a, b) in r.nest.iter() {
                    out.nest.push((first + a, first + b));
                }
                if m > 1 {
                    out.nest.push((first, first + m - 1));
                }
            }
            at.push(out.cores.len());
            for (a, b) in nest.iter() {
                let i = at.as_slice().get(*a).copied().unwrap_or(0);
                let j = at.as_slice().get(*b + 1).copied().unwrap_or(1);
                out.nest.push((i, j.saturating_sub(1)));
            }
            return out;
        }
        one(c)
    }

    /// Compound `stmt` with the ORDER BY terms that name a result column
    /// as its number (`by_number`), so that its members can deliver the
    /// order; None when no term changes.
    #[inline(never)]
    pub(super) fn numbered(&self, stmt: &SelectStmt, arena: &Arena) -> Option<Box<SelectStmt>> {
        let plain = |e: &Expr| matches!(e, Expr::Literal(_));
        if stmt.compound.is_empty() || stmt.order_by.iter().all(|(e, _)| plain(e)) {
            return None;
        }
        let order = self.by_number(stmt, stmt.order_by.clone(), stmt.compound.as_slice(), arena);
        let mut s = Box::new(stmt.clone());
        s.order_by = order;
        Some(s)
    }

    /// ORDER BY `order` of the compound of `head` and `tails` with every
    /// term that names a result column as that column's number (the
    /// pin's `resolveCompoundOrderBy`: a term's `AS` name, else its
    /// expression, over the members left to right).
    fn by_number(
        &self,
        head: &SelectStmt,
        mut order: OrderBy,
        tails: &[(CompoundOp, SelectStmt)],
        arena: &Arena,
    ) -> OrderBy {
        for (e, _) in order.as_mut_slice() {
            let mut e = e;
            while let Expr::Collate(x, ..) = e {
                e = x;
            }
            if let Some(i) = self.order_col(e, head, tails, arena)
                && let Ok(n) = i64::try_from(i + 1)
            {
                *e = Expr::Literal(Literal::Integer(n));
            }
        }
        order
    }

    /// The result column ORDER BY term `e` of a compound names, if the
    /// members' written result lists tell it.
    pub(super) fn order_col(
        &self,
        e: &Expr,
        head: &SelectStmt,
        tails: &[(CompoundOp, SelectStmt)],
        arena: &Arena,
    ) -> Option<usize> {
        if matches!(e, Expr::Literal(_)) {
            return None;
        }
        core::iter::once(head)
            .chain(tails.iter().map(|(_, c)| c))
            .find_map(|c| {
                let cols = self.columns(c, arena, 0)?;
                let name = match e {
                    Expr::Column {
                        table: None, name, ..
                    } => Some(handle_bytes(arena, *name)),
                    _ => None,
                };
                let named = |f: &dyn Fn(&Col<'_>) -> bool| cols.iter().position(f);
                // The qualifier a bare result column answers to: the
                // lone source's, or the term's own where its name is
                // that source's alone.
                let of = |f: &FromSource| handle_bytes(arena, f.alias.unwrap_or(f.table));
                let sole = match (c.from.as_slice(), e) {
                    ([f], _) => Some(of(f)),
                    (
                        _,
                        Expr::Column {
                            table: Some(t),
                            name,
                            ..
                        },
                    ) => {
                        let mut all = AVec::new();
                        self.star(c, None, arena, 0, &mut all)?;
                        let n = handle_bytes(arena, *name);
                        let mut with = all.iter().filter(|c| eq_ci(c.name.as_slice(), n));
                        let one = with.next().filter(|_| with.next().is_none());
                        one.and_then(|c| c.of)
                            .filter(|o| eq_ci(o, handle_bytes(arena, *t)))
                    }
                    _ => None,
                };
                // (A bare name is one source's: two make it ambiguous.)
                if let Some(n) = name
                    && c.from.len() > 1
                    && !cols.iter().any(|c| c.alias && eq_ci(c.name.as_slice(), n))
                {
                    let mut all = AVec::new();
                    self.star(c, None, arena, 0, &mut all)?;
                    if all.iter().filter(|c| eq_ci(c.name.as_slice(), n)).count() != 1 {
                        return None;
                    }
                }
                name.and_then(|n| named(&|c| c.alias && eq_ci(c.name.as_slice(), n)))
                    .or_else(|| {
                        named(&|c| match (c.expr, name) {
                            (Some(x), _) => same(arena, x, e, sole, name.is_some()),
                            (None, Some(n)) => eq_ci(c.name.as_slice(), n),
                            (None, None) => match e {
                                Expr::Column {
                                    table: Some(t),
                                    name,
                                    ..
                                } => {
                                    eq_ci(c.name.as_slice(), handle_bytes(arena, *name))
                                        && c.of.is_some_and(|o| eq_ci(o, handle_bytes(arena, *t)))
                                }
                                _ => false,
                            },
                        })
                    })
            })
    }

    /// Core `c`'s result columns as written, `*` expanded; None where
    /// that takes the planner (a USING or parenthesised join, a
    /// table-valued function).
    fn columns<'x>(
        &'x self,
        c: &'x SelectStmt,
        arena: &'x Arena,
        depth: usize,
    ) -> Option<AVec<Col<'x>>> {
        if !c.values.is_empty() || depth > 8 {
            return None;
        }
        let mut out = AVec::new();
        for it in c.items.iter() {
            let only = match it {
                SelectItem::Expr(e, alias, text) => {
                    out.push(Col {
                        name: item_name(arena, e, alias, text),
                        alias: alias.is_some(),
                        expr: Some(e),
                        of: None,
                    });
                    continue;
                }
                SelectItem::Star(_) => None,
                SelectItem::TableStar(t) => Some(handle_bytes(arena, *t)),
                #[cfg(feature = "nested_from")]
                SelectItem::Nested => return None,
            };
            self.star(c, only, arena, depth, &mut out)?;
        }
        Some(out)
    }

    /// The columns of `*` in core `c`, or of `only.*`.
    fn star<'x>(
        &'x self,
        c: &'x SelectStmt,
        only: Option<&[u8]>,
        arena: &'x Arena,
        depth: usize,
        out: &mut AVec<Col<'x>>,
    ) -> Option<()> {
        for f in c.from.iter() {
            if f.natural || !f.using.is_empty() || f.args.is_some() {
                return None;
            }
            let of = handle_bytes(arena, f.alias.unwrap_or(f.table));
            if only.is_some_and(|t| !eq_ci(t, of)) {
                continue;
            }
            let mut push = |name: AVec<u8>| {
                out.push(Col {
                    name,
                    alias: false,
                    expr: None,
                    of: Some(of),
                });
            };
            match (f.cte.as_deref(), f.derived.as_deref()) {
                (Some(u), _) if !u.columns.is_empty() => {
                    for n in u.columns.iter() {
                        push(copy_vec(handle_bytes(arena, *n)));
                    }
                }
                (_, Some(d)) => {
                    for x in self.columns(d, arena, depth + 1)? {
                        push(x.name);
                    }
                }
                _ => {
                    let n = handle_bytes(arena, f.table);
                    let ca = &self.catalog_arena;
                    if f.in_temp
                        || self
                            .temp
                            .as_deref()
                            .is_some_and(|t| t.catalog.find(&t.catalog_arena, n).is_some())
                    {
                        return None;
                    }
                    #[cfg(feature = "attach")]
                    if f.schema.is_some() {
                        return None;
                    }
                    #[cfg(feature = "vtab")]
                    if self.catalog.find_vtab(ca, n).is_some() {
                        return None;
                    }
                    let t = self.catalog.find(ca, n)?;
                    for x in t.columns.iter() {
                        push(copy_vec(handle_bytes(ca, x.name)));
                    }
                }
            }
        }
        Some(())
    }

    /// The column names of UNION ALL subquery `f`, when its arms' result
    /// columns agree in affinity (17h), and per arm after the first the
    /// collation each column takes from the first arm's, where its own
    /// is another (None for an arm written `*`: its columns would have
    /// to be spelled out).
    #[allow(clippy::type_complexity)]
    fn uniform(
        &self,
        f: &FromSource,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Option<(AVec<crate::arena::ABytes>, AVec<AVec<Option<Coll>>>)> {
        let (desc, sp) = self.body_shape(f, arena, enclosing)?;
        let p = sp.derived.as_deref()?;
        let coll = |p: &crate::query::SubPlan, c: usize| {
            p.items
                .as_slice()
                .get(c)
                .map(|e| crate::query::expr_coll(e).unwrap_or_default())
        };
        let mut colls = AVec::new();
        for ((_, t), (_, w)) in p.compound.iter().zip(f.derived.as_deref()?.compound.iter()) {
            let mut own = AVec::new();
            for (c, a) in p.result_affs.iter().enumerate() {
                if t.result_affs.as_slice().get(c) != Some(a) {
                    return None;
                }
                own.push(coll(p, c).filter(|k| coll(t, c) != Some(*k)));
            }
            if own.iter().any(Option::is_some)
                && !w.items.iter().all(|it| matches!(it, SelectItem::Expr(..)))
            {
                return None;
            }
            colls.push(own);
        }
        let mut names = AVec::new();
        for (n, _) in desc.columns.iter() {
            names.push(arena.alloc_copy_handle(n.as_slice()).ok()?);
        }
        Some((names, colls))
    }

    /// The plan of FROM subquery `f` as written, to look at: what the
    /// planner carries from core to core is put back.
    fn body_shape(
        &self,
        f: &FromSource,
        arena: &Arena,
        enclosing: &[crate::query::ScopeGroup],
    ) -> Option<(crate::query::SourceDesc, SourcePlan)> {
        let d = f.derived.as_deref()?;
        let (loops, out, merge) = (
            self.qloop.get(),
            self.plan_out.get(),
            self.merge_core.take(),
        );
        self.qloop.set(QLoop {
            probe: true,
            ..loops
        });
        let mut descs = AVec::new();
        let mut plans = AVec::new();
        let r = self.plan_derived_source(f, d, arena, enclosing, &mut descs, &mut plans);
        self.qloop.set(loops);
        self.plan_out.set(out);
        self.merge_core.set(merge);
        r.ok()?;
        descs.pop().zip(plans.pop())
    }
}

/// A select's ORDER BY.
type OrderBy = AVec<(Expr, crate::sql::SortOrder)>;

/// One result column as written.
struct Col<'x> {
    name: AVec<u8>,
    /// Named by `AS`.
    alias: bool,
    /// Its expression; None for a column of `*`.
    expr: Option<&'x Expr>,
    /// The source a column of `*` comes from.
    of: Option<&'x [u8]>,
}

/// Whether two expressions are written alike: columns, numbers,
/// operators, calls and casts. A bare column matches one qualified by
/// `sole`; with `bare`, any (`b` is known to be one source's).
fn same(arena: &Arena, a: &Expr, b: &Expr, sole: Option<&[u8]>, bare: bool) -> bool {
    let eq = |x: crate::arena::ABytes, y| eq_ci(handle_bytes(arena, x), handle_bytes(arena, y));
    match (a, b) {
        (
            Expr::Column {
                table: t, name: n, ..
            },
            Expr::Column {
                table: u, name: m, ..
            },
        ) => {
            eq(*n, *m)
                && match (t, u) {
                    (Some(t), Some(u)) => eq(*t, *u),
                    (None, None) => true,
                    (Some(_), None) if bare => true,
                    (Some(q), None) | (None, Some(q)) => {
                        sole.is_some_and(|s| eq_ci(s, handle_bytes(arena, *q)))
                    }
                }
        }
        (Expr::Literal(Literal::Integer(x)), Expr::Literal(Literal::Integer(y))) => x == y,
        (Expr::Binary(o, a, b), Expr::Binary(p, c, d)) => {
            o == p && same(arena, a, c, sole, bare) && same(arena, b, d, sole, bare)
        }
        (Expr::Neg(a), Expr::Neg(b)) | (Expr::Pos(a), Expr::Pos(b)) => {
            same(arena, a, b, sole, bare)
        }
        (Expr::Cast(a, t), Expr::Cast(b, u)) => eq(*t, *u) && same(arena, a, b, sole, bare),
        (
            Expr::Func {
                name: n,
                distinct: false,
                star: false,
                args: x,
                clause: None,
            },
            Expr::Func {
                name: m,
                distinct: false,
                star: false,
                args: y,
                clause: None,
            },
        ) => {
            eq(*n, *m)
                && x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(a, b)| same(arena, a, b, sole, bare))
        }
        _ => false,
    }
}

/// A single core.
fn one(c: SelectStmt) -> Cores {
    let mut cores = AVec::new();
    cores.push(c);
    Cores {
        cores,
        nest: AVec::new(),
    }
}
