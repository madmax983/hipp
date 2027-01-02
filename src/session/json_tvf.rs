//! `json_each` / `json_tree` (and `jsonb_each` / `jsonb_tree`) as
//! FROM sources (v0.16, leaf feature `json`).
//!
//! A call plans as a source of the pin's ten columns (`key value
//! type atom id parent fullkey path`, then the hidden `json` and
//! `root`) with a rowid (the row number from 0). Its arguments
//! resolve against the whole FROM clause (`Connection::plan_tvf_args`,
//! from `plan_on`): one that reads only enclosing queries is
//! evaluated once per execution of the query, one that reads a
//! source to its left (`json_each(t.a)`, the common correlated form)
//! once per row of the sources before it, inside the join. The rows
//! themselves come from `json::tvf_rows`.

use super::*;
#[cfg(feature = "json_constraints")]
use crate::query::TVF_IN;
#[cfg(feature = "json")]
use crate::query::{SourceDesc, SubPlan};
use crate::query::{TVF_LATERAL, and_terms};

impl<S: Storage> Connection<S> {
    /// Plan FROM source `s`, a call of the JSON table-valued
    /// function `kind` (`json::tvf_kind`): its description and a
    /// placeholder plan (the arguments are resolved later, by
    /// `plan_tvf_args`). Returns its width.
    #[cfg(feature = "json")]
    pub(super) fn plan_json_tvf(
        &self,
        s: &crate::sql::FromSource,
        kind: u8,
        arena: &Arena,
        descs: &mut AVec<SourceDesc>,
        plans: &mut AVec<SourcePlan>,
    ) -> Result<usize, S::Error> {
        // (A bare `json_each` calls it with none: `plan_json_cons`.)
        let nargs = s.args.as_ref().map_or(0, |a| a.len());
        // The pin's "too many arguments on json_each() - max 2".
        if nargs > 2 {
            return Err(crate::error::says!(
                arena,
                WrongArgumentCount,
                "too many arguments on {}() - max 2",
                crate::error::Nm(handle_bytes(arena, s.table))
            ));
        }
        let mut cols = AVec::new();
        let mut names = AVec::new();
        for (i, n) in crate::json::TVF_COLUMNS.iter().enumerate() {
            // (`json` and `root` are declared `HIDDEN`: NUMERIC.)
            let aff = if i < 8 {
                crate::record::Affinity::Blob
            } else {
                crate::record::Affinity::Numeric
            };
            cols.push((copy_vec(n), aff));
            names.push(copy_vec(n));
        }
        let qual = copy_vec(handle_bytes(arena, s.alias.unwrap_or(s.table)));
        let mut desc = SourceDesc::new(qual, cols, None, true);
        desc.kind = s.kind;
        desc.json_tvf = kind;
        // An eponymous table of main's (v0.16 review fix: `main.j.value`
        // was "no such column").
        desc.db = 1;
        descs.push(desc);
        let w = crate::json::TVF_COLUMNS.len();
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
            tvf: kind,
            tvf_dead: AVec::new(),
            #[cfg(feature = "vtab")]
            vt: None,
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
        Ok(w)
    }

    /// Resolve the arguments of FROM source `i`, a JSON
    /// table-valued function, against the FROM clause's scope (the
    /// pin lets them read any source to the left); they read no
    /// source at or after it (hipp does not reorder the join to
    /// make that possible) and hold no aggregate.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_tvf_args(
        &self,
        s: &crate::sql::FromSource,
        i: usize,
        arena: &Arena,
        cur: &crate::query::ScopeGroup,
        enclosing: &[crate::query::ScopeGroup],
        plan: &mut SourcePlan,
        planner: crate::query::SubPlanner<'_, S::Error>,
    ) -> Result<(), S::Error> {
        use crate::query::{RefRange, expr_refs_range, resolve_plain};
        let n = cur.sources.len();
        let end = cur.offsets.as_slice().last().copied().unwrap_or(0)
            + cur.sources.as_slice().last().map_or(0, |s| s.columns.len());
        let first = cur.offsets.as_slice().first().copied().unwrap_or(end);
        let here = cur.offsets.as_slice().get(i).copied().unwrap_or(end);
        #[cfg(not(feature = "planner"))]
        let later = RefRange {
            w: (here, end),
            s: (cur.first_src + i, cur.first_src + n),
        };
        let left = RefRange {
            w: (first, here),
            s: (cur.first_src, cur.first_src + i),
        };
        let mut row = AVec::new();
        let mut lateral = false;
        // v0.17 (`planner`): an argument may read a source after
        // it, which the join planner then runs first (the pin's
        // reordering; `check_tvf_order` refuses what stays after).
        #[cfg(feature = "planner")]
        let (later, after) = (
            RefRange {
                w: (
                    here,
                    cur.offsets.as_slice().get(i + 1).copied().unwrap_or(end),
                ),
                s: (cur.first_src + i, cur.first_src + i + 1),
            },
            RefRange {
                w: (
                    cur.offsets.as_slice().get(i + 1).copied().unwrap_or(end),
                    end,
                ),
                s: (cur.first_src + i + 1, cur.first_src + n),
            },
        );
        for a in s.args.iter().flat_map(|a| a.iter()) {
            let r = resolve_plain::<S::Error>(a, arena, cur, enclosing, &mut *planner)?;
            if expr_refs_range(&r, &later) {
                return Err(Error::Unsupported);
            }
            lateral |= expr_refs_range(&r, &left);
            #[cfg(feature = "planner")]
            {
                lateral |= expr_refs_range(&r, &after);
            }
            row.push(r);
        }
        // On the right of a RIGHT / FULL join, the pin's loop for the
        // unmatched rows runs a JSON function without the arguments
        // that read its left: no JSON, no rows (v0.17).
        if lateral && s.kind.pads_left() {
            #[cfg(feature = "vtab")]
            if plan.vt.is_some() {
                return Err(Error::Unsupported);
            }
            plan.kind = no_unmatched(plan.kind);
        }
        if lateral {
            plan.tvf |= TVF_LATERAL;
        }
        if let Some(d) = plan.derived.as_deref_mut() {
            d.values.clear();
            d.values.push(row);
        }
        Ok(())
    }
}

/// Join `kind` once its right side has no unmatched rows to add.
fn no_unmatched(kind: crate::sql::JoinKind) -> crate::sql::JoinKind {
    use crate::sql::JoinKind;
    match kind {
        JoinKind::Full => JoinKind::Left,
        JoinKind::Right => JoinKind::Inner,
        k => k,
    }
}

/// The IN constraint WHERE / ON term `t` puts on a column `col_of`
/// knows (v0.17: shared with `plan_vtab_cons`): `x IN (...)`, `x IN
/// (SELECT ...)`, or `x = a OR x = b ...`, which the pin makes one. The
/// column and the operator over a NULL left operand, whose list
/// `Statement::in_values` reads.
#[cfg(any(feature = "json_constraints", feature = "vtab"))]
pub(super) fn in_constraint(
    t: &RExpr,
    col_of: &dyn Fn(&RExpr) -> Option<i32>,
) -> Option<(i32, RExpr)> {
    use crate::sql::BinOp;
    let null = || Box::new(RExpr::Literal(OwnedValue::Null));
    match t {
        RExpr::InList(x, l, false, f) => {
            Some((col_of(x)?, RExpr::InList(null(), l.clone(), false, *f)))
        }
        RExpr::InSub(x, p, false) => Some((col_of(x)?, RExpr::InSub(null(), p.clone(), false))),
        RExpr::Binary(BinOp::Or, ..) => {
            let mut items = AVec::new();
            let mut col = None;
            let mut stack: AVec<&RExpr> = AVec::new();
            stack.push(t);
            while let Some(e) = stack.pop() {
                match e {
                    RExpr::Binary(BinOp::Or, l, r) => {
                        stack.push(r);
                        stack.push(l);
                    }
                    RExpr::Binary(BinOp::Eq, l, r) => {
                        let (c, v) = match (col_of(l), col_of(r)) {
                            (Some(c), None) => (c, r),
                            (None, Some(c)) => (c, l),
                            _ => return None,
                        };
                        if col.is_some_and(|k| k != c) {
                            return None;
                        }
                        col = Some(c);
                        items.push((**v).clone());
                    }
                    _ => return None,
                }
            }
            Some((col?, RExpr::InList(null(), items.into(), false, false)))
        }
        _ => None,
    }
}

/// The arguments the call of JSON table-valued source `s` was given;
/// `None` for another source.
#[cfg(feature = "json")]
fn args_given(s: &SourcePlan) -> Option<usize> {
    #[cfg(feature = "vtab")]
    if s.vt.is_some() {
        return None;
    }
    let d = s.derived.as_deref().filter(|_| s.tvf != 0)?;
    Some(d.values.as_slice().first().map_or(0, AVec::len))
}

/// Without `json_constraints`: refuse a WHERE or ON clause that reads a
/// hidden column of a JSON table-valued source whose call left that
/// argument out, as the pin would take the argument from it.
#[cfg(all(feature = "json", not(feature = "json_constraints")))]
pub(super) fn plan_json_cons<E>(
    sources: &mut [SourcePlan],
    cur: &crate::query::ScopeGroup,
    _base: (usize, usize),
    filter: &mut Option<RExpr>,
) -> Result<(), E> {
    for (s, o) in sources.iter().zip(cur.offsets.iter()) {
        let Some(given) = args_given(s) else { continue };
        let v = crate::json::TVF_VISIBLE;
        let band = crate::query::RefRange {
            w: (o + v + given, o + v + 2),
            s: (0, 0),
        };
        let dollar =
            |e: &RExpr| matches!(e, RExpr::Literal(OwnedValue::Text(t)) if t.as_slice() == b"$");
        let reads = |e: &RExpr| {
            let mut t = AVec::new();
            and_terms(e, &mut t);
            t.iter().any(|t| {
                // (`root = '$'` is the root it has.)
                let same = given == 1
                    && matches!(t, RExpr::Binary(crate::sql::BinOp::Eq, a, b)
                        if dollar(a) || dollar(b));
                !same && crate::query::expr_refs_range(t, &band)
            })
        };
        if filter.as_ref().is_some_and(reads)
            || sources.iter().any(|s| s.on.as_ref().is_some_and(reads))
        {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

/// Give each JSON table-valued source the arguments its call left out
/// from `json = X`, `root = X` and IN constraints on its hidden
/// columns (v0.17; the pin's `jsonEachBestIndex`): the last such term
/// for each of the WHERE clause (an inner join's ON is part of it) or
/// of the source's own ON clause, which the call then stands for.
/// Without a `json` one it has no rows. An argument that reads a slot
/// or rowid from `base` on is not constant for the join.
#[cfg(feature = "json_constraints")]
pub(super) fn plan_json_cons<E>(
    sources: &mut [SourcePlan],
    cur: &crate::query::ScopeGroup,
    base: (usize, usize),
    filter: &mut Option<RExpr>,
) -> Result<(), E> {
    use crate::query::{RefRange, expr_refs_range};
    use crate::sql::BinOp;
    let any_outer = sources.iter().any(|s| s.kind.pads_left());
    for i in 0..sources.len() {
        let Some(sp) = sources.get(i) else { break };
        let Some(given) = args_given(sp).filter(|n| *n < 2) else {
            continue;
        };
        let (kind, ncols) = (sp.kind, sp.ncols);
        let here = cur.offsets.as_slice().get(i).copied().unwrap_or(0);
        let me = cur.first_src + i;
        let band = |w: (usize, usize), s: (usize, usize)| RefRange { w, s };
        let own = band((here, here + ncols), (me, me + 1));
        // (`json` is read through `EachJson`.)
        let col_of = |e: &RExpr| -> Option<i32> {
            let e = match e {
                RExpr::Scalar(crate::query::ScalarFn::Json(f), a) if f.op.is_each_column() => {
                    a.as_slice().first()?
                }
                e => e,
            };
            match e {
                RExpr::Column(s, ..) if *s == here + crate::json::TVF_VISIBLE => Some(0),
                RExpr::Column(s, ..) if *s == here + crate::json::TVF_VISIBLE + 1 => Some(1),
                _ => None,
            }
        };
        let find = |t: &RExpr| -> Option<(i32, RExpr, bool)> {
            let (c, v, many) = match t {
                RExpr::Binary(BinOp::Eq, l, r) => match (col_of(l), col_of(r)) {
                    (Some(c), None) => (c, (**r).clone(), false),
                    (None, Some(c)) => (c, (**l).clone(), false),
                    _ => return None,
                },
                _ => match in_constraint(t, &col_of)? {
                    // (A written one-item list is an `=`.)
                    (c, RExpr::InList(_, l, _, false)) if l.len() == 1 => {
                        (c, l.as_slice().first()?.clone(), false)
                    }
                    (c, v) => (c, v, true),
                },
            };
            (!expr_refs_range(&v, &own)).then_some((c, v, many))
        };
        // Clause 0 is the WHERE clause, `k + 1` source `k`'s ON.
        let whole = !kind.pads_right() && !any_outer;
        let mut got: [Option<(RExpr, bool, usize, usize)>; 2] = [None, None];
        for w in 0..=sources.len() {
            let clause = match w.checked_sub(1) {
                None => filter.as_ref().filter(|_| whole),
                Some(k) => sources
                    .get(k)
                    .filter(|s| k == i || (whole && !s.kind.pads_right()))
                    .and_then(|s| s.on.as_ref()),
            };
            let Some(f) = clause else { continue };
            let mut t = AVec::new();
            and_terms(f, &mut t);
            for (k, x) in t.iter().enumerate() {
                if let Some((c, v, many)) = find(x)
                    && c as usize >= given
                    && let Some(g) = got.get_mut(c as usize)
                {
                    *g = Some((v, many, w, k));
                }
            }
        }
        if given == 0 && got[0].is_none() {
            continue;
        }
        let left = band((base.0, here), (base.1, me));
        let after = band(
            (here + ncols, cur.end().0),
            (me + 1, cur.first_src + cur.sources.len()),
        );
        let mut row = AVec::new();
        let (mut lateral, mut on, mut bits) = (false, false, 0);
        for (c, g) in got.iter().enumerate() {
            let Some((v, many, w, _)) = g else { continue };
            let later = expr_refs_range(v, &after);
            // (Without the join planner a later source stays later.)
            if crate::query::has_agg(v) || (cfg!(not(feature = "planner")) && later) {
                return Err(Error::Unsupported);
            }
            lateral |= later || expr_refs_range(v, &left);
            on |= *w == i + 1;
            if *many {
                bits |= TVF_IN << c;
            }
            row.push(v.clone());
        }
        // (See `plan_tvf_args`: the unmatched rows' loop has no ON
        // terms. One that runs with the JSON alone is not planned.)
        if on && kind.pads_left() && given != 0 {
            return Err(Error::Unsupported);
        }
        if let Some(sp) = sources.get_mut(i) {
            if on && kind.pads_left() {
                sp.kind = no_unmatched(kind);
            }
            sp.tvf |= bits | if lateral { TVF_LATERAL } else { 0 };
            if let Some(args) = sp
                .derived
                .as_deref_mut()
                .and_then(|d| d.values.as_mut_slice().first_mut())
            {
                for v in row {
                    args.push(v);
                }
            }
        }
        // The terms the call stands for.
        for w in 0..=sources.len() {
            let used = |k: usize| got.iter().flatten().any(|g| g.2 == w && g.3 == k);
            if !got.iter().flatten().any(|g| g.2 == w) {
                continue;
            }
            let clause = match w.checked_sub(1) {
                None => &mut *filter,
                Some(k) => match sources.get_mut(k) {
                    Some(s) => &mut s.on,
                    None => continue,
                },
            };
            let Some(f) = clause.take() else { continue };
            let mut t = AVec::new();
            and_terms(&f, &mut t);
            for (k, x) in t.iter().enumerate() {
                if !used(k) {
                    *clause = Some(and_expr(clause.take(), (*x).clone()));
                }
            }
        }
    }
    Ok(())
}

/// A FROM subquery `p` that shows the hidden columns of a JSON
/// table-valued call without a JSON argument: the pin may push its
/// reader's `json = X` down into it, which hipp does not.
#[cfg(feature = "json")]
pub(super) fn wants_reader_cons(p: &crate::query::SubPlan) -> bool {
    let bare = p.sources.iter().any(|s| {
        s.tvf & 7 != 0
            && s.derived
                .as_deref()
                .and_then(|d| d.values.as_slice().first())
                .is_some_and(AVec::is_empty)
    });
    bare && p.items.iter().any(|e| {
        matches!(e, RExpr::Scalar(crate::query::ScalarFn::Json(f), _)
            if f.op == crate::json::Op::EachJson)
    })
}

/// A JSON table-valued source whose arguments read a source after it
/// (v0.17, `planner`): the join planner puts the sources they read
/// first where it may; where it may not (a CROSS JOIN keeps the call
/// before them) the pin offers xBestIndex no constraint for such an
/// argument, so the call runs without it — no JSON argument, no rows;
/// no root argument, the root `$` — and the argument's
/// `hidden column = value` term stays a WHERE term (review fix: it was
/// refused). `filter` takes those terms. A source the planner does not
/// order (`ordered` false: a RIGHT / FULL join, ...) is still refused.
#[cfg(all(feature = "planner", feature = "json"))]
pub(super) fn fix_tvf_order<E>(
    sources: &mut [SourcePlan],
    cur: &crate::query::ScopeGroup,
    filter: &mut Option<RExpr>,
    ordered: bool,
) -> Result<(), Error<E>>
where
    Error<E>: Sized,
{
    use crate::query::{RefRange, expr_refs_range};
    let n = sources.len();
    let end =
        cur.offsets.as_slice().last().copied().unwrap_or(0) + sources.last().map_or(0, |s| s.ncols);
    for (i, sp) in sources.iter_mut().enumerate() {
        #[cfg(feature = "vtab")]
        if sp.tvf & crate::query::TVF_VTAB != 0 || sp.vt.is_some() {
            continue;
        }
        if sp.tvf == 0 {
            continue;
        }
        let here = cur.offsets.as_slice().get(i).copied().unwrap_or(end);
        let later = RefRange {
            w: (here, end),
            s: (cur.first_src + i, cur.first_src + n),
        };
        let Some(args) = sp
            .derived
            .as_deref_mut()
            .and_then(|d| d.values.as_mut_slice().first_mut())
        else {
            continue;
        };
        let reads: AVec<bool> = args.iter().map(|a| expr_refs_range(a, &later)).collect();
        if !reads.iter().any(|r| *r) {
            continue;
        }
        if !ordered {
            return Err(Error::Unsupported);
        }
        // (`json` and `root` are the hidden columns 8 and 9.)
        let keep = if reads.as_slice().first().copied().unwrap_or(false) {
            0
        } else {
            1
        };
        let mut k = args.len();
        while k > keep {
            k -= 1;
            let Some(a) = args.pop() else { break };
            // An IN's values, which the call stood for.
            #[cfg(feature = "json_constraints")]
            let many = sp.tvf & (TVF_IN << k) != 0;
            #[cfg(not(feature = "json_constraints"))]
            let many = false;
            #[cfg(feature = "json_constraints")]
            {
                sp.tvf &= !(TVF_IN << k);
            }
            if many && keep > 0 {
                return Err(Error::Unsupported);
            }
            if many || (!reads.as_slice().get(k).copied().unwrap_or(false) && k > 0) {
                // (Dropped with the JSON argument: no rows to test.)
                continue;
            }
            let col = RExpr::Column(
                here + 8 + k,
                crate::record::Affinity::Blob,
                Some(crate::record::Coll::default()),
            );
            let term = RExpr::Binary(crate::sql::BinOp::Eq, Box::new(col), Box::new(a));
            *filter = Some(match filter.take() {
                None => term,
                Some(f) => and_expr(Some(f), term),
            });
        }
    }
    Ok(())
}

/// Fill each lateral JSON table-valued source's `tvf_dead`
/// (v0.16, `json`): the slots of the core's sources before it
/// (`offsets`, the first slot of each source) that its arguments
/// read and nothing else does — no result item, WHERE, GROUP BY,
/// HAVING or ORDER BY term (`rest`), no ON clause, no other
/// source's plan, no index probe. The join clears them once the
/// call has run: without that each of a document's rows carried
/// the whole document along with the row of the table it came
/// from (O(rows × size) memory for `FROM t, json_each(t.j)`).
pub(super) fn plan_tvf_dead(sources: &mut [SourcePlan], offsets: &[usize], rest: &[&RExpr]) {
    use crate::query::{RefRange, expr_refs_range, plan_refs_range};
    let first = offsets.first().copied().unwrap_or(0);
    for k in 0..sources.len() {
        let Some(sp) = sources.get(k) else {
            continue;
        };
        if sp.tvf & TVF_LATERAL == 0 {
            continue;
        }
        let here = offsets.get(k).copied().unwrap_or(first);
        let mut dead = AVec::new();
        for slot in first..here {
            let r = RefRange {
                w: (slot, slot + 1),
                s: (0, 0),
            };
            let args = sp
                .derived
                .as_deref()
                .and_then(|d| d.values.as_slice().first());
            if !args.is_some_and(|a| a.iter().any(|e| expr_refs_range(e, &r))) {
                continue;
            }
            let elsewhere = rest.iter().any(|e| expr_refs_range(e, &r))
                || sources.iter().enumerate().any(|(j, s)| {
                    #[cfg(feature = "expr_index")]
                    if s.access.as_deref().is_some_and(|a| a.lateral) {
                        return true;
                    }
                    s.on.as_ref().is_some_and(|e| expr_refs_range(e, &r))
                        || (j != k && s.derived.as_deref().is_some_and(|d| plan_refs_range(d, &r)))
                });
            if !elsewhere {
                dead.push(here - slot);
            }
        }
        if let Some(sp) = sources.get_mut(k) {
            sp.tvf_dead = dead;
        }
    }
}

impl<S: Storage> Statement<'_, S> {
    /// The rows of the lateral JSON table-valued source `idx` for
    /// the combination `acc` of the sources before it. The pin
    /// tests the WHERE terms (and this join's ON terms) that read
    /// only those sources before it runs the function, so a row
    /// they reject never reaches it (`FROM t, json_each(t.j) WHERE
    /// json_valid(t.j)` skips t's malformed rows): None when one
    /// fails (the combination yields nothing).
    pub(super) async fn lateral_rows(
        &mut self,
        sources: &[SourcePlan],
        idx: usize,
        filter: Option<&RExpr>,
        acc: &RowData,
    ) -> Result<Option<AVec<(AVec<OwnedValue>, Option<i64>)>>, S::Error> {
        let Some(sp) = sources.get(idx) else {
            return Ok(Some(AVec::new()));
        };
        if !self.lateral_ok(sources, idx, filter, acc).await? {
            return Ok(None);
        }
        let mut padded = acc.clone();
        pad_sources(&mut padded, sources.get(idx..).unwrap_or(&[]));
        self.json_tvf_rows(sp, &padded, None).await.map(Some)
    }

    /// Whether the WHERE terms (and this join's ON terms) that read
    /// only the sources before lateral source `idx` hold for their
    /// combination `acc` (`lateral_rows`; v0.17: the streamed join
    /// opens the source's cursor only then).
    pub(super) async fn lateral_ok(
        &mut self,
        sources: &[SourcePlan],
        idx: usize,
        filter: Option<&RExpr>,
        acc: &RowData,
    ) -> Result<bool, S::Error> {
        use crate::query::{RefRange, expr_refs_range};
        let Some(sp) = sources.get(idx) else {
            return Ok(true);
        };
        let rest = sources.get(idx..).unwrap_or(&[]);
        let w = acc.vals.len();
        let n = acc.rowids.len();
        let later = RefRange {
            w: (w, w + rest.iter().map(|s| s.ncols).sum::<usize>()),
            s: (n, n + rest.len()),
        };
        let mut padded = acc.clone();
        pad_sources(&mut padded, rest);
        let mut terms = AVec::new();
        if let Some(f) = filter {
            and_terms(f, &mut terms);
        }
        for t in terms.iter() {
            if !expr_refs_range(t, &later) && !self.cond_row_sub(t, &padded).await? {
                return Ok(false);
            }
        }
        // An inner join's ON is a WHERE term on the pin; a LEFT
        // JOIN's runs the function and tests its ON per row.
        let mut on = AVec::new();
        if let Some(o) = &sp.on
            && !sp.kind.pads_right()
        {
            and_terms(o, &mut on);
        }
        for t in on.iter() {
            if !expr_refs_range(t, &later) && !self.cond_row_sub(t, &padded).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The rows of JSON table-valued source `sp` for the row `row`
    /// (the enclosing queries' values, then the sources before it,
    /// the rest NULL-padded): its arguments evaluated, then
    /// `json::tvf_rows` (at most `need` rows: a reader that stops
    /// early, as a scalar subquery's first row).
    pub(super) async fn json_tvf_rows(
        &mut self,
        sp: &SourcePlan,
        row: &RowData,
        need: Option<usize>,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // A virtual table's rows (v0.16, `vtab`).
        #[cfg(feature = "vtab")]
        if let Some(vt) = sp.vt.as_deref() {
            return self.vtab_rows(sp, vt, row, need).await;
        }
        let mut args = AVec::new();
        if let Some(d) = sp.derived.as_deref()
            && let Some(r) = d.values.as_slice().first()
        {
            #[cfg(feature = "json_constraints")]
            if sp.tvf & (TVF_IN * 3) != 0 {
                return Box::pin(self.json_tvf_in(sp, r.as_slice(), row, need)).await;
            }
            for a in r.iter() {
                args.push(self.eval_row_sub(a, row).await?);
            }
        }
        #[cfg(not(feature = "json"))]
        {
            let _ = need;
            Ok(AVec::new())
        }
        #[cfg(feature = "json")]
        self.json_call_rows(sp, args, need)
    }

    /// The rows of JSON table-valued source `sp` called with `args`.
    #[cfg(feature = "json")]
    #[cfg_attr(not(feature = "utf16"), allow(unused_mut))]
    #[allow(clippy::type_complexity)]
    fn json_call_rows(
        &self,
        sp: &SourcePlan,
        mut args: AVec<OwnedValue>,
        need: Option<usize>,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // A UTF-16 database's document or path BLOB decodes from
        // UTF-16 (v0.16, `utf16`).
        #[cfg(feature = "utf16")]
        for (i, v) in args.as_mut_slice().iter_mut().enumerate() {
            crate::query::json_arg16(v, |i| i < 2, i, self.conn.pager.text_enc());
        }
        crate::json::tvf_rows(sp.tvf & 7, args.as_slice(), need, &self.conn.env.json_docs).map_err(
            |kind| {
                #[cfg(feature = "error_text")]
                if let Some(p) = args.as_slice().get(1) {
                    crate::query::note_json_path(&self.conn.env.notes, p, kind);
                }
                Error::Schema { kind }
            },
        )
    }

    /// `json_tvf_rows` where an argument is an IN constraint's values
    /// (v0.17; `TVF_IN`): one call for each, the root's varying first.
    #[cfg(feature = "json_constraints")]
    async fn json_tvf_in(
        &mut self,
        sp: &SourcePlan,
        exprs: &[RExpr],
        row: &RowData,
        need: Option<usize>,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        let mut calls: AVec<AVec<OwnedValue>> = AVec::new();
        calls.push(AVec::new());
        for (k, e) in exprs.iter().enumerate() {
            let vals = if sp.tvf & (TVF_IN << k) != 0 {
                self.in_values(e, row).await?
            } else {
                let mut one = AVec::new();
                one.push(self.eval_row_sub(e, row).await?);
                one
            };
            let mut next = AVec::new();
            for c in calls.iter() {
                for v in vals.iter() {
                    let mut c = c.clone();
                    c.push(v.clone());
                    next.push(c);
                }
            }
            calls = next;
        }
        let mut out = AVec::new();
        for c in calls {
            for r in self.json_call_rows(sp, c, need)? {
                out.push(r);
            }
            if need.is_some_and(|n| out.len() >= n) {
                break;
            }
        }
        Ok(out)
    }

    /// The values of `e`, an IN constraint from `in_constraint`: its
    /// distinct non-NULL ones, sorted (the pin's ephemeral IN index).
    #[cfg(any(feature = "json_constraints", feature = "vtab"))]
    pub(super) async fn in_values(
        &mut self,
        e: &RExpr,
        row: &RowData,
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let vals = self.compute_sub_values(e, row).await?;
        let e2 = crate::query::substitute(e, vals.as_slice(), &mut 0);
        let RExpr::InList(_, items, _, sub) = &e2 else {
            return Err(Error::Unsupported);
        };
        // (A written one-item list is the pin's `=`: a NULL is
        // passed.)
        let one = items.len() == 1 && !sub;
        let mut vs: AVec<OwnedValue> = AVec::new();
        for it in items.iter() {
            // (The argument columns' type `HIDDEN` is NUMERIC
            // affinity, which the pin's IN index applies.)
            let v = crate::record::apply_affinity(
                crate::query::eval::<S::Error>(it, &Ctx::of(row).with(&self.conn.env))?,
                crate::record::Affinity::Numeric,
            );
            let cmp = |a: &OwnedValue| crate::record::compare_values(&a.as_value(), &v.as_value());
            if (one || v != OwnedValue::Null)
                && let Err(at) = vs.as_slice().binary_search_by(cmp)
            {
                vs.insert_at(at, v);
            }
        }
        Ok(vs)
    }
}
