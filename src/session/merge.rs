//! The pin's compound merge, pulled lazily (v0.17, #58, `sql`).
//!
//! Under an ORDER BY, or an operator other than UNION ALL, the pin
//! codes a compound SELECT as a merge (select.c `multiSelectByMerge`):
//! each side is a co-routine that yields its rows in the merge key's
//! order, and the output subroutine stops the whole statement at the
//! LIMIT (`OP_DecrJumpZero`). A side is pulled only when the merge
//! needs its next row, so a row the merge never reaches is never
//! computed: `SELECT b, X FROM t UNION SELECT 9, 9 ORDER BY 1 LIMIT 1`
//! over an index on `b` answers there even when `X` fails on a later
//! row. This module replays that merge row by row:
//!
//! - **The tree.** The rightmost operator `p` merges its left
//!   compound (`pPrior`, itself a merge) with its last core. A chain
//!   of more than three cores joined by one UNION or UNION ALL
//!   operator is split in the middle instead (`SQLITE_BalancedMerge`).
//!   Each merge node keeps its own key: the ORDER BY's terms with the
//!   collations of the whole chain, then, for an operator other than
//!   UNION ALL, every other result column (collations of that node's
//!   own cores), and its own duplicate key (`pKeyDup`).
//! - **The steps.** Init pulls A, then B; then compare, and per
//!   operator output A or B and pull the side it used (the table in
//!   `multiSelectByMerge`'s comment), with EofA / EofB draining the
//!   other side. The output subroutine drops a row equal to the last
//!   one it saw (not under UNION ALL), then the root skips the OFFSET
//!   and stops once the LIMIT's rows went out; a node under a UNION
//!   ALL (or a UNION with `LIMIT 1`, `unionWithLimitOne`) passes
//!   OFFSET + LIMIT down as its sides' LIMIT.
//! - **The cores** (`Leaf`) are the ordinary core executor, run with
//!   the merge key as their ORDER BY and bounded at the rows pulled
//!   so far (`pre_skip`): a loop that delivers the key stops at that
//!   row, one that delivers a prefix of it stops after the next
//!   prefix group's first row (`TopN::part`), and a sorter (every row)
//!   or a top-N sorter under a LIMIT computes the whole core once. A
//!   core needing more rows runs again with a doubled bound; if that
//!   fails, it runs at the exact row the merge needs, so only an error
//!   the pin also meets is returned.
//! - **Rows before an error.** The top-level statement returns the
//!   rows the merge produced before the failing pull, then the error
//!   (`Statement::query_err`), as the pin's shell prints them.

use super::*;
use crate::sql::CompoundOp::{Except, Intersect, Union, UnionAll};

/// One output row.
type Row = AVec<OwnedValue>;

/// `Statement::merge_pull`'s future: a child's next row.
pub(super) type Pull<'a, E> =
    core::pin::Pin<Box<dyn core::future::Future<Output = Result<Option<Row>, E>> + 'a>>;

/// The cores a merge tree pulls: a top-level compound's, or a
/// subquery's with the outer row it reads.
pub(super) enum Arms<'x> {
    Top(&'x [&'x QueryPlan]),
    Sub(&'x [&'x crate::query::SubPlan], &'x RowData),
}

/// A merge key: `(result column, its order)` per term.
type Key = AVec<(usize, crate::sql::SortOrder)>;

/// Where a merge node's step resumes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    InitA,
    InitB,
    Cmp,
    NextA,
    NextB,
    EofAOut,
    EofANext,
    EofBOut,
    EofBNext,
    End,
}

/// A child of a merge node: a core (`leaves` index) or a merge node
/// (`nodes` index).
#[derive(Clone, Copy)]
pub(super) enum Child {
    Leaf(usize),
    Node(usize),
}

/// One merge node: `left op right`.
pub(super) struct MNode {
    op: crate::sql::CompoundOp,
    left: Child,
    right: Child,
    /// The merge key (`pKeyMerge`).
    key: Key,
    /// The duplicate key's collations (`pKeyDup`; not under UNION
    /// ALL).
    dup: AVec<crate::record::Coll>,
    /// Rows the node outputs before it stops (`iLimit`;
    /// `usize::MAX`: none).
    limit: usize,
    /// Rows its output skips first (`iOffset`; the root's only).
    offset: usize,
    st: St,
    a: Option<Row>,
    b: Option<Row>,
    prev: Option<Row>,
}

/// One core: the rows computed so far, in its merge key's order.
pub(super) struct Leaf {
    /// The core (0: the head).
    pub(super) core: usize,
    /// The key it is read in (its parent's).
    pub(super) key: Key,
    /// The parent's LIMIT for it (`regLimitA` / `regLimitB`).
    pub(super) limit: usize,
    rows: AVec<Row>,
    /// Every row the core gives is in `rows`.
    complete: bool,
    /// The bound of the last run (0: not run).
    bound: usize,
    /// The next row to yield.
    pos: usize,
}

/// A compound's merge tree, ready to pull.
pub(super) struct Tree {
    pub(super) nodes: AVec<MNode>,
    pub(super) leaves: AVec<Leaf>,
    root: usize,
    /// The statement's OFFSET + LIMIT (`usize::MAX`: none): a core's
    /// first run is bounded there.
    hint: usize,
}

/// The ORDER BY term for result column `i` the pin appends to a merge
/// key (`sqlite3ExprInt32(db, i)`: ascending, NULLs first) under
/// collation `coll`.
fn asc(coll: crate::record::Coll) -> crate::sql::SortOrder {
    crate::sql::SortOrder {
        desc: false,
        nulls_first: true,
        coll,
    }
}

/// The merge tree of a compound of `cores` (per core its columns'
/// collations, `core_colls`) joined by `ops` (`ops[i]` between core
/// `i` and core `i + 1`), under ORDER BY `order` (resolved, with
/// collations; empty: the pin's invented `ORDER BY 1`), with the
/// statement's `(offset, limit)` window (`usize::MAX`: no LIMIT) and
/// whether its LIMIT is the literal 1 with no OFFSET clause
/// (`unionWithLimitOne`).
pub(super) fn build(
    cores: &[AVec<Option<crate::record::Coll>>],
    ops: &[crate::sql::CompoundOp],
    order: &[(usize, crate::sql::SortOrder)],
    (offset, limit): (usize, usize),
    limit_one: bool,
) -> Option<Tree> {
    let n = cores.len();
    if n < 2 || ops.len() + 1 != n {
        return None;
    }
    let width = cores.first().map_or(0, |c| c.len());
    let colseq = |lo: usize, hi: usize, i: usize| {
        compound_col_coll(cores.get(lo..=hi).unwrap_or_default().iter(), i)
    };
    let mut key: Key = AVec::new();
    if order.is_empty() {
        key.push((0, asc(colseq(0, n - 1, 0))));
    } else {
        key.extend_from_slice(order);
    }
    let mut t = Tree {
        nodes: AVec::new(),
        leaves: AVec::new(),
        root: 0,
        hint: 0,
    };
    // (Root: the statement's LIMIT and OFFSET.)
    let lim = if limit == usize::MAX {
        usize::MAX
    } else {
        offset.saturating_add(limit)
    };
    t.hint = lim;
    t.root = node(
        &mut t,
        ops,
        (0, n - 1),
        &key,
        (limit, offset, lim, limit_one),
        width,
        &colseq,
    );
    Some(t)
}

/// Build the merge node of cores `lo..=hi` (`multiSelectByMerge` on
/// the rightmost, `hi`), inheriting `key`; `(limit, offset)` are its
/// own, `lim` the OFFSET + LIMIT its sides may get.
fn node(
    t: &mut Tree,
    ops: &[crate::sql::CompoundOp],
    (lo, hi): (usize, usize),
    key: &Key,
    (limit, offset, lim, limit_one): (usize, usize, usize, bool),
    width: usize,
    colseq: &dyn Fn(usize, usize, usize) -> crate::record::Coll,
) -> usize {
    let op = ops.get(hi - 1).copied().unwrap_or(UnionAll);
    let mut key = key.clone();
    if op != UnionAll {
        for i in 0..width {
            if !key.iter().any(|(c, _)| *c == i) {
                key.push((i, asc(colseq(lo, hi, i))));
            }
        }
    }
    let mut dup = AVec::new();
    if op != UnionAll {
        for i in 0..width {
            dup.push(colseq(lo, hi, i));
        }
    }
    // `SQLITE_BalancedMerge`: a chain of more than three cores joined
    // by this UNION / UNION ALL splits in the middle.
    let mut count = 1usize;
    if matches!(op, Union | UnionAll) {
        let mut j = hi;
        while j > lo && ops.get(j - 1) == Some(&op) {
            count += 1;
            j -= 1;
        }
    }
    let split = if count <= 3 { hi } else { hi - (count - 1) / 2 };
    // The sides' LIMIT (`regLimitA` / `regLimitB`).
    let side = if limit != usize::MAX && (op == UnionAll || (op == Union && limit_one)) {
        lim
    } else {
        usize::MAX
    };
    let child = |t: &mut Tree, lo: usize, hi: usize| -> Child {
        if lo == hi {
            t.leaves.push(Leaf {
                core: lo,
                key: key.clone(),
                limit: side,
                rows: AVec::new(),
                complete: false,
                bound: 0,
                pos: 0,
            });
            Child::Leaf(t.leaves.len() - 1)
        } else {
            Child::Node(node(
                t,
                ops,
                (lo, hi),
                &key,
                (side, 0, side, false),
                width,
                colseq,
            ))
        }
    };
    let left = child(t, lo, split - 1);
    let right = child(t, split, hi);
    t.nodes.push(MNode {
        op,
        left,
        right,
        key,
        dup,
        limit,
        offset,
        st: St::InitA,
        a: None,
        b: None,
        prev: None,
    });
    t.nodes.len() - 1
}

/// What a node's step needs from the executor next.
pub(super) enum Need {
    /// The node's next output row (`None`: it ended).
    Out(Option<Row>),
    /// Pull side `0` (A) or `1` (B) of node `n`, then step it again.
    Pull(usize, Child, bool),
}

impl Tree {
    /// The root node.
    pub(super) fn root(&self) -> usize {
        self.root
    }

    /// Step node `n` until it outputs a row, ends, or needs a side's
    /// next row.
    pub(super) fn step(&mut self, n: usize, enc: crate::record::TextEnc) -> Need {
        use core::cmp::Ordering::{Equal, Greater, Less};
        loop {
            let Some(m) = self.nodes.as_mut_slice().get_mut(n) else {
                return Need::Out(None);
            };
            match m.st {
                St::End => return Need::Out(None),
                St::InitA | St::NextA | St::EofBNext => return Need::Pull(n, m.left, false),
                St::InitB | St::NextB | St::EofANext => return Need::Pull(n, m.right, true),
                St::Cmp => {
                    let (Some(a), Some(b)) = (&m.a, &m.b) else {
                        m.st = St::End;
                        continue;
                    };
                    let c = compound_order_cmp(a, b, m.key.as_slice(), enc);
                    let (out_a, out_b) = match c {
                        Less => (m.op != Intersect, false),
                        Equal => (matches!(m.op, UnionAll | Intersect), false),
                        Greater => (false, matches!(m.op, UnionAll | Union)),
                    };
                    m.st = if c == Greater { St::NextB } else { St::NextA };
                    let row = if out_a {
                        m.a.clone()
                    } else if out_b {
                        m.b.clone()
                    } else {
                        None
                    };
                    if let Some(r) = row
                        && let Some(r) = out(m, r)
                    {
                        return Need::Out(Some(r));
                    }
                }
                St::EofAOut => {
                    m.st = St::EofANext;
                    if let Some(r) = m.b.clone()
                        && let Some(r) = out(m, r)
                    {
                        return Need::Out(Some(r));
                    }
                }
                St::EofBOut => {
                    m.st = St::EofBNext;
                    if let Some(r) = m.a.clone()
                        && let Some(r) = out(m, r)
                    {
                        return Need::Out(Some(r));
                    }
                }
            }
        }
    }

    /// Hand node `n` the row its side gave (`b`: side B), or that
    /// side's end.
    pub(super) fn give(&mut self, n: usize, b: bool, row: Option<Row>) {
        let Some(m) = self.nodes.as_mut_slice().get_mut(n) else {
            return;
        };
        let stops = matches!(m.op, Except | Intersect);
        let eof = row.is_none();
        if b {
            m.b = row;
        } else {
            m.a = row;
        }
        m.st = match (m.st, eof) {
            // Init: A, then B. A's end: EXCEPT / INTERSECT halt, the
            // others drain B (`addrEofA_noB`).
            (St::InitA, true) => {
                if stops {
                    St::End
                } else {
                    St::EofANext
                }
            }
            (St::InitA, false) => St::InitB,
            (St::InitB | St::NextB, true) => {
                if m.op == Intersect {
                    St::End
                } else {
                    St::EofBOut
                }
            }
            (St::InitB | St::NextA | St::NextB, false) => St::Cmp,
            (St::NextA, true) => {
                if stops {
                    St::End
                } else {
                    St::EofAOut
                }
            }
            (St::EofANext, false) => St::EofAOut,
            (St::EofBNext, false) => St::EofBOut,
            (St::EofANext | St::EofBNext, true) => St::End,
            (s, _) => s,
        };
    }

    /// Leaf `l`'s next row, if it has it computed: `Some(row or end)`;
    /// `None` when the core must run (further) first.
    pub(super) fn leaf_next(&mut self, l: usize) -> Option<Option<Row>> {
        let f = self.leaves.as_mut_slice().get_mut(l)?;
        if let Some(r) = f.rows.as_slice().get(f.pos) {
            f.pos += 1;
            return Some(Some(r.clone()));
        }
        f.complete.then_some(None)
    }

    /// The bound leaf `l` should run at next: `(retry bound, exact
    /// bound)` — a doubled one, and the row the merge needs.
    pub(super) fn leaf_bounds(&self, l: usize) -> (usize, usize) {
        let Some(f) = self.leaves.as_slice().get(l) else {
            return (1, 1);
        };
        let need = f.pos.saturating_add(1).min(f.limit);
        let first = if self.hint == usize::MAX {
            0
        } else {
            self.hint
        };
        let wide = if f.bound == 0 {
            first.max(4)
        } else {
            f.bound.saturating_mul(2)
        }
        .max(need)
        .min(f.limit);
        (wide, need)
    }

    /// Store leaf `l`'s rows from a run at `bound` (`whole`: the run
    /// computed every row the core gives).
    pub(super) fn leaf_store(
        &mut self,
        l: usize,
        mut rows: AVec<Row>,
        bound: usize,
        whole: bool,
        enc: crate::record::TextEnc,
    ) {
        let Some(f) = self.leaves.as_mut_slice().get_mut(l) else {
            return;
        };
        crate::arena::sort_by(rows.as_mut_slice(), &mut |a, b| {
            compound_order_cmp(a, b, f.key.as_slice(), enc)
        });
        let keep = if whole { f.limit } else { bound.min(f.limit) };
        f.complete = whole || rows.len() < bound || bound >= f.limit;
        rows.truncate(keep);
        f.rows = rows;
        f.bound = bound;
    }
}

/// The output subroutine of node `m` (`generateOutputSubroutine`) for
/// `row`: `None` when the row is a duplicate of the last one or the
/// OFFSET skips it; the row otherwise, the node ending once its LIMIT
/// went out.
fn out(m: &mut MNode, row: Row) -> Option<Row> {
    if m.op != UnionAll {
        if m.prev
            .as_ref()
            .is_some_and(|p| compound_rows_equal(p.as_slice(), row.as_slice(), m.dup.as_slice()))
        {
            return None;
        }
        m.prev = Some(row.clone());
    }
    if m.offset > 0 {
        m.offset -= 1;
        return None;
    }
    if m.limit != usize::MAX {
        m.limit -= 1;
        if m.limit == 0 {
            m.st = St::End;
        }
    }
    Some(row)
}

/// How a core runs to give its first `bound` rows in its merge key's
/// order (`order_by`), under its parent's LIMIT `limit`: `(cap, pre,
/// whole)` for the core executor. A loop that delivers the key stops
/// at `bound` rows (`cap`); one that delivers a prefix stops after
/// the next prefix group's first row (`TopN::part`); otherwise a
/// sorter sees every row (a top-N one under a LIMIT) and the run is
/// `whole`.
#[allow(clippy::too_many_arguments)]
pub(super) fn bounds(
    items: &[RExpr],
    group_by: &[RExpr],
    order_by: &[(RExpr, crate::sql::SortOrder)],
    sources: &[SourcePlan],
    flags: (bool, bool),
    band: (usize, usize),
    bound: usize,
    limit: usize,
) -> (Option<usize>, (usize, usize, usize), bool) {
    // (A grouping or aggregate core runs whole.)
    if group_by.is_empty() && !flags.1 {
        let b = bound.min(limit);
        let pre = pre_skip(items, group_by, order_by, sources, flags, band, (0, b));
        if pre.2 != usize::MAX && pre.2 >> PART_SHIFT > 0 {
            return (None, pre, false);
        }
        if pre.2 == usize::MAX && pre.1 != usize::MAX {
            return (Some(b), (0, usize::MAX, usize::MAX), false);
        }
    }
    // (Under its LIMIT a sorter is a top-N one, `TopN`; not for a
    // DISTINCT core.)
    let top = if flags.0 { usize::MAX } else { limit };
    (None, (0, usize::MAX, top), true)
}

/// Whether the cores `arms` can be pulled lazily: no window function
/// (its frame reads every row) and nothing nondeterministic (a core
/// may run more than once).
pub(super) fn lazy_ok<'x>(arms: impl Iterator<Item = (&'x [RExpr], Option<&'x RExpr>)>) -> bool {
    let bad = |e: &RExpr| crate::query::any_scalar(e, &crate::query::ScalarFn::nondeterministic);
    for (items, filter) in arms {
        #[cfg(feature = "window")]
        if !crate::window::calls(items, &[]).is_empty() {
            return false;
        }
        if items.iter().any(bad) || filter.is_some_and(bad) {
            return false;
        }
    }
    true
}
