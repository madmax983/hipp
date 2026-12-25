//! Where a JSON value's subtype survives (v0.17, leaf `json`).
//!
//! The pin keeps a subtype on a register, so it survives wherever a
//! value is copied from register to register and is lost wherever it
//! is stored: a table, a sorter, a co-routine. `query::eval_json_arg`
//! follows it through one expression; this module carries it through
//! the places hipp hands a plain value across:
//!
//! - **An aggregate or scalar subquery a JSON function reads**
//!   ([`carry`]). The value inside is wrapped in `Op::Mark`, which adds
//!   a byte saying whether it has the subtype, and the node outside in
//!   `Op::Unmark`, which takes it off again. The wrappers are placed
//!   only under a function that reads subtypes, so nothing else sees a
//!   marked value.
//! - **A column of a FROM subquery the pin flattens** that is a
//!   `json_each` value ([`mark_derived`]). Any other expression loses
//!   its subtype there (the pin's `OP_ClrSubtype` of a "soft"
//!   COLLATE), and so does every column of a subquery it does not
//!   flatten.
//!
//! [`drop_subtypes`] takes it away again from what a GROUP BY's sorter
//! or a window's table stored.

use crate::arena::AVec;
use crate::json::{JsonFn, Op};
use crate::query::{
    AggKind, RExpr, RefRange, ScalarFn, SubPlan, item_result_affinity, walk_aggs_mut,
};
use crate::record::{Affinity, OwnedValue};
use crate::sql::CompoundOp;

/// `op(e)`.
pub(crate) fn wrap(op: Op, blob: bool, e: RExpr) -> RExpr {
    let mut a = AVec::new();
    a.push(e);
    RExpr::Scalar(ScalarFn::Json(JsonFn { op, blob }), a)
}

fn take(e: &mut RExpr) -> RExpr {
    core::mem::replace(e, RExpr::Literal(OwnedValue::Null))
}

/// `e` as an `Op::Mark` value of compound arm `arm`.
fn mark(e: &mut RExpr, arm: usize, plain: bool) {
    let mut m = wrap(Op::Mark, plain, take(e));
    if let RExpr::Scalar(_, a) = &mut m {
        a.push(RExpr::Literal(OwnedValue::Integer(
            i64::try_from(arm).unwrap_or(0),
        )));
    }
    *e = m;
}

/// The operands whose value (and subtype) `e` may pass on unchanged,
/// as `query::eval_json_arg` does.
fn passed(e: &mut RExpr, f: &mut dyn FnMut(&mut RExpr)) {
    match e {
        RExpr::Pos(x) | RExpr::Collate(x, ..) | RExpr::Cast(x, Affinity::Text) => {
            f(x);
        }
        RExpr::Scalar(
            ScalarFn::Likely
            | ScalarFn::Coalesce
            | ScalarFn::Iif
            | ScalarFn::Nullif
            | ScalarFn::MinN
            | ScalarFn::MaxN,
            a,
        ) => a.as_mut_slice().iter_mut().for_each(f),
        RExpr::Case {
            whens, otherwise, ..
        } => {
            for (_, t) in whens.as_mut_slice() {
                f(t);
            }
            if let Some(o) = otherwise {
                f(o);
            }
        }
        _ => {}
    }
}

/// Whether `e`'s value may carry the subtype (once `carry` ran).
fn may(e: &mut RExpr) -> bool {
    // (An application's function gives its result any subtype.)
    #[cfg(feature = "functions")]
    if matches!(e, RExpr::Scalar(ScalarFn::User(_), _)) {
        return true;
    }
    if let RExpr::Scalar(ScalarFn::Json(f), _) = e {
        return !f.blob && matches!(f.op, Op::EachValue | Op::Unmark | Op::Subtyped) || makes(*f);
    }
    let mut hit = false;
    passed(e, &mut |x| hit |= may(x));
    hit
}

/// A function that returns subtypes (the pin's
/// `SQLITE_RESULT_SUBTYPE`).
fn makes(f: JsonFn) -> bool {
    f.always_json() || (f.op == Op::Extract && !f.blob)
}

/// The pin's `sqlite3ExprCanReturnSubtype`: whether a function that
/// returns subtypes is called in `e` outside anything but functions,
/// unary `+`, CASE, CAST and COLLATE.
fn can_return(e: &RExpr) -> bool {
    match e {
        RExpr::Pos(x) | RExpr::Collate(x, ..) | RExpr::Cast(x, _) => can_return(x),
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            base.as_deref().is_some_and(can_return)
                || whens.iter().any(|(w, t)| can_return(w) || can_return(t))
                || otherwise.as_deref().is_some_and(can_return)
        }
        RExpr::Agg {
            kind: AggKind::Json(_),
            ..
        } => true,
        RExpr::Scalar(ScalarFn::Json(f), _) if f.op.is_each_column() => false,
        // (`carry`'s wrappers: the aggregate or subquery inside.)
        RExpr::Scalar(ScalarFn::Json(f), a) => makes(*f) || a.iter().any(can_return),
        RExpr::Scalar(_, a) | RExpr::Agg { args: a, .. } => a.iter().any(can_return),
        _ => false,
    }
}

/// Make argument `e` of a function that reads subtypes carry the one
/// of an aggregate or scalar subquery it passes on.
pub(crate) fn carry(e: &mut RExpr) {
    match e {
        RExpr::Agg {
            kind: AggKind::Json(a),
            ..
        } if !a.blob => *e = wrap(Op::Subtyped, false, take(e)),
        RExpr::Agg {
            kind: AggKind::Min | AggKind::Max,
            args,
            ..
        } => {
            if let Some(x) = args.as_mut_slice().first_mut() {
                carry(x);
                if may(x) {
                    mark(x, 0, false);
                    *e = wrap(Op::Unmark, false, take(e));
                }
            }
        }
        RExpr::SubScalar(p) => {
            if let Some(op) = mark_scalar(p) {
                *e = wrap(op, false, take(e));
            }
        }
        _ => passed(e, &mut carry),
    }
}

/// The result expressions of core `c`: a one-row VALUES is a SELECT
/// without FROM, and a longer one a co-routine, whose rows keep no
/// subtype (`None`).
fn cells(c: &SubPlan) -> Option<&AVec<RExpr>> {
    match c.values.as_slice() {
        [] => Some(&c.items),
        [row] => Some(row),
        _ => None,
    }
}

/// Whether `e`'s value has the subtype whenever it is text.
fn always(e: &RExpr) -> bool {
    match e {
        RExpr::Scalar(ScalarFn::Json(f), _) => f.always_json(),
        RExpr::Agg {
            kind: AggKind::Json(a),
            ..
        } => !a.blob,
        RExpr::Agg {
            kind: AggKind::Min | AggKind::Max,
            args,
            ..
        } => args.as_slice().first().is_some_and(always),
        _ => false,
    }
}

/// Mark the result column of scalar subquery `p`, when its value may
/// carry the subtype, and what then reads it.
///
/// The pin copies the first row's register and clears its subtype if
/// the last arm's expression can return one
/// (`sqlite3CodeSubselect`); an ORDER BY's sorter keeps none. An
/// EXCEPT or INTERSECT returns its left operand's rows, which it sorts
/// when they come from a FROM clause; its values must compare as they
/// are, so only an always-JSON one is known.
fn mark_scalar(p: &mut SubPlan) -> Option<Op> {
    let at = p.scalar_col;
    let (n, table) = (p.compound.len(), !p.sources.is_empty());
    // (One row needs no sorting.)
    let one = n == 0 && (!table || (p.has_agg && p.group_by.is_empty()));
    let sorted = !p.comp_order.is_empty() || (!p.order_by.is_empty() && !one);
    let last = p.compound.as_slice().last().map_or(&*p, |(_, c)| c);
    if sorted
        || p.rec.is_some()
        || cells(last).is_some_and(|c| c.as_slice().get(at).is_none_or(can_return))
    {
        return None;
    }
    let ops = |o: &dyn Fn(CompoundOp) -> bool| p.compound.iter().any(|(op, _)| o(*op));
    if ops(&|o| matches!(o, CompoundOp::Except | CompoundOp::Intersect)) {
        let json = |c: &SubPlan| {
            (c.sources.is_empty() || (c.has_agg && c.group_by.is_empty()))
                && cells(c)
                    .and_then(|c| c.as_slice().get(at))
                    .is_some_and(always)
        };
        let arms = p.compound.as_slice();
        let left = arms.get(..n - 1)?;
        return (json(p) && left.iter().all(|(_, c)| json(c))).then_some(Op::Subtyped);
    }
    // (An OFFSET counts a UNION's distinct rows, which marks change.)
    if p.offset.is_some() && ops(&|o| o == CompoundOp::Union) {
        return None;
    }
    let mut any = false;
    let each = |p: &mut SubPlan, f: &mut dyn FnMut(&mut RExpr, usize, bool)| {
        let mut arm = |c: &mut SubPlan, k: usize| {
            let rows = c.values.as_mut_slice();
            let many = rows.len() > 1;
            if rows.is_empty()
                && let Some(e) = c.items.as_mut_slice().get_mut(at)
            {
                f(e, k, false);
            }
            for r in c.values.as_mut_slice() {
                if let Some(e) = r.as_mut_slice().get_mut(at) {
                    f(e, k, many);
                }
            }
        };
        arm(p, 0);
        for (k, (_, c)) in p.compound.as_mut_slice().iter_mut().enumerate() {
            arm(c, k + 1);
        }
    };
    each(p, &mut |e, _, plain| {
        carry(e);
        any |= !plain && may(e);
    });
    if any {
        each(p, &mut |e, k, plain| mark(e, k, plain));
    }
    any.then_some(Op::Unmark)
}

/// Hide the subtype of what a flattened FROM subquery's expression
/// (`of`) will put in argument `e` of a function that reads subtypes
/// (`session::flatten`).
#[cfg(feature = "planner")]
pub(crate) fn hide(e: &mut RExpr, of: &dyn Fn(&RExpr) -> Option<RExpr>) {
    if let Some(mut x) = of(e) {
        if may(&mut x) {
            *e = wrap(Op::Subtyped, true, take(e));
        }
    } else {
        passed(e, &mut |x| hide(x, of));
    }
}

/// Mark the columns of `p`, a FROM subquery the pin flattens
/// (`FromSource::merged`), that are a `json_each` value in any of its
/// UNION ALL arms, and return them (`SourceDesc::marked`).
pub(crate) fn mark_derived(p: &mut SubPlan) -> AVec<usize> {
    // (The collation a merged column carries is no COLLATE of its own.)
    fn bare(e: &RExpr) -> &RExpr {
        match e {
            RExpr::Collate(x, _, i) if i.get() => bare(x),
            e => e,
        }
    }
    fn column(e: &RExpr) -> bool {
        let RExpr::Scalar(ScalarFn::Json(f), a) = bare(e) else {
            return false;
        };
        let x = a.as_slice().first().map(bare);
        !f.blob
            && match f.op {
                Op::EachValue => true,
                // (One of a nested subquery, already flattened?)
                Op::Unmark => match x {
                    Some(RExpr::Scalar(ScalarFn::Json(m), y)) if m.op == Op::Mark => {
                        !m.blob && y.as_slice().first().is_some_and(column)
                    }
                    x => matches!(x, Some(RExpr::Column(..))),
                },
                _ => false,
            }
    }
    let mut out = AVec::new();
    // (One it still has to order is a co-routine or sorted by its
    // reader.)
    if !p.order_by.is_empty() || !p.comp_order.is_empty() {
        return out;
    }
    // (The pin does not flatten a compound whose arms' columns differ
    // in affinity.)
    let same = |c: &SubPlan| {
        p.items
            .iter()
            .map(item_result_affinity)
            .eq(c.items.iter().map(item_result_affinity))
    };
    if !p.compound.iter().all(|(_, c)| same(c)) {
        return out;
    }
    for j in 0..p.items.len() {
        let is = |c: &SubPlan| c.items.as_slice().get(j).is_some_and(column);
        if !is(p) && !p.compound.iter().any(|(_, c)| is(c)) {
            continue;
        }
        out.push(j);
        let arm = |c: &mut SubPlan| {
            if let Some(e) = c.items.as_mut_slice().get_mut(j) {
                let plain = !column(e);
                mark(e, 0, plain);
            }
        };
        arm(p);
        for (_, c) in p.compound.as_mut_slice() {
            arm(c);
        }
    }
    out
}

/// Take the subtype from what `e` reads of the core whose columns are
/// `band`, once its rows were stored: its `json_each` values and
/// flattened subqueries' columns (an aggregate's argument reads them
/// before a window's table: only when `sorted`), and with a window
/// (`win`) its aggregates.
pub(crate) fn drop_subtypes(e: &mut RExpr, band: RefRange, win: bool, sorted: bool) {
    let _ = walk_aggs_mut(e, 0, &mut |x, d| {
        if d == 0 && !sorted && matches!(x, RExpr::Agg { .. }) {
            return Ok(true);
        }
        let RExpr::Scalar(ScalarFn::Json(f), a) = x else {
            return Ok(false);
        };
        let stored = match a.as_slice().first() {
            Some(RExpr::Column(s, ..)) => (band.w.0..band.w.1).contains(s),
            Some(RExpr::Agg { lvl, .. }) => win && *lvl == d,
            _ => false,
        };
        if stored {
            match f.op {
                Op::EachValue => f.op = Op::EachPlain,
                Op::Unmark => f.blob = true,
                Op::Subtyped => {
                    if let Some(v) = a.as_mut_slice().first_mut() {
                        *x = take(v);
                        return Ok(!sorted);
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    });
}
