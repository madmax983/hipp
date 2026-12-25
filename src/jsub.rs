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
//! - **A VIRTUAL generated column**, which the pin computes where it is
//!   read ([`place`]): the column is wrapped in `Op::Gen` with its
//!   expression, once the access paths are chosen, as a value read from
//!   an index has none.
//!
//! [`drop_subtypes`] takes it away again from what a GROUP BY's sorter
//! or a window's table stored.

use crate::arena::AVec;
use crate::json::{JsonFn, Op};
use crate::query::{
    AggKind, RExpr, RefRange, ScalarFn, SubPlan, SubSource, item_result_affinity, walk_aggs_mut,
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
        return !f.blob && matches!(f.op, Op::EachValue | Op::Unmark | Op::Subtyped | Op::Gen)
            || makes(*f);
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
        RExpr::Scalar(ScalarFn::Json(f), _) if f.op.is_each_column() || f.op == Op::Gen => false,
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

/// Call `f` on every expression of `p`'s result column `at`, its
/// compound arm and whether it is a VALUES of several rows.
fn each_cell(p: &mut SubPlan, at: usize, f: &mut dyn FnMut(&mut RExpr, usize, bool)) {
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
}

/// The VIRTUAL generated columns of a table that may have the subtype,
/// by slot, with their expressions: the table's first slot and rowid
/// source are `at`; those `skip` accepts are left out (an index has
/// them).
pub(crate) fn gen_cols(
    g: &crate::rules::GenCols,
    at: (usize, usize),
    skip: &dyn Fn(usize) -> bool,
    out: &mut GenSlots,
) {
    let mut own: GenSlots = AVec::new();
    for (ci, e) in g.order.iter() {
        if !g.virt.as_slice().get(*ci).copied().unwrap_or(false) {
            continue;
        }
        let mut t = e.clone();
        place(&mut t, &own);
        place_in(&mut t, &own, false);
        if may(&mut t) {
            own.push((*ci, t));
        }
    }
    for (ci, mut t) in own {
        if !skip(ci) {
            crate::query::shift_expr(&mut t, (0, 0), at);
            out.push((at.0 + ci, t));
        }
    }
}

/// `gen_cols`' result.
pub(crate) type GenSlots = AVec<(usize, RExpr)>;

/// Give the columns `cols` of `e`, an argument of a function that reads
/// subtypes, theirs, wherever `e` passes the value on. Whether there
/// was one.
pub(crate) fn place(e: &mut RExpr, cols: &GenSlots) -> bool {
    if cols.is_empty() {
        return false;
    }
    let mut hit = false;
    match e {
        RExpr::Column(s, ..) => {
            if let Some((_, t)) = cols.iter().find(|(c, _)| c == s) {
                *e = wrap(Op::Gen, false, take(e));
                if let RExpr::Scalar(_, a) = e {
                    a.push(t.clone());
                }
                hit = true;
            }
        }
        RExpr::Agg {
            kind: AggKind::Min | AggKind::Max,
            args,
            ..
        } => {
            hit = args
                .as_mut_slice()
                .first_mut()
                .is_some_and(|x| place(x, cols));
        }
        RExpr::SubScalar(p) => {
            let at = p.scalar_col;
            each_cell(p, at, &mut |x, _, _| hit |= place(x, cols));
        }
        // (Marked already.)
        RExpr::Scalar(ScalarFn::Json(f), a) => {
            if !f.blob
                && matches!(f.op, Op::Mark | Op::Unmark)
                && let Some(x) = a.as_mut_slice().first_mut()
            {
                match x {
                    RExpr::Agg { args, .. } => {
                        if let Some(x) = args.as_mut_slice().first_mut() {
                            place(x, cols);
                        }
                    }
                    RExpr::SubScalar(p) => {
                        let at = p.scalar_col;
                        each_cell(p, at, &mut |x, _, _| {
                            place(x, cols);
                        });
                    }
                    x => {
                        place(x, cols);
                    }
                }
            }
            return false;
        }
        _ => passed(e, &mut |x| hit |= place(x, cols)),
    }
    if hit && matches!(e, RExpr::Agg { .. } | RExpr::SubScalar(_)) {
        carry(e);
    }
    hit
}

/// `place` in every argument in `e` whose subtype is read; with `aggs`
/// only in the aggregates of `e`'s own query (what else a window query
/// reads was stored).
pub(crate) fn place_in(e: &mut RExpr, cols: &GenSlots, aggs: bool) {
    if cols.is_empty() {
        return;
    }
    let _ = walk_aggs_mut(e, 0, &mut |x, d| {
        if !aggs {
            return Ok(place_args(x, cols));
        }
        if let (0, RExpr::Agg { args, .. }) = (d, x) {
            for a in args.as_mut_slice() {
                place_in(a, cols, false);
            }
            return Ok(true);
        }
        Ok(false)
    });
}

/// Replace what in `e` equals one of the GROUP BY terms `was`, as they
/// were before `place_in`, by what it became (`now`): a sorted query
/// reads it from there.
pub(crate) fn place_keys(e: &mut RExpr, was: &[RExpr], now: &[RExpr]) {
    let _ = walk_aggs_mut(e, 0, &mut |x, d| {
        if d == 0
            && let Some((_, n)) = was
                .iter()
                .zip(now)
                .find(|(w, _)| crate::query::same_expr(w, x))
        {
            *x = n.clone();
            return Ok(true);
        }
        Ok(d == 0 && matches!(x, RExpr::Agg { .. }))
    });
}

/// `place_in` for what FROM source `s` evaluates: its ON clause, its
/// access path's probes and a table-valued function's arguments.
pub(crate) fn place_source(s: &mut SubSource, cols: &GenSlots) {
    let f = &mut |x: &mut RExpr, _: u8| Ok(place_args(x, cols));
    if let Some(on) = &mut s.on {
        let _ = walk_aggs_mut(on, 0, f);
    }
    #[cfg(feature = "expr_index")]
    if let Some(a) = &mut s.access {
        let _ = crate::query::walk_access_aggs_mut(a, 0, f);
    }
    if s.tvf != 0
        && let Some(p) = &mut s.derived
    {
        let _ = crate::query::walk_plan_aggs_mut(p, 0, f);
    }
}

/// `place` in the arguments of node `x`, when it reads their subtype.
/// Whether what is under `x` is done.
fn place_args(x: &mut RExpr, cols: &GenSlots) -> bool {
    let a = match x {
        RExpr::Scalar(ScalarFn::Json(f), _) if f.op == Op::Gen => return true,
        RExpr::Scalar(ScalarFn::Json(f), a)
            if f.op.reads_subtype() || matches!(f.op, Op::Frag | Op::ObjFrag) =>
        {
            a
        }
        #[cfg(feature = "functions")]
        RExpr::Scalar(ScalarFn::User(_), a) => a,
        _ => return false,
    };
    for a in a.as_mut_slice() {
        place(a, cols);
    }
    false
}

/// Give a core's own generated columns (`SubPlan::gen_slots`) their
/// subtype in its result column `at`.
fn place_own(p: &mut SubPlan, at: usize, bare: bool) {
    let own = |c: &mut SubPlan| {
        let cols = core::mem::take(&mut c.gen_slots);
        if let Some(e) = c.items.as_mut_slice().get_mut(at)
            && (!bare || matches!(e, RExpr::Column(..)))
        {
            place(e, &cols);
        }
        c.gen_slots = cols;
    };
    own(p);
    for (_, c) in p.compound.as_mut_slice() {
        own(c);
    }
}

/// Prepare `e`, the value a write gives a column, to be read back by
/// `unmark`, when it may have the subtype (`cols`: the table's
/// generated columns). Whether it was.
pub(crate) fn mark_value(e: &mut RExpr, cols: &GenSlots) -> bool {
    place(e, cols);
    carry(e);
    let m = may(e);
    if m {
        mark(e, 0, false);
    }
    m
}

/// Turn the value of a `mark_value` expression into the plain one.
/// Whether it has the subtype.
pub(crate) fn unmark(v: &mut OwnedValue) -> bool {
    match v {
        OwnedValue::Text(t) => t.pop().is_some_and(|b| b & 1 == 0),
        _ => false,
    }
}

/// Whether `mark_value` marked `e`.
pub(crate) fn is_marked(e: &RExpr) -> bool {
    matches!(e, RExpr::Scalar(ScalarFn::Json(f), _) if f.op == Op::Mark)
}

/// Mark the result column of scalar subquery `p`, when its value may
/// carry the subtype, and what then reads it.
///
/// The pin copies the first row's registers and clears the first one's
/// subtype if the last arm's first expression can return one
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
        || cells(last).is_some_and(|c| {
            c.as_slice().get(at).is_none()
                || at == 0 && c.as_slice().first().is_some_and(can_return)
        })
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
    place_own(p, at, false);
    each_cell(p, at, &mut |e, _, plain| {
        carry(e);
        any |= !plain && may(e);
    });
    if any {
        each_cell(p, at, &mut |e, k, plain| mark(e, k, plain));
    }
    any.then_some(Op::Unmark)
}

/// Whether `e` may pass on the value of a column (of a generated one's
/// subtype `place` learns only later).
#[cfg(feature = "planner")]
fn column(e: &mut RExpr) -> bool {
    let mut hit = matches!(e, RExpr::Column(..));
    passed(e, &mut |x| hit |= column(x));
    hit
}

/// Hide the subtype of what a flattened FROM subquery's expression
/// (`of`) will put in argument `e` of a function that reads subtypes
/// (`session::flatten`).
#[cfg(feature = "planner")]
pub(crate) fn hide(e: &mut RExpr, of: &dyn Fn(&RExpr) -> Option<RExpr>) {
    if let Some(mut x) = of(e) {
        if may(&mut x) || !matches!(x, RExpr::Column(..)) && column(&mut x) {
            *e = wrap(Op::Subtyped, true, take(e));
        }
    } else {
        passed(e, &mut |x| hide(x, of));
    }
}

/// Mark the columns of `p`, a FROM subquery the pin flattens
/// (`FromSource::merged`), that are a `json_each` value or a generated
/// column in any of its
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
                Op::EachValue | Op::Gen => true,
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
        place_own(p, j, true);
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
/// (`win`) its aggregates. `keys` are the GROUP BY terms: an `e` equal
/// to one was computed before the sort, and has lost only its own
/// subtype (the pin computes one inside another expression again).
pub(crate) fn drop_subtypes(
    e: &mut RExpr,
    band: RefRange,
    win: bool,
    sorted: bool,
    keys: &[RExpr],
) {
    if keys.iter().any(|k| crate::query::same_expr(k, e)) {
        if may(e) {
            *e = wrap(Op::Subtyped, true, take(e));
        }
        return;
    }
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
