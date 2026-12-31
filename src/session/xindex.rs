//! Expression and partial indexes (v0.16, `expr_index`).
//!
//! A catalog index whose stored text has expression key items or a
//! `WHERE` carries those texts (`schema::IndexExt`). Whenever the
//! index is maintained (every write path, CREATE INDEX, REINDEX,
//! `integrity_check`) the texts are parsed again and resolved
//! against the table's row — slot = column index, rowid source 0,
//! the rule machinery's shape (`rules::eval_row`) — into an
//! `IdxExt`. A row's entry is then its key values computed from the
//! row (`ext_key`), or no entry at all when the partial index's
//! `WHERE` is not true for it (NULL excludes, as on the pin).
//!
//! The pin's definition rules, checked when the texts are resolved
//! (so CREATE INDEX refuses what the pin refuses, and a file whose
//! index hipp cannot compute refuses writes instead of leaving the
//! index stale):
//!
//! - key expressions: no subquery, no aggregate or window call, no
//!   non-deterministic function, no qualified column (the pin's
//!   `"." operator prohibited`), no `rowid`;
//! - the WHERE: no subquery, aggregate or non-deterministic
//!   function; qualified columns and `rowid` are allowed;
//! - parameters are refused by the parser (stored texts).
//!
//! An expression column's collation is its item's top-level
//! `COLLATE`, else BINARY (the pin's `sqlite3CreateIndex`), even
//! when the expression reads a NOCASE column.
//!
//! The module also holds the session side of index-aware planning
//! (`crate::xplan` decides): the planner's view of a table and its
//! indexes (`table_models`), the per-core and UPDATE / DELETE access
//! choices (`plan_accesses`, `plan_write_access`), and the executor
//! that reads a source through its access path (`access_rows`,
//! `access_rowids`): equality / IN probes evaluated against the row
//! so far, converted by the comparison's affinity, walked in the
//! key's order (backwards when the plan says so), ranges bounded
//! under the key column's collation, each found row fetched by rowid.

use super::*;
use crate::query::{ScopeGroup, SourceDesc, resolve_scoped};

/// A resolved expression / partial index definition (v0.16,
/// `expr_index`), shared by the plans that maintain the index.
#[derive(Debug, Clone)]
pub(super) struct IdxExt {
    /// Per key column: the expression of an expression column
    /// (top-level `COLLATE` removed), `None` for a column item.
    pub exprs: AVec<Option<RExpr>>,
    /// The partial index's WHERE.
    pub pred: Option<RExpr>,
    /// `exprs` and `pred` as a row's key is computed, where a
    /// generated column passes on a JSON subtype.
    #[cfg(feature = "json")]
    #[allow(clippy::type_complexity)]
    pub keyed: Option<Box<(AVec<Option<RExpr>>, Option<RExpr>)>>,
    /// The table's column affinities (the row the expressions read
    /// forces REAL columns, as a scan does).
    pub affs: AVec<crate::record::Affinity>,
    pub rowid_alias: Option<usize>,
}

/// Whether `e` reads a column qualified by any name.
fn qualified(e: &Expr) -> bool {
    crate::rules::expr_any(e, &mut |x| matches!(x, Expr::Column { table: Some(_), .. }))
}

impl<S: Storage> Connection<S> {
    /// Resolve an index's expression texts and WHERE against table
    /// `t` (v0.16, `expr_index`), with the pin's definition rules.
    /// `exprs` is parallel to the key columns (`None` for a column
    /// item); the resolved trees live in `arena`'s parse of them.
    pub(super) fn compile_ext(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        exprs: &[Option<&[u8]>],
        filter: Option<&[u8]>,
    ) -> Result<IdxExt, S::Error> {
        let ca = &self.catalog_arena;
        let lim = self.lim();
        let mut descs = AVec::new();
        let mut affs = AVec::new();
        for c in t.columns.iter() {
            descs.push((copy_vec(handle_bytes(ca, c.name)), c.affinity));
            affs.push(c.affinity);
        }
        let colls = table_colls(t);
        let mut offsets = AVec::new();
        offsets.push(0);
        // A partial index's WHERE ignores a three-part name's schema
        // part, as on the pin (v0.16 review fix: `temp.t.a` on a main
        // table, or `bogus.t.a`, was refused); a key expression may
        // not qualify a column at all (`QualifiedIndexColumn`).
        let scope = |qualifier: &[u8], rowid: bool| {
            let mut srcs = AVec::new();
            let mut src = SourceDesc::new(copy_vec(qualifier), descs.clone(), t.rowid_alias, rowid);
            src.colls = colls.clone();
            src.db = crate::query::DB_ANY;
            srcs.push(src);
            ScopeGroup::new(srcs, offsets.clone(), 0)
        };
        #[cfg_attr(not(feature = "error_text"), allow(unused_variables))]
        let check = |e: &crate::sql::Expr, r: &RExpr, part: &str| -> Result<(), S::Error> {
            if crate::query::has_sub(r) {
                return Err(Error::Schema {
                    kind: SchemaKind::SubqueryInIndex,
                });
            }
            if crate::query::has_agg(r) {
                return Err(crate::query::agg_misuse(arena, e, &[], false));
            }
            #[cfg(feature = "window")]
            if crate::window::has_win(r) {
                return Err(Error::Schema {
                    kind: SchemaKind::MisusedWindow,
                });
            }
            if crate::query::any_scalar(r, &crate::query::ScalarFn::varies_in_schema) {
                #[cfg(feature = "error_text")]
                {
                    crate::rules::note_nondet(e, arena, part);
                    return Err(Error::Schema {
                        kind: SchemaKind::NonDeterministic,
                    });
                }
                #[cfg(not(feature = "error_text"))]
                return Err(crate::error::named(
                    arena,
                    SchemaKind::NonDeterministic,
                    &[
                        b"non-deterministic functions prohibited in ",
                        part.as_bytes(),
                    ],
                ));
            }
            Ok(())
        };
        let mut refuse = |_: &crate::sql::SelectStmt,
                          _: &ScopeGroup,
                          _: &[ScopeGroup]|
         -> Result<crate::query::SubPlan, S::Error> {
            Err(Error::Schema {
                kind: SchemaKind::SubqueryInIndex,
            })
        };
        // The pin resolves the WHERE first (`sqlite3ResolveSelfReference`
        // with NC_PartIdx), then each key item.
        let pred = match filter {
            None => None,
            Some(text) => {
                let e = crate::rules::parse_rule::<S::Error>(text, arena, lim)?;
                #[cfg(feature = "error_text")]
                crate::rules::note_subquery(
                    &e,
                    arena,
                    SchemaKind::SubqueryInIndex,
                    "partial index WHERE clauses",
                );
                let cur = scope(handle_bytes(ca, t.name), t.has_rowid());
                let r = resolve_scoped::<S::Error>(&e, arena, &cur, &[], &mut refuse)?;
                check(&e, &r, "partial index WHERE clauses")?;
                Some(r)
            }
        };
        let mut out = AVec::new();
        for x in exprs.iter() {
            let Some(text) = x else {
                out.push(None);
                continue;
            };
            let e = crate::rules::parse_rule::<S::Error>(text, arena, lim)?;
            #[cfg(feature = "error_text")]
            crate::rules::note_subquery(
                &e,
                arena,
                SchemaKind::SubqueryInIndex,
                "index expressions",
            );
            if qualified(&e) {
                #[cfg(feature = "error_text")]
                crate::rules::note_dot(
                    &e,
                    arena,
                    SchemaKind::QualifiedIndexColumn,
                    "index expressions",
                );
                return Err(Error::Schema {
                    kind: SchemaKind::QualifiedIndexColumn,
                });
            }
            let cur = scope(b"", false);
            let mut r = resolve_scoped::<S::Error>(&e, arena, &cur, &[], &mut refuse)?;
            check(&e, &r, "index expressions")?;
            if let RExpr::Collate(inner, ..) = r {
                r = *inner;
            }
            out.push(Some(r));
        }
        #[cfg(feature = "json")]
        let keyed = {
            let rules = if t.has_generated() {
                self.table_rules(arena, t)?
            } else {
                None
            };
            let cols = write_gens(rules.as_deref());
            (!cols.is_empty()).then(|| {
                let (mut out, mut pred) = (out.clone(), pred.clone());
                for e in out.as_mut_slice().iter_mut().flatten().chain(&mut pred) {
                    crate::jsub::place_in(e, &cols, false);
                }
                Box::new((out, pred))
            })
        };
        Ok(IdxExt {
            exprs: out,
            pred,
            #[cfg(feature = "json")]
            keyed,
            affs,
            rowid_alias: t.rowid_alias,
        })
    }

    /// The resolved definition of catalog index `ix` on table `t`,
    /// or `None` for an index on plain columns (v0.16).
    pub(super) fn index_ext(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        ix: &crate::schema::IndexDef,
    ) -> Result<Option<alloc::rc::Rc<IdxExt>>, S::Error> {
        let Some(x) = &ix.ext else {
            return Ok(None);
        };
        let ca = &self.catalog_arena;
        let mut exprs: AVec<Option<&[u8]>> = AVec::new();
        for e in x.exprs.iter() {
            exprs.push(e.map(|h| handle_bytes(ca, h)));
        }
        let filter = x.filter.map(|h| handle_bytes(ca, h));
        let x = self
            .compile_ext(arena, t, exprs.as_slice(), filter)
            .map_err(|e| crate::error::stored(arena, e))?;
        Ok(Some(alloc::rc::Rc::new(x)))
    }
}

/// One row's entry key in an expression / partial index (v0.16,
/// `expr_index`): `rec` is the row in record form (generated
/// columns computed), `rowid` its rowid. `None` when the partial
/// index's WHERE is not true for the row (it has no entry).
pub(super) fn ext_key<E>(
    cols: &[IdxColPlan],
    x: &IdxExt,
    rec: &[OwnedValue],
    rowid: i64,
    env: Option<&crate::query::Env>,
) -> Result<Option<AVec<OwnedValue>>, E> {
    let rd = crate::rules::eval_row(x.rowid_alias, x.affs.as_slice(), rec, rowid);
    let ctx = match env {
        Some(env) => Ctx::of(&rd).with(env),
        None => Ctx::of(&rd),
    };
    // Index expressions are "pure" for the date and time functions.
    #[cfg(feature = "datetime")]
    let ctx = ctx.pure();
    let note = |e: Error<E>| {
        #[cfg(all(feature = "error_text", feature = "datetime"))]
        crate::rules::note_impure(
            &e,
            env,
            x.pred.iter().chain(x.exprs.iter().flatten()),
            "an index",
        );
        e
    };
    let (exprs, pred) = (&x.exprs, &x.pred);
    #[cfg(feature = "json")]
    let (exprs, pred) = x.keyed.as_ref().map_or((exprs, pred), |k| (&k.0, &k.1));
    if let Some(p) = pred
        && !crate::query::cond::<E>(p, &ctx).map_err(note)?
    {
        return Ok(None);
    }
    let mut key = AVec::new();
    for (i, c) in cols.iter().enumerate() {
        key.push(match exprs.as_slice().get(i) {
            Some(Some(e)) => crate::query::eval::<E>(e, &ctx).map_err(note)?,
            _ => match c.col {
                Some(i) if Some(i) != x.rowid_alias => {
                    rec.get(i).cloned().unwrap_or(OwnedValue::Null)
                }
                _ => OwnedValue::Integer(rowid),
            },
        });
    }
    Ok(Some(key))
}

impl<S: Storage> Connection<S> {
    /// The expression or partial index an upsert's conflict target
    /// names (v0.16, `expr_index`; the pin's
    /// `sqlite3UpsertAnalyzeTarget`): the newest UNIQUE index whose
    /// key columns are exactly the target's items (in any order,
    /// an item's `COLLATE` matching the key column's), a partial
    /// one only when the target's WHERE is the same expression as
    /// the index's. `None` when the target is the rowid, or the
    /// first such index is a plain one (the keyset rule then
    /// arbitrates), or nothing matches.
    pub(super) fn upsert_ext_target(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        tname: &[u8],
        upsert: &crate::sql::Upsert,
        pred: Option<&RExpr>,
    ) -> Result<Option<u32>, S::Error> {
        let (sources, offsets) = self.single_source(t, tname);
        let cur = ScopeGroup::new(sources, offsets, 0);
        let mut planner = self.sub_planner(arena);
        let mut items: AVec<(RExpr, Option<crate::record::Coll>)> = AVec::new();
        for (i, n) in upsert.target.iter().enumerate() {
            let coll = upsert.target_colls.as_slice().get(i).copied().flatten();
            let r = match upsert.target_exprs.as_slice().get(i) {
                Some(Some(e)) => resolve_scoped::<S::Error>(e, arena, &cur, &[], &mut planner)?,
                _ => resolve_scoped::<S::Error>(
                    &Expr::Column {
                        table: None,
                        name: *n,
                        schema: None,
                        dquoted: false,
                    },
                    arena,
                    &cur,
                    &[],
                    &mut planner,
                )?,
            };
            items.push((r, coll));
        }
        if let [(r, _)] = items.as_slice()
            && (matches!(r, RExpr::Rowid(_))
                || matches!(r, RExpr::Column(k, ..) if Some(*k) == t.rowid_alias))
        {
            return Ok(None);
        }
        let ca = &self.catalog_arena;
        let ixs = self.catalog.index_list(ca, tname);
        for ix in ixs.iter() {
            if !ix.unique || ix.opaque || ix.columns.len() != items.len() {
                continue;
            }
            let x = self.index_ext(arena, t, ix)?;
            if ix.partial() {
                let same = match (pred, x.as_ref().and_then(|x| x.pred.as_ref())) {
                    (Some(a), Some(b)) => crate::query::same_expr(a, b),
                    _ => false,
                };
                if !same {
                    continue;
                }
            }
            let all = ix.columns.iter().enumerate().all(|(ii, c)| {
                let ie = x
                    .as_ref()
                    .and_then(|x| x.exprs.as_slice().get(ii))
                    .and_then(|e| e.as_ref());
                items.iter().any(|(r, coll)| {
                    coll.is_none_or(|k| k == c.coll)
                        && match ie {
                            Some(e) => crate::query::same_expr(r, e),
                            None => matches!(r, RExpr::Column(k, ..) if Some(*k) == c.col),
                        }
                })
            });
            if all {
                return Ok(if ix.plain() { None } else { Some(ix.root) });
            }
        }
        Ok(None)
    }
}

// ------------------------------------------------------- executor

/// One table row of source `sp` as a query reads it (v0.16): decoded
/// with defaults materialised, VIRTUAL columns computed, the rowid
/// alias reading the rowid and REAL columns forced (§5.5).
pub(super) fn source_row<E>(
    sp: &SourcePlan,
    rowid: i64,
    payload: &[u8],
) -> Result<AVec<OwnedValue>, E> {
    let virt = sp.gcols.as_ref().map(|g| g.virt.as_slice());
    let mut rec = crate::rules::decode_rec::<E>(payload, sp.ncols, sp.defaults.as_slice(), virt)?;
    if let Some(g) = &sp.gcols {
        g.fill::<E>(rec.as_mut_slice(), rowid, true)?;
    }
    Ok(crate::rules::eval_vals(
        sp.rowid_alias,
        sp.affs.as_slice(),
        rec,
        rowid,
    ))
}

/// `row` with one source's row put at its place (v0.17,
/// `planner`): its columns from slot `base`, its rowid at `src`.
#[cfg(feature = "planner")]
fn placed(
    row: &RowData,
    base: usize,
    src: usize,
    vals: &[OwnedValue],
    rowid: Option<i64>,
) -> RowData {
    let mut r = row.clone();
    while r.vals.len() < base + vals.len() {
        r.vals.push(OwnedValue::Null);
    }
    while r.rowids.len() <= src {
        r.rowids.push(None);
    }
    for (k, v) in vals.iter().enumerate() {
        if let Some(slot) = r.vals.as_mut_slice().get_mut(base + k) {
            *slot = v.clone();
        }
    }
    if let Some(x) = r.rowids.as_mut_slice().get_mut(src) {
        *x = rowid;
    }
    r
}

/// A range bound on the rowid (v0.16).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rb {
    /// No rowid satisfies the bound.
    Empty,
    /// Every rowid may.
    All,
    /// Rowids from (a lower bound) or up to (an upper) this one.
    At(i64),
}

/// A bound value as a rowid range end (v0.16): numbers round
/// outward, so the range is a superset of the matching rowids.
fn rowid_bound(v: &OwnedValue, lower: bool, incl: bool) -> Rb {
    match v {
        OwnedValue::Integer(i) => {
            let r = if incl {
                Some(*i)
            } else if lower {
                i.checked_add(1)
            } else {
                i.checked_sub(1)
            };
            r.map_or(Rb::Empty, Rb::At)
        }
        OwnedValue::Real(f) => {
            if f.is_nan() {
                return Rb::All;
            }
            let t = *f as i64;
            Rb::At(if lower {
                if (t as f64) > *f {
                    t.saturating_sub(1)
                } else {
                    t
                }
            } else if (t as f64) < *f {
                t.saturating_add(1)
            } else {
                t
            })
        }
        // Text and blobs sort above every number.
        OwnedValue::Text(_) | OwnedValue::Blob(_) => {
            if lower {
                Rb::Empty
            } else {
                Rb::All
            }
        }
        OwnedValue::Null => Rb::Empty,
    }
}

/// `rowid_bound` as the VM's `RowidBound` opcode takes it (ADR 0005
/// Stage 2, `vm`): `None` when no rowid satisfies the bound,
/// `Some(None)` for an open end, else the rowid.
#[cfg(feature = "vm")]
pub(crate) fn rowid_end(v: &OwnedValue, lower: bool, incl: bool) -> Option<Option<i64>> {
    match rowid_bound(v, lower, incl) {
        Rb::Empty => None,
        Rb::All => Some(None),
        Rb::At(x) => Some(Some(x)),
    }
}

/// Range bounds on the rowid as `(from, to)` rowids (`None`: open);
/// `None` when no rowid satisfies them.
fn rowid_span(
    lo: &Option<(OwnedValue, bool)>,
    hi: &Option<(OwnedValue, bool)>,
) -> Option<(Option<i64>, Option<i64>)> {
    let rb = |b: &Option<(OwnedValue, bool)>, lower: bool| match b {
        None => Rb::All,
        Some((v, incl)) => rowid_bound(v, lower, *incl),
    };
    let at = |b: Rb| match b {
        Rb::At(x) => Some(Some(x)),
        Rb::All => Some(None),
        Rb::Empty => None,
    };
    Some((at(rb(lo, true))?, at(rb(hi, false))?))
}

/// A probe value as an exact rowid (v0.16).
fn rowid_eq(v: &OwnedValue) -> Option<i64> {
    match v {
        OwnedValue::Integer(i) => Some(*i),
        OwnedValue::Real(f) if (*f as i64) as f64 == *f => Some(*f as i64),
        _ => None,
    }
}

/// The pager a source's B-tree reads go through (v0.17): the
/// statement's own database's or (`attach`) an attached one's (`Db`),
/// or the TEMP database's (`Temp`); `Connection::pager_of`, read by
/// `on_db!` at each B-tree call of an access path.
#[cfg(feature = "attach")]
pub(super) enum Pg<'a, S: Storage> {
    Db(&'a mut crate::pager::Pager<S>),
    Temp(&'a mut crate::pager::Pager<crate::storage::MemStorage>),
}

/// Run B-tree call `$call`, which reads through pager `$p`, on the
/// pager of database `$db` (`Connection::src_db`; v0.17, `attach`: a
/// table of another database is read in place).
macro_rules! on_db {
    ($st:expr, $db:expr, |$p:ident| $call:expr) => {{
        #[cfg(feature = "attach")]
        let r = match $st.conn.pager_of($db)? {
            Pg::Db($p) => $call.await?,
            Pg::Temp($p) => $call.await.map_err(super::temp::mem_err)?,
        };
        #[cfg(not(feature = "attach"))]
        let r = {
            let _ = $db;
            let $p = &mut $st.conn.pager;
            $call.await?
        };
        r
    }};
}

/// An access path read a row at a time (v0.17): what `access_rows`
/// gives, without the rows after the last one asked for.
pub(super) enum Walk {
    /// Nothing to read.
    Empty,
    /// The rowid B-tree up to a rowid.
    Up(btree::ScanCursor, Option<i64>),
    /// The rowid B-tree backwards, down to a rowid.
    Down(btree::BackCursor, Option<i64>),
    Index(alloc::boxed::Box<IndexWalk>),
}

/// A range's end: its value and whether the range includes it.
type End = Option<(OwnedValue, bool)>;

/// A walk of an index: for each combination of the equality values,
/// its entries within the range.
pub(super) struct IndexWalk {
    lo: End,
    hi: End,
    /// The equality value lists, one per probed column.
    lists: AVec<AVec<OwnedValue>>,
    /// The rowids an equality after every key column leaves.
    rowid_vals: Option<AVec<i64>>,
    /// The range on the rowid (`IdxAccess::range_rowid`).
    rowids: (Rb, Rb),
    /// Entries come from the last to the first.
    back: bool,
    /// The pass of a WHERE_BIGNULL_SORT walk (`IdxAccess::bignull`):
    /// the entries whose next key column is NULL, or the others.
    nulls: Option<bool>,
    /// The combination: a place in each list.
    pos: AVec<usize>,
    /// Its values.
    prefix: AVec<OwnedValue>,
    /// Its entries, once positioned.
    cur: Option<btree::IndexCursor>,
}

impl IndexWalk {
    /// The next pass, or the next combination (the last list varies
    /// fastest); false after the last.
    fn advance(&mut self, acc: &crate::xplan::IdxAccess) -> bool {
        self.cur = None;
        if let (Some(want), Some((_, first))) = (&mut self.nulls, acc.bignull) {
            let more = *want == first;
            *want = !*want;
            if more {
                return true;
            }
        }
        let mut j = self.pos.len();
        while let Some(i) = j.checked_sub(1) {
            j = i;
            let len = self.lists.as_slice().get(j).map_or(0, |l| l.len());
            if let Some(p) = self.pos.as_mut_slice().get_mut(j) {
                *p += 1;
                if *p < len {
                    return true;
                }
                *p = 0;
            }
        }
        false
    }

    /// Whether the entry `vals` of row `rowid` belongs to the
    /// combination: `Some(false)` for one to step over, `None` where
    /// its entries end.
    fn takes(
        &self,
        acc: &crate::xplan::IdxAccess,
        vals: &[OwnedValue],
        rowid: i64,
        enc: crate::record::TextEnc,
    ) -> Option<bool> {
        use crate::record::{compare_coll, compare_coll_in};
        use core::cmp::Ordering;
        let same = self.prefix.iter().enumerate().all(|(j, p)| {
            let o = acc.desc.as_slice().get(j).copied().unwrap_or_default();
            vals.get(j).is_some_and(|v| {
                compare_coll(&v.as_value(), &p.as_value(), o.coll) == Ordering::Equal
            })
        });
        if !same {
            return None;
        }
        // An entry before the range (in the index's order) is stepped
        // over on the way up and ends the way down; one after it, the
        // other way round.
        let before = (!self.back).then_some(false);
        let after = self.back.then_some(false);
        let k = self.prefix.len();
        let ko = acc.desc.as_slice().get(k).copied().unwrap_or_default();
        if let Some(want) = self.nulls
            && want != matches!(vals.get(k), Some(OwnedValue::Null))
        {
            return (!want && ko.desc == self.back).then_some(false);
        }
        if self.on_key(acc) {
            let (below, above) = if ko.desc {
                (after, before)
            } else {
                (before, after)
            };
            let Some(v) = vals.get(k) else {
                return Some(false);
            };
            // (NULL sorts below every value.)
            if matches!(v, OwnedValue::Null) {
                return below;
            }
            let cmp = |b: &OwnedValue| compare_coll_in(&v.as_value(), &b.as_value(), ko.coll, enc);
            if let Some((l, incl)) = &self.lo {
                let c = cmp(l);
                if c == Ordering::Less || (c == Ordering::Equal && !incl) {
                    return below;
                }
            }
            if let Some((h, incl)) = &self.hi {
                let c = cmp(h);
                if c == Ordering::Greater || (c == Ordering::Equal && !incl) {
                    return above;
                }
            }
        }
        if matches!(self.rowids.0, Rb::At(l) if rowid < l) {
            return before;
        }
        if matches!(self.rowids.1, Rb::At(h) if rowid > h) {
            return after;
        }
        Some(
            self.rowid_vals
                .as_ref()
                .is_none_or(|rv| rv.iter().any(|r| *r == rowid)),
        )
    }

    /// Whether the range is on the key column after the equalities.
    fn on_key(&self, acc: &crate::xplan::IdxAccess) -> bool {
        !acc.range_rowid
            && self.pos.len() < acc.desc.len()
            && (self.lo.is_some() || self.hi.is_some())
    }

    /// The seek probe of the combination's first entry, in the walk's
    /// direction; `None` to start at that end of the index.
    fn probe(&self, acc: &crate::xplan::IdxAccess) -> Option<AVec<btree::KeyPart>> {
        let k = self.prefix.len();
        let desc = acc.desc.as_slice().get(k).is_some_and(|o| o.desc);
        // The value the walk starts at, and whether its own entries
        // belong to it.
        let start = if let Some(want) = self.nulls {
            (want || desc == self.back).then_some((&OwnedValue::Null, want))
        } else if !self.on_key(acc) {
            None
        } else if desc != self.back {
            self.hi.as_ref().map(|(v, incl)| (v, *incl))
        } else {
            self.lo.as_ref().map(|(v, incl)| (v, *incl))
        };
        if self.prefix.is_empty() && start.is_none() {
            return None;
        }
        let mut probe: AVec<btree::KeyPart> = AVec::new();
        for v in self.prefix.iter().chain(start.map(|(v, _)| v)) {
            probe.push(btree::KeyPart::Val(v.clone()));
        }
        // From before the first entry equal to these values, or after
        // the last: backwards, or past a value left out.
        let after = start.is_none_or(|(_, incl)| incl) == self.back;
        while probe.len() < acc.desc.len() + 1 {
            probe.push(if after {
                btree::KeyPart::Max
            } else {
                btree::KeyPart::Min
            });
        }
        Some(probe)
    }
}

impl<'c, S: Storage> Statement<'c, S> {
    /// The rows source `sp` reads through its access path, against
    /// `row` (the enclosing row, or the combination so far for a
    /// lateral path), in the path's order (v0.16, `expr_index`).
    pub(super) async fn access_rows(
        &mut self,
        sp: &SourcePlan,
        acc: &crate::xplan::IdxAccess,
        row: &RowData,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        // A LIKE optimisation range (#59): read as TEXT, then as BLOB.
        if let Some((text, blob, blob_first)) = like_passes(acc, self.conn.pager.text_enc()) {
            let a = alloc::boxed::Box::pin(self.access_rows(sp, &text, row)).await?;
            let Some(blob) = blob else {
                return Ok(a);
            };
            let b = alloc::boxed::Box::pin(self.access_rows(sp, &blob, row)).await?;
            let (mut first, second) = if blob_first { (b, a) } else { (a, b) };
            for r in second {
                first.push(r);
            }
            return Ok(first);
        }
        let mut out = AVec::new();
        // A table of another database (v0.17, `attach`): read through
        // its own pager, once the plan is checked to be still current.
        #[cfg(feature = "attach")]
        let db = self.conn.src_db(sp);
        #[cfg(feature = "attach")]
        if db != 0 {
            self.conn.check_src(db, sp.root, sp.ncols, acc.root)?;
        }
        #[cfg(not(feature = "attach"))]
        let db = 0u8;
        // A MULTI-INDEX OR loop (v0.17, `planner`): each branch's
        // rows in turn, a row at the first branch it satisfies.
        #[cfg(feature = "planner")]
        if let Some(o) = acc.or.as_deref() {
            return alloc::boxed::Box::pin(self.or_rows(sp, o, row)).await;
        }
        // The min() / max() early-out (v0.17, `planner`): the
        // first row in the path's order that passes the WHERE clause.
        #[cfg(feature = "planner")]
        if let Some(f) = acc.first.as_deref() {
            let mut a = acc.clone();
            a.first = None;
            // (Read no further than that row, where the path can be.)
            let mut buf = AVec::new();
            let mut walk = alloc::boxed::Box::pin(self.walk_open(sp, &a, row, db)).await?;
            let mut rows = match walk {
                Some(_) => AVec::new(),
                None => alloc::boxed::Box::pin(self.access_rows(sp, &a, row)).await?,
            }
            .into_iter();
            loop {
                let next = match &mut walk {
                    Some(w) => {
                        alloc::boxed::Box::pin(self.walk_next(sp, &a, w, db, &mut buf)).await?
                    }
                    None => rows.next(),
                };
                let Some((vals, rowid)) = next else { break };
                let r = placed(row, f.1, f.2, vals.as_slice(), rowid);
                let v = self.eval_row_sub(&f.0, &r).await?;
                if crate::query::truthy(&v) == Some(true) {
                    out.push((vals, rowid));
                    break;
                }
            }
            return Ok(out);
        }
        // An automatic index (v0.17, `planner`), probed once: the
        // executors keep its sorted rows instead (`session::join`).
        #[cfg(feature = "planner")]
        if let Some(ai) = acc.auto.as_deref() {
            let rows = alloc::boxed::Box::pin(self.auto_rows(sp, ai, &RowData::empty())).await?;
            let mut none = AVec::new();
            return alloc::boxed::Box::pin(self.auto_lookup(ai, &rows, 0, &mut none, row)).await;
        }
        // The rowid B-tree walked over a range (v0.16 review fix):
        // its rows as the walk meets them, not re-sought by rowid.
        if acc.root == 0 && acc.eq.is_empty() {
            let (Some(lo), Some(hi)) = (
                self.bound_val(&acc.lo, row).await?,
                self.bound_val(&acc.hi, row).await?,
            ) else {
                return Ok(out);
            };
            let Some((lo_r, hi_r)) = rowid_span(&lo, &hi) else {
                return Ok(out);
            };
            let mut cur = match lo_r {
                Some(m) => btree::ScanCursor::from_rowid(sp.root, m),
                None => btree::ScanCursor::new(sp.root),
            };
            let mut buf = AVec::new();
            while let Some(r) = on_db!(self, db, |p| cur.next_row_into(p, &mut buf)) {
                if hi_r.is_some_and(|h| r > h) {
                    break;
                }
                out.push((source_row::<S::Error>(sp, r, buf.as_slice())?, Some(r)));
            }
            if acc.reverse {
                out.as_mut_slice().reverse();
            }
            return Ok(out);
        }
        // A covering index (v0.16 review fix): the rows come from its
        // entries — the key columns the query reads, every other
        // column NULL — with no table lookup.
        if let Some(cover) = &acc.cover {
            let mut ents: AVec<AVec<OwnedValue>> = AVec::new();
            let rowids = self
                .access_walk(sp.root, acc, row, db, Some(&mut ents), None)
                .await?;
            for (rowid, e) in rowids.iter().zip(ents.iter()) {
                let vals = cover_row(sp, cover.as_slice(), e.as_slice(), *rowid);
                out.push((vals, Some(*rowid)));
            }
            return Ok(out);
        }
        // A rowid equality probe keeps each row's payload from the seek
        // that found it (`access_walk`), instead of seeking it again.
        let mut pays: AVec<AVec<u8>> = AVec::new();
        let rowids = self
            .access_walk(sp.root, acc, row, db, None, Some(&mut pays))
            .await?;
        if acc.root == 0 && !acc.eq.is_empty() {
            for (rowid, p) in rowids.iter().zip(pays.iter()) {
                out.push((
                    source_row::<S::Error>(sp, *rowid, p.as_slice())?,
                    Some(*rowid),
                ));
            }
            return Ok(out);
        }
        for rowid in rowids.iter() {
            if let Some(p) = on_db!(self, db, |p| btree::seek_rowid(p, sp.root, *rowid)) {
                out.push((
                    source_row::<S::Error>(sp, *rowid, p.as_slice())?,
                    Some(*rowid),
                ));
            }
        }
        Ok(out)
    }

    /// The rows of a MULTI-INDEX OR loop (v0.17, `planner`): per
    /// branch, the rows its path finds that satisfy its condition and
    /// no earlier branch's — each row once, at the first branch it
    /// satisfies, as the pin's RowSet test leaves them (the WHERE
    /// clause is still checked on every row).
    #[cfg(feature = "planner")]
    async fn or_rows(
        &mut self,
        sp: &SourcePlan,
        o: &crate::xmulti::OrAccess,
        row: &RowData,
    ) -> Result<AVec<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        let mut out = AVec::new();
        for (k, sub) in o.subs.iter().enumerate() {
            let rows = match &sub.acc {
                Some(a) => alloc::boxed::Box::pin(self.access_rows(sp, a, row)).await?,
                None => self.scan_source(sp).await?,
            };
            'rows: for (vals, rowid) in rows {
                let r = placed(row, o.base, o.src, vals.as_slice(), rowid);
                let v = self.eval_row_sub(&sub.cond, &r).await?;
                if crate::query::truthy(&v) != Some(true) {
                    continue;
                }
                for prev in o.subs.as_slice().get(..k).unwrap_or(&[]).iter() {
                    let v = self.eval_row_sub(&prev.cond, &r).await?;
                    if crate::query::truthy(&v) == Some(true) {
                        continue 'rows;
                    }
                }
                out.push((vals, rowid));
            }
        }
        Ok(out)
    }

    /// One probe set's values, converted and (for IN) sorted and
    /// deduplicated under `coll`; NULLs dropped unless `IS`.
    async fn probe_vals(
        &mut self,
        p: &crate::xplan::Probe,
        key: crate::record::KeyOrder,
        reverse: bool,
        row: &RowData,
    ) -> Result<AVec<OwnedValue>, S::Error> {
        let coll = key.coll;
        let mut vals: AVec<OwnedValue> = AVec::new();
        for e in p.vals.iter() {
            let v = crate::query::probe_value(self.eval_row_sub(e, row).await?, p.aff);
            if matches!(v, OwnedValue::Null) && !p.is {
                continue;
            }
            vals.push(v);
        }
        // An IN subquery (v0.16 review fix): its values, computed
        // once per statement when uncorrelated (`sub_value_for`).
        if let Some(e) = &p.sub {
            let mut kinds: AVec<crate::query::SubKind<'_>> = AVec::new();
            crate::query::collect_subs(e, &mut kinds);
            for k in kinds.iter() {
                #[cfg(feature = "planner")]
                {
                    self.dest = super::DEST_PROBE;
                }
                let v = self.sub_value_for(k, row).await;
                self.dest = 0;
                match v? {
                    crate::query::SubValue::Many(vs, _) => {
                        for v in vs.iter() {
                            let v = crate::query::probe_value(v.clone(), p.aff);
                            if !matches!(v, OwnedValue::Null) {
                                vals.push(v);
                            }
                        }
                    }
                    crate::query::SubValue::One(v, _) => {
                        let v = crate::query::probe_value(v, p.aff);
                        if !matches!(v, OwnedValue::Null) {
                            vals.push(v);
                        }
                    }
                    crate::query::SubValue::Fail(kind) => return Err(Error::Schema { kind }),
                }
            }
        }
        if p.is_in {
            let enc = self.conn.pager.text_enc();
            crate::arena::sort_by(vals.as_mut_slice(), &mut |a, b| {
                crate::record::compare_coll_in(&a.as_value(), &b.as_value(), coll, enc)
            });
            let mut d: AVec<OwnedValue> = AVec::new();
            for v in vals.iter() {
                let dup = d.as_slice().last().is_some_and(|l| {
                    crate::record::compare_coll(&l.as_value(), &v.as_value(), coll)
                        == core::cmp::Ordering::Equal
                });
                if !dup {
                    d.push(v.clone());
                }
            }
            vals = d;
        }
        // The pin walks an IN list in its key column's order (a
        // DESC column: largest first), backwards for a reverse scan.
        if reverse != key.desc {
            vals.as_mut_slice().reverse();
        }
        Ok(vals)
    }

    /// A range bound's value, converted; `None` for NULL (no row
    /// compares with it).
    async fn bound_val(
        &mut self,
        b: &Option<crate::xplan::Bound>,
        row: &RowData,
    ) -> Result<Option<Option<(OwnedValue, bool)>>, S::Error> {
        let Some(b) = b else {
            return Ok(Some(None));
        };
        let v = crate::query::probe_value(self.eval_row_sub(&b.e, row).await?, b.aff);
        if matches!(v, OwnedValue::Null) {
            return Ok(None);
        }
        Ok(Some(Some((v, b.incl))))
    }

    /// The rowids an access path finds, in its order (v0.16).
    pub(super) async fn access_rowids(
        &mut self,
        table_root: u32,
        acc: &crate::xplan::IdxAccess,
        row: &RowData,
    ) -> Result<AVec<i64>, S::Error> {
        self.access_walk(table_root, acc, row, 0, None, None).await
    }

    /// `access_rowids`, also keeping each index entry's values in
    /// `ents` (in step with the rowids) when given; the B-trees are
    /// database `db`'s (`Connection::src_db`, v0.17).
    async fn access_walk(
        &mut self,
        table_root: u32,
        acc: &crate::xplan::IdxAccess,
        row: &RowData,
        db: u8,
        mut ents: Option<&mut AVec<AVec<OwnedValue>>>,
        mut pays: Option<&mut AVec<AVec<u8>>>,
    ) -> Result<AVec<i64>, S::Error> {
        if let Some((text, blob, blob_first)) = like_passes(acc, self.conn.pager.text_enc()) {
            let Some(blob) = blob else {
                return alloc::boxed::Box::pin(
                    self.access_walk(table_root, &text, row, db, ents, pays),
                )
                .await;
            };
            let mut e2: AVec<AVec<OwnedValue>> = AVec::new();
            let mut p2: AVec<AVec<u8>> = AVec::new();
            let (a, b) = if blob_first {
                (&blob, &text)
            } else {
                (&text, &blob)
            };
            let mut first = alloc::boxed::Box::pin(self.access_walk(
                table_root,
                a,
                row,
                db,
                ents.as_deref_mut(),
                pays.as_deref_mut(),
            ))
            .await?;
            let second = alloc::boxed::Box::pin(self.access_walk(
                table_root,
                b,
                row,
                db,
                ents.as_ref().map(|_| &mut e2),
                pays.as_ref().map(|_| &mut p2),
            ))
            .await?;
            first.extend_from_slice(second.as_slice());
            if let Some(e) = ents {
                for x in e2 {
                    e.push(x);
                }
            }
            if let Some(p) = pays {
                for x in p2 {
                    p.push(x);
                }
            }
            return Ok(first);
        }
        let mut out: AVec<i64> = AVec::new();
        let (Some(lo), Some(hi)) = (
            self.bound_val(&acc.lo, row).await?,
            self.bound_val(&acc.hi, row).await?,
        ) else {
            return Ok(out);
        };
        // A MULTI-INDEX OR loop of an UPDATE / DELETE (v0.17,
        // `planner`): every branch's rowids (the write sorts them
        // and drops repeats, and checks the WHERE on each row).
        #[cfg(feature = "planner")]
        if let Some(o) = acc.or.as_deref() {
            for sub in o.subs.iter() {
                match &sub.acc {
                    Some(a) => {
                        let found = alloc::boxed::Box::pin(
                            self.access_walk(table_root, a, row, db, None, None),
                        )
                        .await?;
                        out.extend_from_slice(found.as_slice());
                    }
                    None => {
                        let mut cur = btree::ScanCursor::new(table_root);
                        let mut buf = AVec::new();
                        while let Some(r) = on_db!(self, db, |p| cur.next_row_into(p, &mut buf)) {
                            out.push(r);
                        }
                    }
                }
            }
            return Ok(out);
        }
        // A skip-scan (v0.17, `planner`): each distinct value of
        // the skipped leading columns, in key order, probed with the
        // rest (the pin steps over them by seeks; hipp reads the
        // index's entries once to find them).
        #[cfg(feature = "planner")]
        if acc.skip > 0 && acc.root != 0 {
            let mut cur = btree::IndexCursor::new(acc.root, acc.desc.as_slice());
            let mut prefixes: AVec<AVec<OwnedValue>> = AVec::new();
            while let Some(e) = on_db!(self, db, |p| cur.next_entry(p)) {
                let p: AVec<OwnedValue> = e.values.iter().take(acc.skip).cloned().collect();
                let dup = prefixes.as_slice().last().is_some_and(|l| {
                    use crate::record::compare_coll;
                    use core::cmp::Ordering;
                    l.iter().zip(p.iter()).enumerate().all(|(j, (x, y))| {
                        let c = acc
                            .desc
                            .as_slice()
                            .get(j)
                            .map(|o| o.coll)
                            .unwrap_or_default();
                        compare_coll(&x.as_value(), &y.as_value(), c) == Ordering::Equal
                    })
                });
                if !dup {
                    prefixes.push(p);
                }
            }
            if acc.reverse {
                prefixes.as_mut_slice().reverse();
            }
            for p in prefixes.iter() {
                let mut a2 = acc.clone();
                a2.skip = 0;
                let mut eq: AVec<crate::xplan::Probe> = AVec::new();
                for v in p.iter() {
                    let mut vals = AVec::new();
                    vals.push(RExpr::Literal(v.clone()));
                    eq.push(crate::xplan::Probe {
                        vals,
                        is_in: false,
                        sub: None,
                        is: true,
                        aff: None,
                    });
                }
                eq.extend_from_slice(acc.eq.as_slice());
                a2.eq = eq;
                let found = alloc::boxed::Box::pin(self.access_walk(
                    table_root,
                    &a2,
                    row,
                    db,
                    ents.as_deref_mut(),
                    None,
                ))
                .await?;
                out.extend_from_slice(found.as_slice());
            }
            return Ok(out);
        }
        let Some(lists) = self.probe_lists(acc, row).await? else {
            return Ok(out);
        };
        // The rowid B-tree itself.
        if acc.root == 0 {
            if let Some(vals) = lists.as_slice().first() {
                for v in vals.iter() {
                    if let Some(r) = rowid_eq(v)
                        && let Some(p) = on_db!(self, db, |p| btree::seek_rowid(p, table_root, r))
                    {
                        out.push(r);
                        if let Some(ps) = pays.as_deref_mut() {
                            ps.push(p);
                        }
                    }
                }
                return Ok(out);
            }
            let Some((lo_r, hi_r)) = rowid_span(&lo, &hi) else {
                return Ok(out);
            };
            let mut cur = match lo_r {
                Some(m) => btree::ScanCursor::from_rowid(table_root, m),
                None => btree::ScanCursor::new(table_root),
            };
            let mut buf = AVec::new();
            while let Some(r) = on_db!(self, db, |p| cur.next_row_into(p, &mut buf)) {
                if hi_r.is_some_and(|h| r > h) {
                    break;
                }
                out.push(r);
            }
            if acc.reverse {
                out.as_mut_slice().reverse();
            }
            return Ok(out);
        }
        // An index: walk each combination of the equality values.
        let mut w = index_walk(acc, (lo, hi), lists, false);
        loop {
            let mut found: AVec<i64> = AVec::new();
            let ents_from = ents.as_deref().map_or(0, |es| es.len());
            let mut nulls: AVec<bool> = AVec::new();
            while let Some((vals, rowid)) = self.walk_entry(acc, &mut w, db).await? {
                found.push(rowid);
                if let Some((f, _)) = acc.bignull {
                    nulls.push(matches!(vals.as_slice().get(f), Some(OwnedValue::Null)));
                }
                if let Some(es) = ents.as_deref_mut() {
                    es.push(vals);
                }
            }
            if acc.reverse {
                found.as_mut_slice().reverse();
                nulls.as_mut_slice().reverse();
                if let Some(tail) = ents
                    .as_deref_mut()
                    .and_then(|es| es.as_mut_slice().get_mut(ents_from..))
                {
                    tail.reverse();
                }
            }
            // The pin's WHERE_BIGNULL_SORT: its second pass reads the
            // NULL keys, put where the ORDER BY wants them.
            if let Some((_, first)) = acc.bignull {
                let order = |want_null: bool| {
                    nulls
                        .iter()
                        .enumerate()
                        .filter(move |(_, n)| **n == want_null)
                        .map(|(i, _)| i)
                };
                let mut perm: AVec<usize> = AVec::new();
                for i in order(first).chain(order(!first)) {
                    perm.push(i);
                }
                let mut f2: AVec<i64> = AVec::new();
                for i in perm.iter() {
                    if let Some(r) = found.as_slice().get(*i) {
                        f2.push(*r);
                    }
                }
                found = f2;
                if let Some(es) = ents.as_deref_mut() {
                    let mut moved: AVec<AVec<OwnedValue>> = AVec::new();
                    for i in perm.iter() {
                        if let Some(e) = es.as_mut_slice().get_mut(ents_from + *i) {
                            moved.push(core::mem::take(e));
                        }
                    }
                    es.truncate(ents_from);
                    for e in moved.as_mut_slice() {
                        es.push(core::mem::take(e));
                    }
                }
            }
            out.extend_from_slice(found.as_slice());
            if !w.advance(acc) {
                return Ok(out);
            }
        }
    }

    /// The next entry of the walk's combination: its values and rowid.
    async fn walk_entry(
        &mut self,
        acc: &crate::xplan::IdxAccess,
        w: &mut IndexWalk,
        db: u8,
    ) -> Result<Option<(AVec<OwnedValue>, i64)>, S::Error> {
        if w.rowids.0 == Rb::Empty || w.rowids.1 == Rb::Empty {
            return Ok(None);
        }
        let mut cur = match w.cur.take() {
            Some(c) => c,
            None => {
                w.prefix.clear();
                for (l, p) in w.lists.iter().zip(w.pos.iter()) {
                    if let Some(v) = l.as_slice().get(*p) {
                        w.prefix.push(v.clone());
                    }
                }
                let desc = acc.desc.as_slice();
                let mut c = match w.probe(acc) {
                    None => btree::IndexCursor::new(acc.root, desc),
                    Some(probe) => on_db!(self, db, |p| btree::IndexCursor::seek(
                        p,
                        acc.root,
                        desc,
                        probe.as_slice()
                    )),
                };
                if w.back {
                    c.turn_back();
                }
                c
            }
        };
        let enc = self.conn.pager.text_enc();
        while let Some(e) = on_db!(self, db, |p| cur.next_entry(p)) {
            let rowid = e.rowid::<S::Error>()?;
            match w.takes(acc, e.values.as_slice(), rowid, enc) {
                Some(true) => {
                    w.cur = Some(cur);
                    return Ok(Some((e.values, rowid)));
                }
                Some(false) => {}
                None => break,
            }
        }
        Ok(None)
    }

    /// Opens access path `acc` of source `sp`, against `row`, to be read
    /// a row at a time (`walk_next`); `None` for the paths whose rows
    /// are computed together (`access_rows`).
    pub(super) async fn walk_open(
        &mut self,
        sp: &SourcePlan,
        acc: &crate::xplan::IdxAccess,
        row: &RowData,
        db: u8,
    ) -> Result<Option<Walk>, S::Error> {
        #[cfg(feature = "planner")]
        if acc.or.is_some() || acc.auto.is_some() || acc.first.is_some() || acc.skip > 0 {
            return Ok(None);
        }
        if acc
            .bignull
            .is_some_and(|(f, _)| f != acc.eq.len() || f >= acc.desc.len())
            || acc.lo.as_ref().is_some_and(|b| b.like)
            || (acc.root == 0 && !acc.eq.is_empty())
        {
            return Ok(None);
        }
        // (A WITHOUT ROWID table's rows are numbered as they are read, so
        // they are read in one order, and turned round after.)
        #[cfg(feature = "without_rowid")]
        if acc.reverse && self.is_clustered(sp, db)? {
            return Ok(None);
        }
        let (Some(lo), Some(hi)) = (
            self.bound_val(&acc.lo, row).await?,
            self.bound_val(&acc.hi, row).await?,
        ) else {
            return Ok(Some(Walk::Empty));
        };
        if acc.root == 0 {
            let Some((lo, hi)) = rowid_span(&lo, &hi) else {
                return Ok(Some(Walk::Empty));
            };
            return Ok(Some(if acc.reverse {
                let max = hi.unwrap_or(i64::MAX);
                Walk::Down(
                    on_db!(self, db, |p| btree::BackCursor::new(p, sp.root, max)),
                    lo,
                )
            } else {
                Walk::Up(
                    match lo {
                        Some(m) => btree::ScanCursor::from_rowid(sp.root, m),
                        None => btree::ScanCursor::new(sp.root),
                    },
                    hi,
                )
            }));
        }
        let Some(lists) = self.probe_lists(acc, row).await? else {
            return Ok(Some(Walk::Empty));
        };
        let mut w = index_walk(acc, (lo, hi), lists, acc.reverse);
        // (A range on that column leaves no NULL.)
        if !w.on_key(acc) {
            w.nulls = acc.bignull.map(|(_, first)| first);
        }
        Ok(Some(Walk::Index(alloc::boxed::Box::new(w))))
    }

    /// The next row of `w`, which `walk_open` opened for `sp` and `acc`.
    pub(super) async fn walk_next(
        &mut self,
        sp: &SourcePlan,
        acc: &crate::xplan::IdxAccess,
        w: &mut Walk,
        db: u8,
        buf: &mut AVec<u8>,
    ) -> Result<Option<(AVec<OwnedValue>, Option<i64>)>, S::Error> {
        let rowid = match w {
            Walk::Empty => None,
            Walk::Up(cur, hi) => on_db!(self, db, |p| cur.next_row_into(p, buf))
                .filter(|r| hi.is_none_or(|h| *r <= h)),
            Walk::Down(cur, lo) => on_db!(self, db, |p| cur.next_row_into(p, buf))
                .filter(|r| lo.is_none_or(|l| *r >= l)),
            Walk::Index(ix) => loop {
                let Some((vals, rowid)) = self.walk_entry(acc, ix, db).await? else {
                    if ix.advance(acc) {
                        continue;
                    }
                    break None;
                };
                if let Some(cover) = &acc.cover {
                    let vals = cover_row(sp, cover.as_slice(), vals.as_slice(), rowid);
                    return Ok(Some((vals, Some(rowid))));
                }
                if let Some(p) = on_db!(self, db, |p| btree::seek_rowid(p, sp.root, rowid)) {
                    *buf = p;
                    break Some(rowid);
                }
            },
        };
        let Some(rowid) = rowid else {
            *w = Walk::Empty;
            return Ok(None);
        };
        let vals = source_row::<S::Error>(sp, rowid, buf.as_slice())?;
        Ok(Some((vals, Some(rowid))))
    }

    /// Whether `sp`, of database `db`, is a WITHOUT ROWID table.
    #[cfg(feature = "without_rowid")]
    fn is_clustered(&mut self, sp: &SourcePlan, db: u8) -> Result<bool, S::Error> {
        #[cfg(feature = "attach")]
        return Ok(match self.conn.pager_of(db)? {
            Pg::Db(p) => p.wr.table_of(sp.root).is_some(),
            Pg::Temp(p) => p.wr.table_of(sp.root).is_some(),
        });
        #[cfg(not(feature = "attach"))]
        {
            let _ = db;
            Ok(self.conn.pager.wr.table_of(sp.root).is_some())
        }
    }

    /// The equality value lists of `acc`, one per probed column; `None`
    /// when one is empty (no row matches).
    async fn probe_lists(
        &mut self,
        acc: &crate::xplan::IdxAccess,
        row: &RowData,
    ) -> Result<Option<AVec<AVec<OwnedValue>>>, S::Error> {
        let mut lists: AVec<AVec<OwnedValue>> = AVec::new();
        for (j, p) in acc.eq.iter().enumerate() {
            let key = acc.desc.as_slice().get(j).copied().unwrap_or_default();
            let v = self.probe_vals(p, key, acc.reverse, row).await?;
            if v.is_empty() {
                return Ok(None);
            }
            lists.push(v);
        }
        Ok(Some(lists))
    }
}

/// A walk of `acc`'s index over the range `(lo, hi)` and the equality
/// values `lists`, positioned on their first combination.
fn index_walk(
    acc: &crate::xplan::IdxAccess,
    (lo, hi): (End, End),
    lists: AVec<AVec<OwnedValue>>,
    back: bool,
) -> IndexWalk {
    let nk = acc.desc.len();
    let rowid_vals = lists.as_slice().get(nk).map(|vals| {
        let mut v = AVec::new();
        for x in vals.iter() {
            if let Some(r) = rowid_eq(x) {
                v.push(r);
            }
        }
        v
    });
    let end = |b: &Option<(OwnedValue, bool)>, lower: bool| match b {
        Some((v, incl)) if acc.range_rowid => rowid_bound(v, lower, *incl),
        _ => Rb::All,
    };
    let rowids = (end(&lo, true), end(&hi, false));
    let mut pos: AVec<usize> = AVec::new();
    for _ in 0..lists.len().min(nk) {
        pos.push(0);
    }
    IndexWalk {
        lo,
        hi,
        lists,
        rowid_vals,
        rowids,
        back,
        nulls: None,
        pos,
        prefix: AVec::new(),
        cur: None,
    }
}

/// The row a covering index's entry `ent` holds: the key columns the
/// query reads, every other column NULL.
fn cover_row(
    sp: &SourcePlan,
    cover: &[Option<usize>],
    ent: &[OwnedValue],
    rowid: i64,
) -> AVec<OwnedValue> {
    let mut rec: AVec<OwnedValue> = AVec::new();
    for _ in 0..sp.ncols {
        rec.push(OwnedValue::Null);
    }
    for (c, v) in cover.iter().zip(ent.iter()) {
        if let Some(c) = c
            && let Some(slot) = rec.as_mut_slice().get_mut(*c)
        {
            *slot = v.clone();
        }
    }
    crate::rules::eval_vals(sp.rowid_alias, sp.affs.as_slice(), rec, rowid)
}

/// The connection whose catalog holds a FROM source's table (v0.17,
/// `expr_index`): the statement's own, an attached database's, or —
/// for a TEMP table read by a main statement — the TEMP database's
/// (`Connection::owner`). The access and join planners ask it for
/// the table's indexes and statistics, so a table of another database
/// is planned as a table of main is.
pub(super) enum Own<'a, S: Storage> {
    Db(&'a Connection<S>),
    #[cfg(feature = "attach")]
    Temp(&'a Connection<crate::storage::MemStorage>),
}

impl<S: Storage> Clone for Own<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Storage> Copy for Own<'_, S> {}

impl<'a, S: Storage> Own<'a, S> {
    /// The table whose B-tree is rooted at `root`.
    pub(super) fn table(self, root: u32) -> Option<&'a crate::schema::TableDef> {
        let cat = match self {
            Own::Db(c) => &c.catalog,
            #[cfg(feature = "attach")]
            Own::Temp(c) => &c.catalog,
        };
        cat.tables.iter().find(|t| t.root == root)
    }

    /// `Connection::table_models` there.
    pub(super) fn table_models(
        self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        s: &crate::xplan::Src,
    ) -> (i32, AVec<crate::xplan::IdxModel>) {
        match self {
            Own::Db(c) => c.table_models(arena, t, s),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c.table_models(arena, t, s),
        }
    }

    /// `Connection::not_null_cols` there.
    pub(super) fn not_null_cols(self, t: &crate::schema::TableDef) -> AVec<bool> {
        match self {
            Own::Db(c) => c.not_null_cols(t),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c.not_null_cols(t),
        }
    }

    /// `Connection::hint_solvable` there.
    pub(super) fn hint_solvable(
        self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        hint: crate::query::Hint,
        s: &crate::xplan::Src,
        conj: &[&RExpr],
    ) -> Result<(), S::Error> {
        match self {
            Own::Db(c) => c.hint_solvable(arena, t, hint, s, conj),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c
                .hint_solvable(arena, t, hint, s, conj)
                .map_err(super::temp::mem_err),
        }
    }

    /// `Connection::table_rows` there (`sqlite_stat1`).
    #[cfg(feature = "planner")]
    pub(super) fn table_rows(self, t: &crate::schema::TableDef) -> i32 {
        match self {
            Own::Db(c) => c.table_rows(t),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c.table_rows(t),
        }
    }

    /// `Connection::table_has_stat` there.
    #[cfg(feature = "planner")]
    pub(super) fn table_has_stat(self, t: &crate::schema::TableDef) -> bool {
        match self {
            Own::Db(c) => c.table_has_stat(t),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c.table_has_stat(t),
        }
    }

    /// `Connection::auto_candidate` there.
    #[cfg(feature = "planner")]
    pub(super) fn auto_candidate(self, t: &crate::schema::TableDef, col: usize) -> bool {
        match self {
            Own::Db(c) => c.auto_candidate(t, col),
            #[cfg(feature = "attach")]
            Own::Temp(c) => c.auto_candidate(t, col),
        }
    }
}

#[cfg(not(feature = "attach"))]
impl<S: Storage> Connection<S> {
    /// The connection whose catalog holds source `sp`'s table (`Own`;
    /// without `attach`, a TEMP table's is never planned).
    pub(super) fn owner(&self, sp: &SourcePlan) -> Option<Own<'_, S>> {
        (!sp.temp).then_some(Own::Db(self))
    }
}

// -------------------------------------------------------- planning

/// What the access planner reads of one query core (v0.16).
pub(super) struct CoreInfo<'x> {
    pub items: &'x [RExpr],
    pub filter: Option<&'x RExpr>,
    pub group_by: &'x [RExpr],
    pub having: Option<&'x RExpr>,
    pub order_by: &'x [(RExpr, crate::sql::SortOrder)],
    pub has_agg: bool,
    pub distinct: bool,
    pub limit: Option<&'x RExpr>,
    /// The core's own ORDER BY when `order_by` holds another key
    /// the loop should deliver (a window core's last window class):
    /// its columns are still read (v0.16 review fix: an index was
    /// taken as covering without them).
    pub also_reads: &'x [(RExpr, crate::sql::SortOrder)],
}

/// Whether any expression of the core reads column slot `slot`.
/// Mark each expression index of `models` (source `s` of a SELECT
/// core) that the statement reads only through its expressions and
/// key columns (`IdxModel::xcover`, the pin's `WHERE_EXPRIDX`; v0.17
/// review fix).
#[cfg(feature = "planner")]
pub(super) fn mark_xcover(
    models: &mut [crate::xplan::IdxModel],
    s: &crate::xplan::Src,
    info: &CoreInfo<'_>,
    sources: &[SourcePlan],
) {
    let band = crate::query::RefRange {
        w: (s.base, s.base + s.ncols),
        s: (s.src, s.src + 1),
    };
    let sub = sources.iter().any(|sp| {
        sp.derived
            .as_ref()
            .is_some_and(|d| crate::query::plan_refs_range(d, &band))
    });
    for m in models.iter_mut() {
        if sub
            || !m
                .keys
                .iter()
                .any(|k| matches!(k, crate::xplan::IdxKey::Expr(_)))
        {
            continue;
        }
        let f = |e: &RExpr| m.reads_uncovered(e, s);
        // (An aggregate query's bare key expressions: `bare_expr`.)
        let agg = info.has_agg || !info.group_by.is_empty();
        let bare = |e: &RExpr| agg && m.bare_expr(e);
        let uncovered = info.items.iter().any(|e| f(e) || bare(e))
            || info.order_by.iter().any(|(e, _)| bare(e))
            || info.filter.is_some_and(f)
            || info.group_by.iter().any(f)
            || info.having.is_some_and(f)
            || info.order_by.iter().any(|(e, _)| f(e))
            || info.also_reads.iter().any(|(e, _)| f(e))
            || sources.iter().any(|sp| sp.on.as_ref().is_some_and(f));
        m.xcover = !uncovered;
    }
}

/// The pin's `sqlite3ExprColUsed` (v0.17 review fix): reading a
/// generated column of `t` marks every column read, so only an index
/// holding every column but the rowid alias covers the statement
/// (the pin's `isCovering`).
pub(super) fn gen_reads(t: &crate::schema::TableDef, needed: &mut [bool]) {
    if needed
        .iter()
        .zip(t.columns.iter())
        .any(|(n, c)| *n && c.gen_expr.is_some())
    {
        needed.fill(true);
        if let Some(n) = t.rowid_alias.and_then(|r| needed.get_mut(r)) {
            *n = false;
        }
    }
}

pub(super) fn core_reads(info: &CoreInfo<'_>, sources: &[SourcePlan], slot: usize) -> bool {
    let r = crate::query::RefRange {
        w: (slot, slot.saturating_add(1)),
        s: (0, 0),
    };
    let f = |e: &RExpr| crate::query::expr_refs_range(e, &r);
    info.items.iter().any(f)
        || info.filter.is_some_and(f)
        || info.group_by.iter().any(f)
        || info.having.is_some_and(f)
        || info.order_by.iter().any(|(e, _)| f(e))
        || info.also_reads.iter().any(|(e, _)| f(e))
        || sources.iter().any(|s| {
            s.on.as_ref().is_some_and(f)
                // A table-valued source's arguments (v0.16 review
                // fix: they live in its placeholder plan). A FROM
                // subquery reads none of its reader's columns: its own
                // slots may share their numbers (v0.17).
                || (args_plan(s)
                    && s.derived
                        .as_ref()
                        .is_some_and(|d| crate::query::plan_refs_range(d, &r)))
        })
}

/// Whether source `s`'s derived plan is a table-valued function's or
/// virtual table's placeholder, whose expressions are its arguments
/// over the reader's row.
fn args_plan(s: &SourcePlan) -> bool {
    #[cfg(not(any(feature = "json", feature = "vtab")))]
    let _ = s;
    #[cfg(any(feature = "json", feature = "vtab"))]
    if s.tvf != 0 {
        return true;
    }
    #[cfg(feature = "vtab")]
    if s.vt.is_some() {
        return true;
    }
    false
}

impl<S: Storage> Connection<S> {
    /// The planner's view of table `t` read as source `s` (v0.16):
    /// its width and its usable indexes, newest first (the pin's
    /// `pIndex` order). An index hipp cannot compute is left out.
    pub(super) fn table_models(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        s: &crate::xplan::Src,
    ) -> (i32, AVec<crate::xplan::IdxModel>) {
        use crate::xplan::{IdxKey, IdxModel, log_est, sz_est};
        let ca = &self.catalog_arena;
        let mut szs: AVec<u32> = AVec::new();
        for c in t.columns.iter() {
            szs.push(sz_est(handle_bytes(ca, c.decl), c.affinity));
        }
        let wt: u32 = szs.iter().sum::<u32>() + u32::from(t.rowid_alias.is_none());
        let width = log_est(u64::from(wt) * 4);
        let ixs = self.catalog.index_list(ca, handle_bytes(ca, t.name));
        let mut out = AVec::new();
        for ix in ixs.iter() {
            if ix.opaque {
                continue;
            }
            let Ok(ext) = self.index_ext(arena, t, ix) else {
                continue;
            };
            let shift = |e: &RExpr| {
                let mut e = e.clone();
                crate::query::shift_expr(&mut e, (0, 0), (s.base, s.src));
                e
            };
            let mut keys = AVec::new();
            let mut desc = AVec::new();
            // The rowid's width; a WITHOUT ROWID table's entries end
            // with columns instead (below).
            let mut wi: u32 = u32::from(t.has_rowid());
            for (k, c) in ix.columns.iter().enumerate() {
                let e = ext
                    .as_ref()
                    .and_then(|x| x.exprs.as_slice().get(k))
                    .and_then(|e| e.as_ref());
                keys.push(match (e, c.col) {
                    (Some(e), _) => {
                        wi += 1;
                        IdxKey::Expr(shift(e))
                    }
                    (None, Some(col)) => {
                        wi += szs.as_slice().get(col).copied().unwrap_or(1);
                        IdxKey::Col(col)
                    }
                    (None, None) => {
                        wi += 1;
                        IdxKey::Rowid
                    }
                });
                desc.push(crate::record::KeyOrder {
                    desc: c.desc,
                    coll: c.coll,
                });
            }
            // A WITHOUT ROWID table (v0.16): the clustered index holds
            // every stored column, a secondary index the key columns
            // it lacks (`crate::wr`).
            #[allow(unused_mut)]
            let mut suffix = AVec::new();
            #[allow(unused_mut)]
            let mut covers_all = false;
            // A UNIQUE constraint's index (see `IdxModel::suffix_covers`).
            let auto = ix.origin == crate::schema::IndexOrigin::Auto;
            #[cfg(feature = "without_rowid")]
            if !t.has_rowid() {
                if ix.clustered {
                    covers_all = true;
                    for (k, c) in t.columns.iter().enumerate() {
                        let virt = c.gen_expr.is_some() && !c.stored;
                        if !virt && !ix.columns.iter().any(|kc| kc.col == Some(k)) {
                            wi += szs.as_slice().get(k).copied().unwrap_or(1);
                        }
                    }
                } else if let Some(pk) = self
                    .catalog
                    .indexes_for(ca, handle_bytes(ca, t.name))
                    .find(|i| i.clustered)
                {
                    for pc in pk.columns.iter() {
                        let held = ix.columns.iter().enumerate().any(|(k, kc)| {
                            !matches!(keys.as_slice().get(k), Some(IdxKey::Expr(_)))
                                && kc.col == pc.col
                                && kc.coll == pc.coll
                        });
                        if held {
                            continue;
                        }
                        if let Some(c) = pc.col {
                            wi += szs.as_slice().get(c).copied().unwrap_or(1);
                            suffix.push((
                                IdxKey::Col(c),
                                crate::record::KeyOrder {
                                    desc: pc.desc && !auto,
                                    coll: pc.coll,
                                },
                            ));
                        }
                    }
                }
            }
            // `sqlite_stat1`'s `unordered` / `sz=` / `noskipscan`
            // (v0.17 review fix, `planner`).
            #[cfg(feature = "planner")]
            let opts = self.index_opts(ix);
            #[cfg(feature = "planner")]
            let width = opts.sz.unwrap_or(log_est(u64::from(wi) * 4));
            #[cfg(not(feature = "planner"))]
            let width = log_est(u64::from(wi) * 4);
            out.push(IdxModel {
                root: ix.root,
                unique: ix.unique,
                keys,
                desc,
                pred: ext.as_ref().and_then(|x| x.pred.as_ref()).map(shift),
                width,
                suffix,
                covers_all,
                suffix_covers: !auto,
                #[cfg(feature = "planner")]
                est: self.index_stat(t, ix),
                xcover: false,
                #[cfg(feature = "planner")]
                stat1: self.stat_est(t, ix).is_some(),
                #[cfg(feature = "planner")]
                unordered: opts.unordered,
                #[cfg(feature = "planner")]
                noskip: opts.noskip,
            });
        }
        (width, out)
    }

    /// Choose each table source's access path in one query core
    /// (v0.16, `expr_index`; see `xplan`). `offsets` / `first_src`
    /// place the core's sources in the query row, after the
    /// enclosing scopes' `outer` slots and rowid sources.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_accesses(
        &self,
        arena: &Arena,
        sources: &mut [SourcePlan],
        offsets: &[usize],
        first_src: usize,
        outer: (usize, usize),
        info: &CoreInfo<'_>,
    ) -> Result<(), S::Error> {
        use crate::xplan::conjuncts;
        self.hint_checks(arena, sources, offsets, first_src, info.filter)?;
        let mut wconj: AVec<&RExpr> = AVec::new();
        if let Some(f) = info.filter {
            conjuncts(f, &mut wconj);
        }
        // RIGHT / FULL joins emit each right row's no-match: every
        // source keeps its whole table.
        if sources.iter().any(|s| s.kind.pads_left()) {
            #[cfg(feature = "pragma_settings")]
            if self.reads_reversed(info, sources.len()) {
                self.reverse_whole(arena, sources, offsets, first_src);
            }
            return Ok(());
        }
        self.plan_accesses_from(
            arena,
            sources,
            offsets,
            first_src,
            outer,
            info,
            wconj.as_slice(),
        )
    }

    /// `INDEXED BY` a partial index the WHERE (and the source's ON)
    /// does not imply: the pin's "no query solution" (v0.16).
    pub(super) fn hint_checks(
        &self,
        arena: &Arena,
        sources: &[SourcePlan],
        offsets: &[usize],
        first_src: usize,
        filter: Option<&RExpr>,
    ) -> Result<(), S::Error> {
        use crate::xplan::{Src, conjuncts};
        let mut wconj: AVec<&RExpr> = AVec::new();
        if let Some(f) = filter {
            conjuncts(f, &mut wconj);
        }
        #[cfg(feature = "functions")]
        for f in filter
            .into_iter()
            .chain(sources.iter().filter_map(|s| s.on.as_ref()))
        {
            crate::query::commuted_colls::<S::Error>(f)?;
        }
        for (i, sp) in sources.iter().enumerate() {
            if sp.hint == crate::query::Hint::Any {
                continue;
            }
            let Some(o) = self.owner(sp) else { continue };
            let (Some(t), Some(&base)) = (o.table(sp.root), offsets.get(i)) else {
                continue;
            };
            let s = Src {
                base,
                ncols: sp.ncols,
                src: first_src + i,
                rowid_alias: sp.rowid_alias,
            };
            let mut conj: AVec<&RExpr> = AVec::new();
            if i == 0 || !sp.kind.pads_right() {
                conj.extend_from_slice(wconj.as_slice());
            } else if filter.is_some_and(|f| s.null_rejects(f)) {
                // A WHERE term no NULL-extended row passes makes the
                // LEFT JOIN an inner join, as the pin simplifies it
                // (v0.16 review fix: "no query solution").
                conj.extend_from_slice(wconj.as_slice());
            }
            if let Some(on) = &sp.on {
                conjuncts(on, &mut conj);
            }
            o.hint_solvable(arena, t, sp.hint, &s, conj.as_slice())?;
        }
        Ok(())
    }

    /// `plan_accesses` past its checks: each table source's own best
    /// loop, in FROM order.
    #[allow(clippy::too_many_arguments)]
    fn plan_accesses_from(
        &self,
        arena: &Arena,
        sources: &mut [SourcePlan],
        offsets: &[usize],
        first_src: usize,
        outer: (usize, usize),
        info: &CoreInfo<'_>,
        wconj: &[&RExpr],
    ) -> Result<(), S::Error> {
        use crate::query::{RefRange, expr_refs_range};
        use crate::xplan::{Query, Src, Table, conjuncts, log_est, terms};
        let n = sources.len();
        let core_end = match (offsets.last(), sources.last()) {
            (Some(o), Some(s)) => o + s.ncols,
            _ => return Ok(()),
        };
        let mut plans: AVec<(usize, crate::xplan::IdxAccess)> = AVec::new();
        #[cfg(feature = "explain")]
        let mut naturals: AVec<(usize, (usize, bool))> = AVec::new();
        #[cfg(all(feature = "planner", feature = "explain"))]
        let mut marks: AVec<(usize, u8)> = AVec::new();
        #[cfg(all(feature = "planner", feature = "explain"))]
        let mut no_dup = false;
        for i in 0..n {
            let Some(sp) = sources.get(i) else { break };
            // (A table of another database is planned with its own
            // catalog: `owner`, v0.17.)
            // `PRAGMA reverse_unordered_selects` reads the schema table
            // backwards too.
            #[cfg(feature = "pragma_settings")]
            if sp.root == 1 && sp.derived.is_none() && sp.tvf == 0 && !sp.temp {
                if self.reads_reversed(info, n) {
                    let s = Src {
                        base: 0,
                        ncols: sp.ncols,
                        src: 0,
                        rowid_alias: None,
                    };
                    let tab = Table {
                        width: 0,
                        indexes: &[],
                        wr: false,
                        hint: sp.hint,
                        notnull: &[],
                        #[cfg(feature = "planner")]
                        rows: 0,
                    };
                    plans.push((i, reversed(None, &s, &tab)));
                }
                continue;
            }
            if sp.derived.is_some() || sp.root <= 1 || sp.rec != 0 {
                continue;
            }
            #[cfg(any(feature = "json", feature = "vtab"))]
            if sp.tvf != 0 {
                continue;
            }
            let Some(o) = self.owner(sp) else { continue };
            let Some(t) = o.table(sp.root) else { continue };
            let Some(&base) = offsets.get(i) else { break };
            let s = Src {
                base,
                ncols: sp.ncols,
                src: first_src + i,
                rowid_alias: sp.rowid_alias,
            };
            let null_truth = null_truth();
            #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
            let mut truth: AVec<i32> = AVec::new();
            // (A lone table's, after the pin's constant propagation.)
            #[cfg(feature = "planner")]
            let lone = (n == 1 && sp.on.is_none())
                .then(|| super::join::LoneWhere::new(info.filter, &s, true));
            let mut conj: AVec<&RExpr> = AVec::new();
            #[cfg(feature = "planner")]
            if let Some(l) = &lone {
                for e in l.conj.iter() {
                    conj.push(e);
                }
            }
            if i == 0 || !sp.kind.pads_right() {
                #[cfg(feature = "planner")]
                if lone.is_none() {
                    conj.extend_from_slice(wconj);
                }
                #[cfg(not(feature = "planner"))]
                conj.extend_from_slice(wconj);
                #[cfg(feature = "planner")]
                if let Some(f) = info.filter {
                    crate::xplan::conj_truth(f, &mut truth);
                }
            }
            // (`wconj` is `info.filter`'s terms.)
            #[cfg(feature = "planner")]
            {
                truth.truncate(conj.len());
                while truth.len() < conj.len() {
                    truth.push(1);
                }
            }
            if let Some(on) = &sp.on {
                conjuncts(on, &mut conj);
                #[cfg(feature = "planner")]
                crate::xplan::conj_truth(on, &mut truth);
            }
            let later = RefRange {
                w: (base, core_end),
                s: (s.src, first_src + n),
            };
            let earlier = RefRange {
                w: (outer.0, base),
                s: (outer.1, s.src),
            };
            let avail = |e: &RExpr| -> Option<bool> {
                if expr_refs_range(e, &later)
                    || crate::query::any_scalar(e, &crate::query::ScalarFn::nondeterministic)
                {
                    return None;
                }
                Some(expr_refs_range(e, &earlier))
            };
            // (A lone source's never-NULL columns: `never_null_terms`.)
            let notnull = o.not_null_cols(t);
            if n == 1 {
                never_null_terms(&mut conj, notnull.as_slice(), base, &null_truth);
            }
            #[cfg(feature = "planner")]
            let mut written: AVec<&RExpr> = lone.iter().flat_map(|l| l.written.iter()).collect();
            #[cfg(feature = "planner")]
            if lone.is_some() {
                never_null_terms(&mut written, notnull.as_slice(), base, &null_truth);
                // (The pin folds them before it propagates constants.)
                for (c, w) in conj.as_mut_slice().iter_mut().zip(written.iter()) {
                    if matches!(w, RExpr::Literal(_)) {
                        *c = *w;
                    }
                }
            }
            #[cfg(feature = "planner")]
            let was = lone.as_ref().map_or((&[][..], &[][..]), |l| {
                (written.as_slice(), l.kinds.as_slice())
            });
            #[cfg(feature = "planner")]
            let ts = match &lone {
                Some(l) => l.terms(conj.as_slice(), truth.as_slice(), &s, &avail),
                None => terms(conj.as_slice(), truth.as_slice(), &s, &avail),
            };
            #[cfg(not(feature = "planner"))]
            let ts = terms(conj.as_slice(), truth.as_slice(), &s, &avail);
            // The ORDER BY (or GROUP BY / DISTINCT) the loop may
            // deliver: a lone source only.
            #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
            let (width, mut models) = o.table_models(arena, t, &s);
            // A DISTINCT whose rows are distinct already (the pin's
            // `isDistinctRedundant`): no order to deliver.
            let redundant = n == 1
                && info.distinct
                && !info.has_agg
                && (info.items.iter().any(|e| s.is_rowid(e)) || {
                    #[cfg(feature = "planner")]
                    let r = info.group_by.is_empty()
                        && crate::xplan::redundant(
                            info.items,
                            &s,
                            models.as_slice(),
                            notnull.as_slice(),
                            ts.as_slice(),
                        );
                    #[cfg(not(feature = "planner"))]
                    let r = false;
                    r
                });
            #[cfg(all(feature = "planner", feature = "explain"))]
            {
                no_dup = redundant;
            }
            let mut order: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
            let mut group = false;
            let mut group_by = false;
            // (The pin's `orderByGrp`: the GROUP BY takes the ORDER
            // BY's directions, and a loop delivering it is checked for
            // the ORDER BY too; v0.17 review fix.)
            let obgrp = n == 1 && crate::session::ob_grp(info.group_by, info.order_by);
            if n == 1 {
                if obgrp {
                    group = true;
                    group_by = true;
                    order.extend_from_slice(info.order_by);
                } else if !info.group_by.is_empty() {
                    group = true;
                    group_by = true;
                    for e in info.group_by.iter() {
                        order.push((
                            e.clone(),
                            crate::sql::SortOrder {
                                desc: false,
                                nulls_first: true,
                                coll: crate::query::expr_coll(e).unwrap_or_default(),
                            },
                        ));
                    }
                } else if !info.has_agg && !info.order_by.is_empty() {
                    order.extend_from_slice(info.order_by);
                } else if !info.has_agg && info.distinct && !redundant {
                    group = true;
                    for e in info.items.iter() {
                        order.push((
                            e.clone(),
                            crate::sql::SortOrder {
                                desc: false,
                                nulls_first: true,
                                coll: crate::query::expr_coll(e).unwrap_or_default(),
                            },
                        ));
                    }
                }
            }
            // The pin's min() / max() optimisation (v0.17,
            // `planner`): the loop reads the argument's order.
            #[cfg(feature = "planner")]
            let mm = if n == 1 && info.has_agg && info.having.is_none() {
                let nn = o.not_null_cols(t);
                let nullable = |e: &RExpr| match crate::xplan::strip(e) {
                    RExpr::Column(slot, ..) => !slot
                        .checked_sub(base)
                        .and_then(|c| nn.as_slice().get(c))
                        .copied()
                        .unwrap_or(false),
                    RExpr::Rowid(_) => false,
                    RExpr::Literal(v) => matches!(v, OwnedValue::Null),
                    _ => true,
                };
                crate::xmulti::minmax(
                    info.items,
                    info.order_by,
                    !info.group_by.is_empty(),
                    &nullable,
                )
            } else {
                None
            };
            #[cfg(feature = "planner")]
            if let Some((arg, o)) = mm {
                order.clear();
                order.push((arg.clone(), o));
            }
            let mut needed: AVec<bool> = AVec::new();
            for c in 0..sp.ncols {
                needed.push(core_reads(info, sources, base + c));
            }
            gen_reads(t, needed.as_mut_slice());
            // (An aggregate core or a GROUP BY is planned without its LIMIT.)
            let limit = match info
                .limit
                .filter(|_| !info.has_agg && info.group_by.is_empty())
            {
                Some(RExpr::Literal(OwnedValue::Integer(k))) if *k > 0 => Some(log_est(*k as u64)),
                _ => None,
            };
            #[cfg(feature = "explain")]
            let mut dset: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
            #[cfg(feature = "explain")]
            if n == 1 && info.distinct && !info.has_agg && !info.order_by.is_empty() {
                for e in info.items.iter() {
                    dset.push((
                        e.clone(),
                        crate::sql::SortOrder {
                            desc: false,
                            nulls_first: true,
                            coll: crate::query::expr_coll(e).unwrap_or_default(),
                        },
                    ));
                }
            }
            let q = Query {
                conj: conj.as_slice(),
                truth: truth.as_slice(),
                order: order.as_slice(),
                group,
                group_by,
                obgrp,
                ncols_out: info.items.len(),
                needed: Some(needed.as_slice()),
                cover_scan: true,
                limit,
                distinct: info.distinct,
                #[cfg(feature = "explain")]
                dset: dset.as_slice(),
                #[cfg(feature = "planner")]
                jm: None,
                #[cfg(feature = "planner")]
                start: if n == 1 { self.qloop.get().start() } else { 0 },
                #[cfg(feature = "planner")]
                mm: mm.is_some(),
                #[cfg(feature = "planner")]
                was,
            };
            #[cfg(feature = "planner")]
            mark_xcover(models.as_mut_slice(), &s, info, sources);
            // The pin's `whereShortCut` (#44): a lone source's rowid or
            // UNIQUE index bound by `=` is taken without a cost search,
            // and its index counts as covering only by its columns.
            #[cfg(feature = "planner")]
            let sc = if n == 1 {
                let probe = Table {
                    width,
                    indexes: models.as_slice(),
                    wr: !t.has_rowid(),
                    hint: sp.hint,
                    notnull: notnull.as_slice(),
                    rows: 0,
                };
                crate::xplan::short_cut(&s, &probe, ts.as_slice())
            } else {
                None
            };
            #[cfg(feature = "planner")]
            if let Some((Some(i), _)) = &sc
                && let Some(m) = models.as_mut_slice().get_mut(*i)
            {
                m.xcover = false;
            }
            let tab = Table {
                width,
                indexes: models.as_slice(),
                wr: !t.has_rowid(),
                hint: sp.hint,
                notnull: notnull.as_slice(),
                #[cfg(feature = "planner")]
                rows: o.table_rows(t),
            };
            #[cfg(not(feature = "planner"))]
            let chosen = crate::xplan::choose(&q, &s, &tab, ts.as_slice());
            // v0.17 (`planner`): the pin's loop list, with its
            // MULTI-INDEX OR loops; a min() / max() loop that delivers
            // the argument's order stops at the first row.
            #[cfg(feature = "planner")]
            let chosen = {
                let me = [s];
                let ors = crate::xmulti::or_infos(
                    conj.as_slice(),
                    truth.as_slice(),
                    &s,
                    &|_| true,
                    &avail,
                    &|_| 0,
                    &|t: &crate::xplan::Term| u64::from(t.lateral),
                    &|e| crate::xmulti::expr_indexed(tab.indexes, e),
                );
                // (No IN term for an OR the pin does not rewrite.)
                let ts: AVec<crate::xplan::Term> = ts
                    .iter()
                    .filter(|t| {
                        !crate::xmulti::or_in_term(t, conj.as_slice())
                            || conj.as_slice().get(t.parent).is_some_and(|c| {
                                crate::xmulti::in_kept(t, c, &me, &|_, e| {
                                    crate::xmulti::expr_indexed(tab.indexes, e)
                                })
                            })
                    })
                    .cloned()
                    .collect();
                let mut a = match &sc {
                    Some((ix, picked)) => {
                        crate::xplan::choose_one(&q, &s, &tab, *ix, picked.as_slice())
                    }
                    None => crate::xmulti::choose(
                        &q,
                        &s,
                        &tab,
                        ts.as_slice(),
                        ors.as_slice(),
                        n > 1,
                        &avail,
                    ),
                };
                // (A table read in its own order whose WHERE holds the
                // argument constant, `x IS NULL`, delivers it too.)
                if mm.is_some() && a.is_none() {
                    a = crate::xmulti::natural_access(&q, &s, &tab, ts.as_slice());
                }
                // (A loop probing an IN list on the argument itself
                // delivers no min() / max() order: the pin holds the IN
                // column constant, reads each value's entries forward
                // and folds every row; v0.17 review fix. An IN on an
                // earlier key column keeps the loop's direction.)
                let in_arg = |a: &crate::xplan::IdxAccess| {
                    let Some((arg, _)) = mm else { return false };
                    let arg = crate::xplan::strip(arg);
                    let m = tab.indexes.iter().find(|m| m.root == a.root && a.root != 0);
                    a.eq.iter().enumerate().any(|(k, p)| {
                        p.is_in
                            && match m {
                                None => s.is_rowid(arg),
                                Some(m) => match m.key(k) {
                                    Some(crate::xplan::IdxKey::Col(c)) => s.is_col(arg, *c),
                                    Some(crate::xplan::IdxKey::Expr(x)) => {
                                        crate::query::same_expr(x, arg)
                                    }
                                    Some(crate::xplan::IdxKey::Rowid) => s.is_rowid(arg),
                                    None => false,
                                },
                            }
                    })
                };
                if let Some(a) = a.as_mut()
                    && in_arg(a)
                {
                    a.reverse = false;
                    a.bignull = None;
                    a.sorted = 0;
                }
                if mm.is_some()
                    && let Some(a) = a.as_mut()
                    && a.sorted >= 1
                    && a.or.is_none()
                    && !a.eq.iter().any(|p| p.is_in)
                {
                    a.first = Some(Box::new((
                        info.filter
                            .cloned()
                            .unwrap_or(RExpr::Literal(OwnedValue::Integer(1))),
                        s.base,
                        s.src,
                    )));
                }
                a
            };
            // `PRAGMA reverse_unordered_selects`.
            #[cfg(feature = "pragma_settings")]
            let chosen = if order.is_empty() && self.reads_reversed(info, n) {
                Some(reversed(chosen, &s, &tab))
            } else {
                chosen
            };
            // (A lone source's output estimate, for a FROM subquery's
            // `nSelectRow`: `whereShortCut`'s 1, else the best loop's.)
            #[cfg(feature = "planner")]
            if n == 1 {
                self.plan_out.set(match &sc {
                    Some(_) => 1,
                    None => {
                        self.qloop.get().start()
                            + crate::xplan::where_out(&q, &s, &tab, ts.as_slice())
                    }
                });
            }
            #[cfg(feature = "explain")]
            if chosen.is_none() {
                naturals.push((i, crate::xplan::natural_sat(&q, &s, &tab, ts.as_slice())));
            }
            #[cfg(all(feature = "planner", feature = "explain"))]
            if mm.is_some() {
                let ordered = match &chosen {
                    Some(a) => a.sorted >= 1,
                    None => naturals
                        .as_slice()
                        .last()
                        .is_some_and(|(j, d)| *j == i && d.0 >= 1),
                };
                marks.push((i, 1 + u8::from(ordered)));
            }
            if let Some(mut a) = chosen {
                // EXPLAIN QUERY PLAN's COVERING (v0.16, `explain`).
                #[cfg(feature = "explain")]
                {
                    a.eqp.1 = models
                        .iter()
                        .find(|m| m.root == a.root)
                        .is_some_and(|m| !m.covers_all && m.covers(needed.as_slice()));
                }
                // A covering index of a rowid table: the rows come
                // from its entries (v0.16 review fix).
                if t.has_rowid()
                    && a.root != 0
                    && let Some(m) = models.iter().find(|m| m.root == a.root)
                    && m.covers_plain(needed.as_slice())
                {
                    let mut map: AVec<Option<usize>> = AVec::new();
                    for k in m.keys.iter() {
                        map.push(match k {
                            crate::xplan::IdxKey::Col(c) => Some(*c),
                            _ => None,
                        });
                    }
                    a.cover = Some(map);
                }
                plans.push((i, a));
            }
        }
        for (i, a) in plans.iter() {
            if let Some(sp) = sources.get_mut(*i) {
                sp.access = Some(Box::new(a.clone()));
            }
        }
        #[cfg(feature = "explain")]
        for (i, (n, d)) in naturals.iter() {
            if let Some(sp) = sources.get_mut(*i) {
                sp.eqp.natural = *n;
                sp.eqp.nat_distinct = *d;
            }
        }
        #[cfg(all(feature = "planner", feature = "explain"))]
        if no_dup && let Some(sp) = sources.first_mut() {
            sp.eqp.nat_distinct = true;
        }
        #[cfg(all(feature = "planner", feature = "explain"))]
        for (i, m) in marks.iter() {
            if let Some(sp) = sources.get_mut(*i) {
                sp.eqp.minmax = *m;
            }
        }
        Ok(())
    }

    /// Per column of `t`: never NULL (`xplan::Table::notnull`).
    pub(super) fn not_null_cols(&self, t: &crate::schema::TableDef) -> AVec<bool> {
        #[cfg(feature = "without_rowid")]
        let ca = &self.catalog_arena;
        #[cfg(feature = "without_rowid")]
        let pk = self
            .catalog
            .indexes_for(ca, handle_bytes(ca, t.name))
            .find(|i| i.clustered);
        #[cfg(not(feature = "without_rowid"))]
        let pk: Option<&crate::schema::IndexDef> = None;
        let mut out = AVec::new();
        for (i, c) in t.columns.iter().enumerate() {
            out.push(
                c.not_null
                    || t.rowid_alias == Some(i)
                    || pk.is_some_and(|p| p.columns.iter().any(|k| k.col == Some(i))),
            );
        }
        out
    }

    /// Whether an `INDEXED BY` index can serve table `t` read as
    /// source `s` under the conjuncts `conj` (v0.16): a partial
    /// index only when they imply its WHERE (`NoQuerySolution`
    /// otherwise, as on the pin); an index hipp cannot compute is
    /// refused (`Unsupported`).
    pub(super) fn hint_solvable(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        hint: crate::query::Hint,
        s: &crate::xplan::Src,
        conj: &[&RExpr],
    ) -> Result<(), S::Error> {
        let crate::query::Hint::By(root) = hint else {
            return Ok(());
        };
        let (_, models) = self.table_models(arena, t, s);
        match models.iter().find(|m| m.root == root) {
            None => Err(Error::Unsupported),
            Some(m) => match &m.pred {
                Some(p) if !crate::xplan::implies(conj, p) => Err(Error::Schema {
                    kind: SchemaKind::NoQuerySolution,
                }),
                _ => Ok(()),
            },
        }
    }
}

impl<S: Storage> Connection<S> {
    /// Whether a DELETE from `t` runs triggers or foreign-key work,
    /// which make it collect its rows first (the pin's `bComplex`).
    pub(super) fn delete_programs(&self, arena: &Arena, t: &crate::schema::TableDef) -> bool {
        #[cfg(feature = "triggers")]
        {
            let (ca, ev) = (&self.catalog_arena, crate::sql::ast::TrigEvent::Delete);
            let n = handle_bytes(ca, t.name);
            if self.catalog.triggers_on(ca, n).any(|tr| tr.event == ev)
                || super::trigger::foreign_fires(self, n, ev)
            {
                return true;
            }
        }
        self.fk_required(arena, t, None)
    }

    /// Whether a DELETE (`update` None) or UPDATE of `t` checks
    /// foreign keys, as the pin's `sqlite3FkRequired` decides
    /// (v0.16, `explain`): `PRAGMA foreign_keys` is on and a key
    /// refers to or from the table — for an UPDATE, one whose
    /// columns the SET changes.
    pub(super) fn fk_required(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        update: Option<&UpdateInfo<'_>>,
    ) -> bool {
        #[cfg(feature = "foreign_keys")]
        {
            let name = handle_bytes(&self.catalog_arena, t.name);
            let assigned = update.map(|u| assigned_columns(u.sets, t.columns.len(), t.rowid_alias));
            let ev = match &assigned {
                Some((a, r)) => super::fkey::Event::Update(a.as_slice(), *r),
                None => super::fkey::Event::Delete,
            };
            self.fk_target(name, ev, true, true, arena)
                .ok()
                .flatten()
                .is_some()
        }
        #[cfg(not(feature = "foreign_keys"))]
        {
            let _ = (arena, t, update);
            false
        }
    }
}

/// What an UPDATE's access planning needs (v0.16).
pub(super) struct UpdateInfo<'x> {
    pub sets: &'x [(Target, RExpr)],
    pub returning: bool,
    pub from: bool,
    /// The UPDATE may delete REPLACE victims: OR REPLACE, or a
    /// constraint declared `ON CONFLICT REPLACE` (v0.16).
    pub replaces: bool,
}

impl<S: Storage> Connection<S> {
    /// An UPDATE's or DELETE's target access path (v0.16,
    /// `expr_index`): the WHERE terms on constants only. The rows
    /// are visited in rowid order (the pin collects them first)
    /// unless an UPDATE runs as the pin's one-pass loop — no
    /// RETURNING, UPDATE trigger, foreign keys, FROM, REPLACE, rowid
    /// change or WHERE subquery, and the loop's index not changed by
    /// the SET — which keeps the loop's order.
    pub(super) fn plan_write_access(
        &self,
        arena: &Arena,
        t: &crate::schema::TableDef,
        filter: Option<&RExpr>,
        update: Option<UpdateInfo<'_>>,
        hint: crate::query::Hint,
    ) -> Result<Option<Box<crate::xplan::IdxAccess>>, S::Error> {
        use crate::query::{RefRange, expr_refs_range};
        #[cfg(not(feature = "planner"))]
        use crate::xplan::terms;
        use crate::xplan::{IdxKey, Query, Src, Table, conjuncts};
        // A WITHOUT ROWID table is read through its cheapest index
        // even with no usable term (v0.16): the pin's one-pass loop
        // then walks that index.
        let wr = !t.has_rowid();
        let always = RExpr::Literal(OwnedValue::Integer(1));
        // A forced index is walked even with no WHERE.
        let forced = matches!(hint, crate::query::Hint::By(_));
        let f = match filter {
            Some(f) => f,
            None if wr || forced => &always,
            None => return Ok(None),
        };
        #[cfg(feature = "functions")]
        crate::query::commuted_colls::<S::Error>(f)?;
        let ca = &self.catalog_arena;
        let _ = ca;
        let s = Src {
            base: 0,
            ncols: t.columns.len(),
            src: 0,
            rowid_alias: t.rowid_alias,
        };
        let null_truth = null_truth();
        let mut conj: AVec<&RExpr> = AVec::new();
        conjuncts(f, &mut conj);
        // `x IS [NOT] NULL` on a column that is never NULL is the
        // constant 0 / 1 (the pin's resolver, `sqlite3ExprCanBeNull`;
        // v0.17 fix, as `plan_join` does: `k IS NULL ORDER BY k` read
        // a covering index, its ORDER BY taken as satisfied).
        never_null_terms(&mut conj, self.not_null_cols(t).as_slice(), 0, &null_truth);
        #[cfg_attr(not(feature = "planner"), allow(unused_mut))]
        let mut truth: AVec<i32> = AVec::new();
        #[cfg(feature = "planner")]
        crate::xplan::conj_truth(f, &mut truth);
        // The written table's own columns (v0.17: a subquery's own
        // lie past them, so an uncorrelated one is a constant here);
        // with a FROM, its sources' too.
        let from = update.as_ref().is_some_and(|u| u.from);
        let all = RefRange {
            w: (0, if from { usize::MAX } else { s.ncols }),
            s: (0, if from { usize::MAX } else { 1 }),
        };
        let avail = |e: &RExpr| -> Option<bool> {
            // An uncorrelated `IN (SELECT ...)` (v0.16 review fix):
            // its values are computed once, before the first write.
            if let RExpr::InSub(_, p, _) = e
                && p.uncorrelated
                && p.id != 0
                && !from
            {
                return Some(false);
            }
            if expr_refs_range(e, &all)
                || crate::query::any_scalar(e, &crate::query::ScalarFn::nondeterministic)
            {
                return None;
            }
            Some(false)
        };
        self.hint_solvable(arena, t, hint, &s, conj.as_slice())?;
        #[cfg(feature = "planner")]
        let lone = super::join::LoneWhere::new(Some(f), &s, false);
        #[cfg(feature = "planner")]
        let mut written: AVec<&RExpr> = lone.written.iter().collect();
        #[cfg(feature = "planner")]
        never_null_terms(
            &mut written,
            self.not_null_cols(t).as_slice(),
            0,
            &null_truth,
        );
        #[cfg(feature = "planner")]
        let was = (written.as_slice(), lone.kinds.as_slice());
        #[cfg(feature = "planner")]
        let ts = lone.terms(conj.as_slice(), truth.as_slice(), &s, &avail);
        #[cfg(not(feature = "planner"))]
        let ts = terms(conj.as_slice(), truth.as_slice(), &s, &avail);
        // The MULTI-INDEX OR loops (v0.17, `planner`).
        #[cfg(feature = "planner")]
        let (width, models) = self.table_models(arena, t, &s);
        #[cfg(feature = "planner")]
        let ors = crate::xmulti::or_infos(
            conj.as_slice(),
            truth.as_slice(),
            &s,
            &|_| true,
            &avail,
            &|_| 0,
            &|_| 0,
            &|e| crate::xmulti::expr_indexed(models.as_slice(), e),
        );
        #[cfg(feature = "planner")]
        let no_or = ors.is_empty();
        #[cfg(not(feature = "planner"))]
        let no_or = true;
        #[cfg(feature = "pragma_settings")]
        let flip = update.is_some() && self.setting(settings::Flag::ReverseUnordered);
        #[cfg(not(feature = "pragma_settings"))]
        let flip = false;
        if ts.is_empty() && no_or && !wr && !forced && !flip {
            return Ok(None);
        }
        // The pin's one-pass UPDATE (`WHERE_ONEPASS_MULTIROW`), with
        // hipp's foreign-key condition (`PRAGMA foreign_keys` on) or
        // the pin's (`sqlite3FkRequired`: a key the UPDATE changes).
        let one_pass_with = |u: &UpdateInfo<'_>, fk: bool| {
            #[cfg(feature = "triggers")]
            let trig = self
                .catalog
                .triggers_on(ca, handle_bytes(ca, t.name))
                .any(|tr| tr.event == crate::sql::ast::TrigEvent::Update)
                || super::trigger::foreign_fires(
                    self,
                    handle_bytes(ca, t.name),
                    crate::sql::ast::TrigEvent::Update,
                );
            #[cfg(not(feature = "triggers"))]
            let trig = false;
            let replace = u.replaces;
            // Changing the key (the rowid, or — v0.16 — a WITHOUT
            // ROWID table's PRIMARY KEY column) is two-pass, as on the
            // pin (its `chngKey`).
            #[cfg(feature = "without_rowid")]
            let pk = self
                .catalog
                .indexes_for(ca, handle_bytes(ca, t.name))
                .find(|i| i.clustered);
            #[cfg(feature = "without_rowid")]
            let in_pk = |i: usize| pk.is_some_and(|p| p.columns.iter().any(|c| c.col == Some(i)));
            #[cfg(not(feature = "without_rowid"))]
            let in_pk = |_: usize| false;
            let rowid = u.sets.iter().any(|(tg, _)| match tg {
                Target::Rowid => true,
                Target::Col(i) => Some(*i) == t.rowid_alias || in_pk(*i),
            });
            !u.returning
                && !u.from
                && !trig
                && !fk
                && !replace
                && !rowid
                && !crate::query::has_sub(f)
        };
        let one_pass = update
            .as_ref()
            .is_some_and(|u| one_pass_with(u, self.prag.foreign_keys));
        let mut needed: AVec<bool> = AVec::new();
        for c in 0..t.columns.len() {
            let r = RefRange {
                w: (c, c + 1),
                s: (0, 0),
            };
            needed.push(expr_refs_range(f, &r));
        }
        gen_reads(t, needed.as_mut_slice());
        let q = Query {
            conj: conj.as_slice(),
            truth: truth.as_slice(),
            order: &[],
            group: false,
            group_by: false,
            obgrp: false,
            ncols_out: 0,
            // The pin's `colUsed`: a WITHOUT ROWID table's loop
            // covers the WHERE's columns (the SET and RETURNING
            // expressions are not counted).
            needed: if one_pass && !wr {
                None
            } else {
                Some(needed.as_slice())
            },
            cover_scan: false,
            limit: None,
            distinct: false,
            #[cfg(feature = "explain")]
            dset: &[],
            #[cfg(feature = "planner")]
            jm: None,
            #[cfg(feature = "planner")]
            start: 0,
            #[cfg(feature = "planner")]
            mm: false,
            #[cfg(feature = "planner")]
            was,
        };
        #[cfg(not(feature = "planner"))]
        let (width, models) = self.table_models(arena, t, &s);
        let notnull = self.not_null_cols(t);
        let tab = Table {
            width,
            indexes: models.as_slice(),
            wr: !t.has_rowid(),
            hint,
            notnull: notnull.as_slice(),
            #[cfg(feature = "planner")]
            rows: self.table_rows(t),
        };
        #[cfg(feature = "planner")]
        let sc = crate::xplan::short_cut(&s, &tab, ts.as_slice());
        #[cfg(not(feature = "planner"))]
        let chosen = crate::xplan::choose(&q, &s, &tab, ts.as_slice());
        #[cfg(feature = "planner")]
        let chosen = {
            let me = [s];
            let ts: AVec<crate::xplan::Term> = ts
                .iter()
                .filter(|t| {
                    !crate::xmulti::or_in_term(t, conj.as_slice())
                        || conj.as_slice().get(t.parent).is_some_and(|c| {
                            crate::xmulti::in_kept(t, c, &me, &|_, e| {
                                crate::xmulti::expr_indexed(tab.indexes, e)
                            })
                        })
                })
                .cloned()
                .collect();
            // (The pin's `whereShortCut` comes first here too.)
            match &sc {
                Some((ix, picked)) => {
                    crate::xplan::choose_one(&q, &s, &tab, *ix, picked.as_slice())
                }
                None => crate::xmulti::choose(
                    &q,
                    &s,
                    &tab,
                    ts.as_slice(),
                    ors.as_slice(),
                    false,
                    &avail,
                ),
            }
        };
        #[cfg(feature = "pragma_settings")]
        let chosen = if flip {
            Some(reversed(chosen, &s, &tab))
        } else {
            chosen
        };
        let Some(mut acc) = chosen else {
            return Ok(None);
        };
        // A loop whose index the SET changes is not one-pass.
        let changed = |e: &RExpr| {
            update.as_ref().is_some_and(|u| {
                u.sets.iter().any(|(tg, _)| match tg {
                    Target::Col(i) => expr_refs_range(
                        e,
                        &RefRange {
                            w: (*i, *i + 1),
                            s: (0, 0),
                        },
                    ),
                    Target::Rowid => true,
                })
            })
        };
        let modified = models.iter().find(|m| m.root == acc.root).is_some_and(|m| {
            m.pred.as_ref().is_some_and(changed)
                || m.keys.iter().any(|k| match k {
                    IdxKey::Col(c) => update.as_ref().is_some_and(|u| {
                        u.sets
                            .iter()
                            .any(|(tg, _)| matches!(tg, Target::Col(i) if i == c))
                    }),
                    IdxKey::Rowid => false,
                    IdxKey::Expr(e) => changed(e),
                })
        });
        acc.one_pass = one_pass && !modified;
        // (A MULTI-INDEX OR loop's rows are collected first.)
        #[cfg(feature = "planner")]
        if acc.or.is_some() {
            acc.one_pass = false;
        }
        // EXPLAIN QUERY PLAN's COVERING (v0.16, `explain`): the pin's
        // loop reads only the WHERE's columns (its colUsed) when it
        // collects the rowids first — not for a one-row lookup (`WHERE_ONEROW`: every key of a UNIQUE
        // index by `=`, one key or all NOT NULL) or a one-pass UPDATE
        // (v0.16 review fix: COVERING was printed whenever hipp's
        // own UPDATE took two passes, e.g. when the SET changed the
        // loop's index). A DELETE's passes are decided in `eqp`.
        #[cfg(feature = "explain")]
        {
            let m = models.iter().find(|m| m.root == acc.root);
            let onerow = m.is_some_and(|m| {
                m.unique
                    && acc.eq.len() == m.keys.len()
                    && acc.eq.iter().all(|p| !p.is_in && p.sub.is_none())
                    && ((m.keys.len() == 1 && acc.eq.iter().all(|p| !p.is))
                        || m.keys.iter().all(|k| {
                            matches!(k, IdxKey::Col(c) if notnull.as_slice().get(*c).copied().unwrap_or(false))
                        }))
            });
            let one_pass = update
                .as_ref()
                .is_some_and(|u| one_pass_with(u, self.fk_required(arena, t, Some(u))));
            acc.eqp.1 = if wr {
                // (Only a CREATE INDEX of every column, the pin's
                // `isCovering`, or a `whereShortCut` lookup, which
                // tests the columns alone; kept in one pass too.)
                #[cfg(feature = "planner")]
                let short = sc.is_some();
                #[cfg(not(feature = "planner"))]
                let short = false;
                m.is_some_and(|m| {
                    !m.covers_all
                        && (m.whole(t.columns.len()) || short && m.covers(needed.as_slice()))
                })
            } else {
                !onerow && !one_pass && m.is_some_and(|m| m.covers(needed.as_slice()))
            };
        }
        Ok(Some(Box::new(acc)))
    }
}

/// The constants `x IS NULL` / `x IS NOT NULL` become.
const fn null_truth() -> [RExpr; 2] {
    [
        RExpr::Literal(OwnedValue::Integer(0)),
        RExpr::Literal(OwnedValue::Integer(1)),
    ]
}

/// `x IS [NOT] NULL` on a column that is never NULL (`nn`, columns
/// from slot `base`; the rowid) is the constant 0 / 1 (the pin's
/// resolver, `sqlite3ExprCanBeNull`; v0.17 fix, as `plan_join` does:
/// `k IS NULL ORDER BY k` read a covering index, its ORDER BY taken
/// as satisfied by the IS NULL "equality").
fn never_null_terms<'x>(
    conj: &mut AVec<&'x RExpr>,
    nn: &[bool],
    base: usize,
    lits: &'x [RExpr; 2],
) {
    for c in conj.as_mut_slice().iter_mut() {
        if let RExpr::IsNull(x, not) = *c
            && match &**x {
                RExpr::Rowid(_) => true,
                RExpr::Column(i, ..) => i
                    .checked_sub(base)
                    .and_then(|i| nn.get(i))
                    .copied()
                    .unwrap_or(false),
                _ => false,
            }
            && let Some(l) = lits.get(usize::from(*not))
        {
            *c = l;
        }
    }
}

/// The table an IN operator reads in place of its subquery's values
/// (the pin's `isCandidateForInOpt` and `sqlite3FindInIndex`; v0.17
/// review fix, `planner`, shared by EXPLAIN QUERY PLAN and the
/// executor since v0.17 `order_eqp`): an uncorrelated `SELECT cols
/// FROM table` with no WHERE, GROUP BY, aggregate, LIMIT or compound,
/// whose columns are the rowid (`(t, None)`: `USING ROWID SEARCH ON
/// TABLE t FOR IN-OPERATOR`) or lead an index of the comparisons'
/// collations (`(t, Some(i))`: `USING INDEX i FOR IN-OPERATOR`; a
/// UNIQUE one of exactly those columns when an index loop probes with
/// the values, `probing`), the affinities allowing it (`base`: where
/// the source's columns start in the row). The pin then
/// never runs the subquery, its ORDER BY included.
#[cfg(feature = "planner")]
pub(super) fn in_index_pick<'c>(
    cat: &'c Catalog,
    ca: &'c Arena,
    x: &RExpr,
    p: &crate::query::SubPlan,
    (probing, base, keep): (bool, usize, &[usize]),
) -> Option<(
    &'c crate::schema::TableDef,
    Option<&'c crate::schema::IndexDef>,
)> {
    use crate::record::Affinity;
    if !p.uncorrelated
        || !p.compound.is_empty()
        || !p.values.is_empty()
        || p.filter.is_some()
        || !p.group_by.is_empty()
        || p.having.is_some()
        || p.has_agg
        || p.limit.is_some()
        || p.sources.len() != 1
        || (probing && matches!(x, RExpr::Literal(_)))
    {
        return None;
    }
    let sp = p.sources.as_slice().first()?;
    // (A table of another database read in place, v0.17 `attach`:
    // `in_index_of` describes it with its own catalog.)
    #[cfg(feature = "attach")]
    let foreign = sp.temp && sp.root <= 1;
    #[cfg(not(feature = "attach"))]
    let foreign = sp.temp;
    if sp.derived.is_some() || sp.rec != 0 || foreign {
        return None;
    }
    #[cfg(any(feature = "json", feature = "vtab"))]
    if sp.tvf != 0 {
        return None;
    }
    // (A FROM subquery or view the flattener merged is still one
    // on the pin.)
    if !p.view_names.is_empty() {
        return None;
    }
    let t = cat.tables.iter().find(|t| t.root == sp.root)?;
    // Each result column's table column (`ROWID`: the rowid, the
    // pin's `XN_ROWID`, which also ends every index of a rowid
    // table; v0.17 review fix: a row value naming it matches there).
    const ROWID: usize = usize::MAX;
    let all = crate::query::in_pairs(x, p);
    if all.len() != p.items.len() {
        return None;
    }
    // (Just the fields `keep` names, when it names any: a vector IN
    // loop's, `Connection::mark_in_loops`.)
    let mut cols: AVec<usize> = AVec::new();
    let mut pairs = AVec::new();
    for (i, (it, pr)) in p.items.iter().zip(all.iter()).enumerate() {
        if !keep.is_empty() && !keep.contains(&i) {
            continue;
        }
        pairs.push(*pr);
        cols.push(match it {
            RExpr::Rowid(_) if t.has_rowid() => ROWID,
            RExpr::Column(slot, ..) => {
                let c = slot.checked_sub(base)?;
                if c >= sp.ncols {
                    return None;
                }
                if t.has_rowid() && sp.rowid_alias == Some(c) {
                    ROWID
                } else {
                    c
                }
            }
            _ => return None,
        });
    }
    let name = handle_bytes(ca, t.name);
    if let [ROWID] = cols.as_slice() {
        return Some((t, None));
    }
    // (The rowid's INTEGER affinity always allows it.)
    let numeric = |a: Affinity| matches!(a, Affinity::Numeric | Affinity::Integer | Affinity::Real);
    for ((l, _), &c) in pairs.iter().zip(cols.iter()) {
        let Some(&idx) = sp.affs.as_slice().get(c) else {
            continue;
        };
        if crate::query::item_result_affinity(l).is_some_and(numeric) && !numeric(idx) {
            return None;
        }
    }
    let pk = {
        #[cfg(feature = "without_rowid")]
        {
            cat.indexes_for(ca, handle_bytes(ca, t.name))
                .find(|i| i.clustered)
        }
        #[cfg(not(feature = "without_rowid"))]
        {
            None::<&crate::schema::IndexDef>
        }
    };
    let ixs = cat.index_list(ca, name);
    for ix in ixs.iter() {
        if ix.partial() {
            continue;
        }
        // The entry's columns: the key, then the rowid or (a WITHOUT
        // ROWID table's secondary index) the PRIMARY KEY columns it
        // lacks.
        let mut ent: AVec<(Option<usize>, crate::record::Coll)> = AVec::new();
        for (i, k) in ix.columns.iter().enumerate() {
            let expr = ix
                .ext
                .as_ref()
                .is_some_and(|e| e.exprs.as_slice().get(i).is_some_and(|e| e.is_some()));
            ent.push((k.col.filter(|_| !expr), k.coll));
        }
        match pk {
            None => ent.push((Some(ROWID), Default::default())),
            Some(pk)
                if !{
                    #[cfg(feature = "without_rowid")]
                    {
                        ix.clustered
                    }
                    #[cfg(not(feature = "without_rowid"))]
                    {
                        false
                    }
                } =>
            {
                for k in pk.columns.iter() {
                    if !ix.columns.iter().any(|x| x.col == k.col) {
                        ent.push((k.col, k.coll));
                    }
                }
            }
            Some(_) => {}
        }
        // (An index loop's probes need an index unique over those
        // columns: the pin's `mustBeUnique`, `nKeyCol` at most that
        // many and `nColumn` too unless UNIQUE.)
        let n = cols.len();
        if probing && (ix.columns.len() > n || (ent.len() > n && !ix.unique)) {
            continue;
        }
        let Some(lead) = ent.as_slice().get(..n) else {
            continue;
        };
        let mut used: AVec<bool> = lead.iter().map(|_| false).collect();
        let ok = pairs.iter().zip(cols.iter()).all(|((l, r), c)| {
            let coll = match r {
                Some(r) => crate::query::binary_coll(l, r),
                None => crate::query::expr_coll(l).unwrap_or_default(),
            };
            let at = lead.iter().enumerate().position(|(j, (k, kc))| {
                *k == Some(*c) && *kc == coll && !used.as_slice().get(j).copied().unwrap_or(true)
            });
            match at.and_then(|j| used.as_mut_slice().get_mut(j)) {
                Some(u) => {
                    *u = true;
                    true
                }
                None => false,
            }
        });
        if ok {
            return Some((t, Some(*ix)));
        }
    }
    None
}

#[cfg(feature = "planner")]
impl<S: Storage> Connection<S> {
    /// Mark the row-value IN terms of WHERE clause `e` that the pin
    /// runs as a vector IN loop (v0.17 review fix, `planner`; where.c
    /// `removeUnindexableInClauseTerms` with `sqlite3FindInIndex
    /// (IN_INDEX_LOOP)`): an AND term `(f1, ...) IN (SELECT ...)` with
    /// a field on the rowid or the leading columns of an index of one
    /// of the core's main-database tables (`tabs`: each root and where
    /// it sits in the row, `width` slots wide) probes there with the
    /// values of just those fields, read from the subquery's table only
    /// through an index unique over them (`in_index_pick`); otherwise
    /// the subquery runs, its ORDER BY included (`SubPlan::in_loop`).
    pub(super) fn mark_in_loops(
        &self,
        e: &mut RExpr,
        tabs: &[(u32, crate::xplan::Src)],
        width: usize,
    ) {
        if let RExpr::Binary(BinOp::And, l, r) = e {
            self.mark_in_loops(l, tabs, width);
            self.mark_in_loops(r, tabs, width);
            return;
        }
        let RExpr::InSub(x, p, false) = e else {
            return;
        };
        let (RExpr::Scalar(crate::query::ScalarFn::Vector, xs), false) =
            (&**x, p.order_by.is_empty())
        else {
            return;
        };
        let ca = &self.catalog_arena;
        // The fields the loop takes: the rowid's, else the longest run
        // of an index's leading columns.
        let mut best: AVec<usize> = AVec::new();
        for (root, s) in tabs.iter() {
            let Some(t) = self.catalog.tables.iter().find(|t| t.root == *root) else {
                continue;
            };
            // The field reading table column `c` (`None`: the rowid).
            let field = |c: Option<usize>| {
                xs.iter().position(|f| match c {
                    Some(c) => s.is_col(skip_coll(f), c),
                    None => s.is_rowid(skip_coll(f)),
                })
            };
            if let Some(f) = field(None) {
                best.clear();
                best.push(f);
                break;
            }
            for ix in self.catalog.indexes_for(ca, handle_bytes(ca, t.name)) {
                let mut got: AVec<usize> = AVec::new();
                for k in ix.columns.iter() {
                    match k.col.and_then(|c| field(Some(c))) {
                        Some(f) if !got.as_slice().contains(&f) => got.push(f),
                        _ => break,
                    }
                }
                if got.len() > best.len() {
                    best = got;
                }
            }
        }
        p.in_loop = !best.is_empty()
            && in_index_pick(&self.catalog, ca, x, p, (true, width, best.as_slice())).is_none();
    }

    /// `mark_in_loops` for an UPDATE / DELETE WHERE over target `t`.
    pub(super) fn mark_target_loops(&self, f: &mut Option<RExpr>, t: &crate::schema::TableDef) {
        if let Some(f) = f {
            let s = crate::xplan::Src {
                base: 0,
                ncols: t.columns.len(),
                src: 0,
                rowid_alias: t.rowid_alias,
            };
            self.mark_in_loops(f, &[(t.root, s)], t.columns.len());
        }
    }
}

/// A LIKE optimisation range's two passes (#59; the pin's
/// `iLikeRepCntr` loop, OP_String8's P3 / P5): the access with its
/// bounds as TEXT, the same with them as BLOBs, and whether the BLOB
/// pass comes first (the walk meets BLOBs first: a reverse walk of an
/// ascending key, or a forward walk of a descending one). `None` for
/// any other access. In a UTF-16LE database a non-ASCII prefix is no
/// range (the pin's prefix stops before it, and the byte order of
/// UTF-8 bounds is not the key order there): the whole index is read
/// in its order, the LIKE choosing the rows (no BLOB pass).
fn like_passes(
    acc: &crate::xplan::IdxAccess,
    enc: crate::record::TextEnc,
) -> Option<(
    crate::xplan::IdxAccess,
    Option<crate::xplan::IdxAccess>,
    bool,
)> {
    if !acc.lo.as_ref().is_some_and(|b| b.like) {
        return None;
    }
    #[cfg(feature = "utf16")]
    if enc == crate::record::TextEnc::Utf16le
        && acc.lo.iter().chain(acc.hi.iter()).any(|b| {
            matches!(&b.e, crate::query::RExpr::Literal(OwnedValue::Text(t)) if t.iter().any(|c| *c >= 0x80))
        })
    {
        let mut all = acc.clone();
        all.lo = None;
        all.hi = None;
        return Some((all, None, false));
    }
    #[cfg(not(feature = "utf16"))]
    let _ = enc;
    let mut text = acc.clone();
    let mut blob = acc.clone();
    for b in text.lo.iter_mut().chain(text.hi.iter_mut()) {
        b.like = false;
    }
    for b in blob.lo.iter_mut().chain(blob.hi.iter_mut()) {
        b.like = false;
        if let crate::query::RExpr::Literal(OwnedValue::Text(t)) = &b.e {
            b.e = crate::query::RExpr::Literal(OwnedValue::Blob(t.clone()));
        }
        // (Compared as stored: no affinity turns the BLOB back.)
        b.aff = None;
    }
    #[cfg(feature = "planner")]
    let at = acc.eq.len() + acc.skip;
    #[cfg(not(feature = "planner"))]
    let at = acc.eq.len();
    let desc = acc.desc.as_slice().get(at).is_some_and(|o| o.desc);
    Some((text, Some(blob), acc.reverse != desc))
}

/// Turn access path `a` around for `PRAGMA
/// reverse_unordered_selects`: every loop of it backwards, the branches
/// of a MULTI-INDEX OR loop each in its turn.
#[cfg(feature = "pragma_settings")]
pub(super) fn reverse_all(a: &mut crate::xplan::IdxAccess) {
    a.reverse = true;
    #[cfg(feature = "planner")]
    if let Some(o) = a.or.as_deref_mut() {
        for b in o.subs.as_mut_slice() {
            if let Some(x) = b.acc.as_mut() {
                x.reverse = true;
            }
        }
    }
}

/// Whether subquery source `sp` is read backwards
/// (`Connection::reverse_subqueries`).
#[cfg(feature = "pragma_settings")]
pub(super) fn flipped(sp: &SourcePlan) -> bool {
    sp.access
        .as_deref()
        .is_some_and(|a| a.reverse && a.auto.is_none())
}

/// `chosen` read backwards, or the whole table in its own order
/// backwards when no path was chosen (`PRAGMA
/// reverse_unordered_selects`).
#[cfg(feature = "pragma_settings")]
fn reversed(
    chosen: Option<crate::xplan::IdxAccess>,
    s: &crate::xplan::Src,
    tab: &crate::xplan::Table<'_>,
) -> crate::xplan::IdxAccess {
    let mut a = chosen.unwrap_or_else(|| {
        let l = crate::xplan::Loop {
            ix: if tab.wr {
                tab.indexes.iter().position(|m| m.covers_all)
            } else {
                None
            },
            eq: AVec::new(),
            lo: None,
            hi: None,
            run: 0,
            out: 0,
            sorted: 0,
            reverse: false,
            bignull: None,
            or: None,
            skip: 0,
        };
        crate::xplan::lower(s, tab, &[], &l, false)
    });
    reverse_all(&mut a);
    a
}

#[cfg(feature = "pragma_settings")]
impl<S: Storage> Connection<S> {
    /// `PRAGMA reverse_unordered_selects` turns this core's loops: it
    /// is on, and no order is asked of them (an ORDER BY, a GROUP BY,
    /// a DISTINCT; an aggregate's ORDER BY is dropped).
    fn reads_reversed(&self, info: &CoreInfo<'_>, n: usize) -> bool {
        self.setting(settings::Flag::ReverseUnordered)
            && (info.has_agg || info.order_by.is_empty())
            && info.group_by.is_empty()
            && (n == 1 || info.has_agg || !info.distinct)
    }

    /// Turn the subqueries this core reads from a table they fill
    /// (`PRAGMA reverse_unordered_selects`): not a co-routine, whose
    /// rows come as it yields them, nor, as the pin has it, a CTE
    /// `AS MATERIALIZED` with an ORDER BY of its own.
    pub(super) fn reverse_subqueries(&self, sources: &mut [SourcePlan], info: &CoreInfo<'_>) {
        if !self.reads_reversed(info, sources.len())
            || info.has_agg
                && info.having.is_none()
                && crate::xmulti::minmax(info.items, info.order_by, false, &|_| true).is_some()
        {
            return;
        }
        for i in 0..sources.len() {
            let turn = sources
                .get(i)
                .and_then(|s| s.derived.as_deref().map(|d| (s, d)))
                .is_some_and(|(s, d)| {
                    let uses = |m: u32| {
                        sources
                            .iter()
                            .filter(|s| s.derived.as_deref().is_some_and(|d| d.mat == m))
                            .count()
                    };
                    s.tvf == 0
                        && s.rec == 0
                        && (d.mat != 0 || !super::flatten::coroutine_at(sources, i))
                        && (d.mat == 0 || super::sub_spec(d).is_empty() || uses(d.mat) > 1)
                });
            if turn && let Some(sp) = sources.get_mut(i) {
                let s = crate::xplan::Src {
                    base: 0,
                    ncols: sp.ncols,
                    src: 0,
                    rowid_alias: None,
                };
                let tab = crate::xplan::Table {
                    width: 0,
                    indexes: &[],
                    wr: false,
                    hint: crate::query::Hint::Any,
                    notnull: &[],
                    #[cfg(feature = "planner")]
                    rows: 0,
                };
                sp.access = Some(Box::new(reversed(None, &s, &tab)));
            }
        }
    }

    /// Every table of a core that reads its tables whole (a RIGHT or
    /// FULL JOIN), backwards.
    fn reverse_whole(
        &self,
        arena: &Arena,
        sources: &mut [SourcePlan],
        offsets: &[usize],
        first_src: usize,
    ) {
        for (i, sp) in sources.iter_mut().enumerate() {
            if sp.derived.is_some() || sp.root <= 1 || sp.rec != 0 || sp.tvf != 0 {
                continue;
            }
            let Some(o) = self.owner(sp) else { continue };
            let Some(t) = o.table(sp.root) else { continue };
            let s = crate::xplan::Src {
                base: offsets.get(i).copied().unwrap_or(0),
                ncols: sp.ncols,
                src: first_src + i,
                rowid_alias: sp.rowid_alias,
            };
            let (width, models) = o.table_models(arena, t, &s);
            let tab = crate::xplan::Table {
                width,
                indexes: models.as_slice(),
                wr: !t.has_rowid(),
                hint: sp.hint,
                notnull: &[],
                #[cfg(feature = "planner")]
                rows: 0,
            };
            sp.access = Some(Box::new(reversed(None, &s, &tab)));
        }
    }
}
