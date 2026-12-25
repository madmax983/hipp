//! EXPLAIN QUERY PLAN (v0.16, `explain`).
//!
//! `EXPLAIN QUERY PLAN <statement>` prepares the statement as usual,
//! never runs it, and returns one row per step of the plan hipp made
//! for it: the pin's four columns `id`, `parent`, `notused` and
//! `detail`. `parent` links the rows into the pin's tree (0: the
//! top); `id` numbers the rows in order (the pin's are bytecode
//! addresses, which hipp has none of) and `notused` is 0. The CLI
//! prints the pin shell's tree (`QUERY PLAN`, `|--`, `` `-- ``).
//!
//! The rows describe what hipp executes, in the pin's words and in
//! the pin's order where the strategies agree:
//!
//! - one loop per FROM source in join order: `SCAN t`, `SCAN t USING
//!   [COVERING] INDEX i`, `SEARCH t USING [COVERING] INDEX i (a=? AND
//!   b>?)`, `SEARCH t USING INTEGER PRIMARY KEY (rowid=?)`, `SEARCH w
//!   USING PRIMARY KEY (k=?)` for a WITHOUT ROWID table, with
//!   ` LEFT-JOIN` on the right side of an outer join, and a
//!   `RIGHT-JOIN t` step for RIGHT / FULL joins; `SCAN x VIRTUAL TABLE
//!   INDEX n:str` for a virtual table or table-valued function;
//!   `SCAN CONSTANT ROW` / `SCAN n-ROW VALUES CLAUSE` without one;
//! - the sorters hipp's planner leaves to the executor: `USE TEMP
//!   B-TREE FOR GROUP BY`, `DISTINCT`, `ORDER BY` (`LAST TERM OF` /
//!   `LAST n TERMS OF ORDER BY` when the loop delivers a prefix) and
//!   `f(DISTINCT)` aggregates;
//! - subqueries where they are evaluated: `[CORRELATED] SCALAR
//!   SUBQUERY n`, `[CORRELATED] LIST SUBQUERY n` (n is the pin's
//!   select number), FROM subqueries, views and CTEs computed as
//!   `CO-ROUTINE x` (read once, in order, as the first loop) or
//!   `MATERIALIZE x` (shared, or read inside a join), a recursive
//!   CTE's `SETUP` / `RECURSIVE STEP`, the window co-routines
//!   `(subquery-n)`, compound `MERGE (op)` / `COMPOUND QUERY` trees.
//!
//! What hipp does differently from the pin is printed as hipp does it
//! (STATUS.md lists the differences): it does not flatten FROM
//! subqueries, reorder joins, build automatic indexes or Bloom
//! filters, turn EXISTS into a join, use an index for an IN operator
//! or a min() / max() lookup, nor run a MULTI-INDEX OR.

use super::*;
use crate::query::{RExpr, SubPlan, SubSource};
use crate::schema::{Catalog, TableDef};
use crate::sql::{CompoundOp, JoinKind, SortOrder};

/// The rows of an EXPLAIN QUERY PLAN: (id, parent, detail).
pub(super) type EqpRows = AVec<(i64, i64, AVec<u8>)>;

/// The last byte of a count(*) loop's detail until the row is
/// returned (`step_explain` drops it): `requalify` leaves the line
/// as it is.
const COUNT_MARK: u8 = 0;

/// Whether `word` is one a statement starts with.
#[cfg(feature = "error_text")]
fn starts_statement(word: &[u8]) -> bool {
    const WORDS: &str = " SELECT VALUES WITH INSERT REPLACE UPDATE DELETE CREATE DROP ALTER \
        BEGIN COMMIT END ROLLBACK SAVEPOINT RELEASE PRAGMA ATTACH DETACH VACUUM REINDEX ANALYZE ";
    !word.is_empty()
        && WORDS
            .split_ascii_whitespace()
            .any(|w| w.as_bytes().eq_ignore_ascii_case(word))
}

/// Where the statement after a leading `EXPLAIN QUERY PLAN` starts,
/// if `sql` has one; plain `EXPLAIN` is refused
/// (`ParseKind::ExplainBytecode`).
pub(super) fn query_plan_prefix<E>(sql: &[u8]) -> Result<Option<usize>, E> {
    let mut i = 0usize;
    let mut words = [0usize; 3];
    for (k, w) in [&b"EXPLAIN"[..], b"QUERY", b"PLAN"].iter().enumerate() {
        // Blanks and comments.
        loop {
            match (sql.get(i), sql.get(i + 1)) {
                (Some(c), _) if c.is_ascii_whitespace() => i += 1,
                (Some(b'-'), Some(b'-')) => {
                    while sql.get(i).is_some_and(|c| *c != b'\n') {
                        i += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    i += 2;
                    while i < sql.len() && !sql[i..].starts_with(b"*/") {
                        i += 1;
                    }
                    i = (i + 2).min(sql.len());
                }
                _ => break,
            }
        }
        let start = i;
        while sql
            .get(i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c >= 0x80)
        {
            i += 1;
        }
        let word = sql.get(start..i).unwrap_or(&[]);
        if !word.eq_ignore_ascii_case(w) {
            return match k {
                0 => Ok(None),
                // (Of nothing the grammar has, a syntax error.)
                #[cfg(feature = "error_text")]
                1 if !starts_statement(word) => Err(Error::Parse {
                    offset: start,
                    kind: crate::error::ParseKind::UnexpectedToken,
                }),
                // `EXPLAIN <statement>`: the pin's bytecode listing.
                1 => Err(Error::Parse {
                    offset: words[0],
                    kind: crate::error::ParseKind::ExplainBytecode,
                }),
                _ => Err(Error::Parse {
                    offset: start,
                    kind: crate::error::ParseKind::UnexpectedToken,
                }),
            };
        }
        if let Some(s) = words.get_mut(k) {
            *s = start;
        }
    }
    Ok(Some(i))
}

/// A FROM source's EXPLAIN QUERY PLAN names (`SubSource::eqp`).
pub(super) fn source_names(s: &crate::sql::FromSource, arena: &Arena) -> (AVec<u8>, AVec<u8>) {
    let name = handle_bytes(arena, s.table);
    // (Not the name `Connection::plan_instead` hides a view's by.)
    let alias = s
        .alias
        .map(|a| handle_bytes(arena, a))
        .filter(|a| a.first() != Some(&0))
        .map(copy_vec);
    if s.derived.is_some() {
        let own = if s.cte.is_some() {
            copy_vec(name)
        } else {
            AVec::new()
        };
        let scan = alias.clone().unwrap_or_else(|| own.clone());
        let mat = if own.is_empty() {
            alias.unwrap_or_default()
        } else {
            own
        };
        return (scan, mat);
    }
    let scan = match alias {
        Some(a) => a,
        None => {
            let mut v = AVec::new();
            #[cfg(feature = "attach")]
            let schema = s
                .schema
                // (As written: the view expansion names the database
                // of a stored view's tables, which the pin leaves out.)
                .filter(|_| s.qualified)
                .map(|h| handle_bytes(arena, h));
            #[cfg(not(feature = "attach"))]
            let schema: Option<&[u8]> = None;
            let schema = match schema {
                Some(x) => Some(x),
                None if s.in_temp => Some(&b"temp"[..]),
                None => None,
            };
            if let Some(x) = schema {
                v.extend_from_slice(x);
                v.push(b'.');
            }
            v.extend_from_slice(name);
            v
        }
    };
    (scan, AVec::new())
}

/// The name of an `n`-row VALUES co-routine's loop (v0.17,
/// `planner`): `n-ROW VALUES CLAUSE`.
#[cfg(feature = "planner")]
pub(super) fn values_clause(n: usize) -> AVec<u8> {
    let mut v = AVec::new();
    num(&mut v, n as u64, false);
    v.extend_from_slice(b"-ROW VALUES CLAUSE");
    v
}

/// ` VIRTUAL TABLE INDEX n:str`, xBestIndex's choice for a table of
/// module `m`.
#[cfg(feature = "vtab")]
fn vt_index(m: crate::vtab::Module, idx: i32, z: &[u8], out: &mut AVec<u8>) {
    let hex = matches!(m, crate::vtab::Module::Series | crate::vtab::Module::Dbstat);
    out.extend_from_slice(b" VIRTUAL TABLE INDEX ");
    if idx < 0 && !hex && idx != i32::MIN {
        out.push(b'-');
    }
    // hipp's fts5 order flags (1 rank, 2 rowid, 4 DESC) are the pin's
    // FTS5_BI_ORDER_RANK / _ROWID / _DESC (0x20, 0x40, 0x80).
    #[cfg(feature = "fts5")]
    let idx = if m == crate::vtab::Module::Fts5 {
        (idx & 7) << 5
    } else {
        idx
    };
    let n = if hex {
        u64::from(idx as u32)
    } else {
        u64::from(idx.unsigned_abs())
    };
    num(out, n, hex);
    out.push(b':');
    out.extend_from_slice(z);
}

/// Append `n` in decimal (or `0x` hex) to `out`.
fn num(out: &mut AVec<u8>, n: u64, hex: bool) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let base = if hex { 16 } else { 10 };
    let mut n = n;
    loop {
        i -= 1;
        let d = (n % base) as u8;
        if let Some(b) = buf.get_mut(i) {
            *b = if d < 10 { b'0' + d } else { b'a' + d - 10 };
        }
        n /= base;
        if n == 0 || i == 0 {
            break;
        }
    }
    if hex {
        out.extend_from_slice(b"0x");
    }
    out.extend_from_slice(buf.get(i..).unwrap_or(&[]));
}

/// One SELECT core, whichever plan type holds it.
#[derive(Clone)]
struct Core<'x> {
    sources: &'x [SubSource],
    items: &'x [RExpr],
    filter: Option<&'x RExpr>,
    group_by: &'x [RExpr],
    having: Option<&'x RExpr>,
    order_by: &'x [(RExpr, SortOrder)],
    distinct: bool,
    has_agg: bool,
    values: &'x [AVec<RExpr>],
    sel: u32,
    /// A core of a VALUES chain of one-row selects (`SF_MultiValue`).
    vchain: bool,
}

/// A select statement: its cores and their compound operators.
struct Sel<'x> {
    cores: AVec<(CompoundOp, Core<'x>)>,
    /// The ranges of cores one flattened reader became
    /// (`SelectStmt::nest`, `planner`).
    nest: &'x [(usize, usize)],
    comp_order: usize,
    /// How many of the `comp_order` terms name a column an earlier one
    /// did (each is a term of the merge key all the same).
    dups: usize,
    /// `SubPlan::comp_sub`: the pin sorts it as a FROM subquery, whose
    /// merge delivers this many of the ORDER BY's terms.
    sub: Option<usize>,
    limit: Option<&'x RExpr>,
    offset: Option<&'x RExpr>,
}

impl Sel<'_> {
    /// The members of the compound of cores `lo..=hi`: the widest
    /// groups inside it, and the cores in none.
    fn members(&self, lo: usize, hi: usize) -> AVec<(usize, usize)> {
        let mut out = AVec::new();
        let mut a = lo;
        while a <= hi {
            let b = self
                .nest
                .iter()
                .filter(|(x, y)| *x == a && *y <= hi && (*x, *y) != (lo, hi))
                .map(|(_, y)| *y)
                .max()
                .unwrap_or(a);
            out.push((a, b));
            a = b + 1;
        }
        out
    }

    /// The operator before member `j` of `ms`: a flattened reader's own
    /// members are joined by UNION ALL, whatever joins the reader.
    fn op(&self, range: (usize, usize), ms: &[(usize, usize)], j: usize) -> CompoundOp {
        if range != (0, self.cores.len().saturating_sub(1)) {
            return CompoundOp::UnionAll;
        }
        ms.get(j)
            .and_then(|(a, _)| self.cores.as_slice().get(*a))
            .map_or(CompoundOp::UnionAll, |(op, _)| *op)
    }
}

/// A compound operator as EXPLAIN QUERY PLAN names it.
fn op_name(op: CompoundOp) -> &'static [u8] {
    match op {
        CompoundOp::Union => b"UNION",
        CompoundOp::UnionAll => b"UNION ALL",
        CompoundOp::Intersect => b"INTERSECT",
        CompoundOp::Except => b"EXCEPT",
    }
}

fn core_of_sub(p: &SubPlan) -> Core<'_> {
    Core {
        sources: p.sources.as_slice(),
        items: p.items.as_slice(),
        filter: p.filter.as_ref(),
        group_by: p.group_by.as_slice(),
        having: p.having.as_ref(),
        order_by: p.order_by.as_slice(),
        distinct: p.distinct,
        has_agg: p.has_agg,
        values: p.values.as_slice(),
        sel: p.sel,
        vchain: p.vchain,
    }
}

fn sel_of_sub(p: &SubPlan) -> Sel<'_> {
    let mut cores = AVec::new();
    cores.push((CompoundOp::UnionAll, core_of_sub(p)));
    for (op, t) in p.compound.iter() {
        cores.push((*op, core_of_sub(t)));
    }
    Sel {
        cores,
        #[cfg(feature = "planner")]
        nest: p.nest.as_slice(),
        #[cfg(not(feature = "planner"))]
        nest: &[],
        comp_order: p.comp_order.len(),
        dups: if p.comp_sub {
            0
        } else {
            repeated(p.comp_order.as_slice())
        },
        sub: p.comp_sub.then(|| merged_terms(p.comp_order.as_slice())),
        limit: p.limit.as_ref(),
        offset: p.offset.as_ref(),
    }
}

/// How many leading terms of `order` a merge by every column, left to
/// right, delivers.
fn merged_terms(order: &[(usize, crate::sql::SortOrder)]) -> usize {
    order
        .iter()
        .enumerate()
        .take_while(|(i, (c, o))| {
            i == c && !o.desc && o.nulls_first && o.coll == crate::record::Coll::Binary
        })
        .count()
}

/// How many terms of `order` name a column an earlier one did.
fn repeated(order: &[(usize, crate::sql::SortOrder)]) -> usize {
    order
        .iter()
        .enumerate()
        .filter(|(i, t)| order.iter().take(*i).any(|u| u.0 == t.0))
        .count()
}

fn core_of_qp(p: &QueryPlan) -> Core<'_> {
    Core {
        sources: p.sources.as_slice(),
        items: p.items.as_slice(),
        filter: p.filter.as_ref(),
        group_by: p.group_by.as_slice(),
        having: p.having.as_ref(),
        order_by: p.order_by.as_slice(),
        distinct: p.distinct,
        has_agg: p.has_agg,
        values: p.values.as_slice(),
        sel: p.sel,
        vchain: p.vchain,
    }
}

fn sel_of_qp(p: &QueryPlan) -> Sel<'_> {
    let mut cores = AVec::new();
    cores.push((CompoundOp::UnionAll, core_of_qp(p)));
    for (op, t) in p.compound.iter() {
        cores.push((*op, core_of_qp(t)));
    }
    Sel {
        cores,
        #[cfg(feature = "planner")]
        nest: p.nest.as_slice(),
        #[cfg(not(feature = "planner"))]
        nest: &[],
        comp_order: p.comp_order.len(),
        dups: if p.comp_sub {
            0
        } else {
            repeated(p.comp_order.as_slice())
        },
        sub: p.comp_sub.then(|| merged_terms(p.comp_order.as_slice())),
        limit: p.limit.as_ref(),
        offset: p.offset.as_ref(),
    }
}

/// The subquery nodes of `e`, outermost first, left to right (not
/// those inside them).
fn subs<'x>(e: &'x RExpr, out: &mut AVec<&'x RExpr>) {
    match e {
        RExpr::SubScalar(_) | RExpr::SubExists(_) => out.push(e),
        RExpr::InSub(a, ..) => {
            subs(a, out);
            out.push(e);
        }
        RExpr::Literal(_)
        | RExpr::AffLiteral(..)
        | RExpr::Column(..)
        | RExpr::Rowid(_)
        | RExpr::Raise(_) => {}
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            subs(a, out);
            subs(b, out);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..) => subs(a, out),
        RExpr::InList(x, l, ..) => {
            subs(x, out);
            for i in l.iter() {
                subs(i, out);
            }
        }
        RExpr::Between(x, a, b, _) => {
            subs(x, out);
            subs(a, out);
            subs(b, out);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                subs(b, out);
            }
            for (w, t) in whens.iter() {
                subs(w, out);
                subs(t, out);
            }
            if let Some(o) = otherwise {
                subs(o, out);
            }
        }
        RExpr::Scalar(_, args) | RExpr::Win(_, args) | RExpr::Agg { args, .. } => {
            for a in args.iter() {
                subs(a, out);
            }
        }
    }
}

/// The aggregate calls of `e` that sort or deduplicate their
/// arguments in a temp B-tree (`USE TEMP B-TREE FOR f(DISTINCT)` /
/// `f(ORDER BY)`), each once: the pin's `aFunc` list holds one entry
/// per distinct call.
fn agg_sorters<'x>(e: &'x RExpr, out: &mut AVec<&'x RExpr>) {
    if let RExpr::Agg {
        distinct,
        lvl: 0,
        ext,
        ..
    } = e
    {
        let order = ext.as_ref().is_some_and(|x| !x.order.is_empty());
        if (*distinct || order) && !out.iter().any(|o| crate::query::same_expr(o, e)) {
            out.push(e);
        }
        return;
    }
    let mut kids: AVec<&RExpr> = AVec::new();
    children(e, &mut kids);
    for k in kids.iter() {
        agg_sorters(k, out);
    }
}

/// An aggregate's name as the pin's function table spells it.
fn agg_name(kind: crate::query::AggKind, ext: Option<&crate::query::AggExt>) -> &'static [u8] {
    use crate::query::AggKind as K;
    match kind {
        K::Count => b"count",
        K::Sum => b"sum",
        K::Avg => b"avg",
        K::Total => b"total",
        K::Min => b"min",
        K::Max => b"max",
        K::GroupConcat if ext.is_some_and(|x| x.string_agg) => b"string_agg",
        K::GroupConcat => b"group_concat",
        K::Median => b"median",
        K::Percentile => b"percentile",
        K::PercentileCont => b"percentile_cont",
        K::PercentileDisc => b"percentile_disc",
        #[cfg(feature = "json")]
        K::Json(j) => match (j.object, j.blob) {
            (false, false) => b"json_group_array",
            (false, true) => b"jsonb_group_array",
            (true, false) => b"json_group_object",
            (true, true) => b"jsonb_group_object",
        },
        // (Named by the caller, from the registry.)
        #[cfg(feature = "functions")]
        K::User(_) => b"",
    }
}

/// The direct operands of `e` (not into subqueries).
fn children<'x>(e: &'x RExpr, out: &mut AVec<&'x RExpr>) {
    match e {
        RExpr::Binary(_, a, b) | RExpr::Like(a, b, _) => {
            out.push(a);
            out.push(b);
        }
        RExpr::Neg(a)
        | RExpr::Pos(a)
        | RExpr::Not(a)
        | RExpr::IsNull(a, _)
        | RExpr::Cast(a, _)
        | RExpr::Collate(a, ..)
        | RExpr::InSub(a, ..) => out.push(a),
        RExpr::InList(x, l, ..) => {
            out.push(x);
            for i in l.iter() {
                out.push(i);
            }
        }
        RExpr::Between(x, a, b, _) => {
            out.push(x);
            out.push(a);
            out.push(b);
        }
        RExpr::Case {
            base,
            whens,
            otherwise,
        } => {
            if let Some(b) = base {
                out.push(b);
            }
            for (w, t) in whens.iter() {
                out.push(w);
                out.push(t);
            }
            if let Some(o) = otherwise {
                out.push(o);
            }
        }
        RExpr::Scalar(_, a) | RExpr::Win(_, a) | RExpr::Agg { args: a, .. } => {
            for x in a.iter() {
                out.push(x);
            }
        }
        _ => {}
    }
}

/// A multi-row VALUES: the pin's VALUES co-routine (`SCAN n-ROW
/// VALUES CLAUSE`), or, when a row holds a subquery, its chain of
/// one-row selects (`SCAN n CONSTANT ROWS`).
fn values_line(w: &mut Walk<'_>, parent: i64, rows: &[AVec<RExpr>]) {
    let mut found: AVec<&RExpr> = AVec::new();
    for r in rows.iter() {
        for e in r.iter() {
            subs(e, &mut found);
        }
    }
    let n = rows.len() as u32;
    if found.is_empty() {
        w.add_n(parent, b"SCAN ", n, b"-ROW VALUES CLAUSE");
    } else {
        w.add_n(parent, b"SCAN ", n, b" CONSTANT ROWS");
    }
}

/// Whether `ix` is a WITHOUT ROWID table's clustered PRIMARY KEY.
#[cfg(feature = "expr_index")]
fn clustered(ix: &crate::schema::IndexDef) -> bool {
    #[cfg(feature = "without_rowid")]
    {
        ix.clustered
    }
    #[cfg(not(feature = "without_rowid"))]
    {
        let _ = ix;
        false
    }
}

/// A DISTINCT core read through a one-row rowid lookup (see `body`).
fn one_row_distinct(c: &Core<'_>) -> bool {
    #[cfg(feature = "expr_index")]
    {
        c.distinct
            && c.sources.len() == 1
            && c.sources
                .first()
                .and_then(|s| s.access.as_deref())
                .is_some_and(|a| a.root == 0 && !a.eq.is_empty() && a.eq.iter().all(|p| !p.is_in))
    }
    #[cfg(not(feature = "expr_index"))]
    {
        let _ = c;
        false
    }
}

/// A select's number as the pin's `Select` node of it carries it:
/// a compound's is its last core's.
fn last_sel(p: &SubPlan) -> u32 {
    p.compound.as_slice().last().map_or(p.sel, |(_, t)| t.sel)
}

/// Whether every comparison of `x IN (SELECT ...)` is BINARY: the pin
/// builds the IN operator's Bloom filter only then (probed: a NOCASE
/// left column, or `x COLLATE NOCASE IN (...)`, has none).
fn in_binary(x: &RExpr, p: &SubPlan) -> bool {
    crate::query::in_pairs(x, p).iter().all(|(l, r)| {
        let c = match r {
            Some(r) => crate::query::binary_coll(l, r),
            None => crate::query::expr_coll(l).unwrap_or_default(),
        };
        c == crate::record::Coll::Binary
    })
}

/// The plan walk.
#[cfg_attr(not(feature = "expr_index"), allow(dead_code))]
pub(super) struct Walk<'a> {
    cat: &'a Catalog,
    ca: &'a Arena,
    /// The application-defined functions, for their names.
    #[cfg_attr(not(feature = "functions"), allow(dead_code))]
    calls: crate::query::Calls<'a>,
    rows: EqpRows,
    /// The largest select number of the statement's own selects, and
    /// of all of them (view copies included): the pass that renders
    /// numbers them after both (see `SelectStmt::sel`).
    parsed: u32,
    all: u32,
    /// The next window co-routine number.
    win: u32,
    /// Subqueries already shown, and shared materializations.
    seen: AVec<usize>,
    /// The subqueries an earlier loop of the join probed with, by a
    /// term it took through an equivalence: the term itself, coded at
    /// its own table's loop, runs them again (`planner`).
    #[cfg(feature = "planner")]
    again: AVec<usize>,
    /// The terms being shown are a RIGHT JOIN's no-match loop's, which
    /// runs a correlated subquery again too (`planner`).
    #[cfg(feature = "planner")]
    no_match: bool,
    /// Where the compound just shown left the pin's explain stack, when
    /// not at its caller's node (`compound`).
    leak: Option<i64>,
    mats: AVec<u32>,
    /// The statement is an `UPDATE ... FROM` (the pin's co-routine rule).
    update_from: bool,
    /// The subqueries being shown are an index loop's IN probes (no
    /// Bloom filter of the IN operator; v0.17).
    probing: bool,
    /// The select shown next fills an IN operator's set that has a
    /// Bloom filter (v0.17 `order_eqp`; `blooms`).
    bloom: bool,
    /// The statement's own catalog, then (v0.17, `attach`) the TEMP
    /// database's and each attached database's, in main's numbering
    /// (`Connection::src_db`), and each external source's database:
    /// a loop over another database's table is described with that
    /// database's catalog (`cat_of`).
    #[cfg(feature = "attach")]
    dbs: AVec<Option<(&'a Catalog, &'a Arena)>>,
    #[cfg(feature = "attach")]
    exts: AVec<u8>,
}

/// View copies are numbered from here (`cte::Expander`), then shown
/// after the statement's own selects.
pub(super) const VIEW_SEL: u32 = 0x4000_0000;

impl<'a> Walk<'a> {
    pub(super) fn new(cat: &'a Catalog, ca: &'a Arena, calls: crate::query::Calls<'a>) -> Walk<'a> {
        Walk {
            cat,
            ca,
            calls,
            rows: AVec::new(),
            parsed: 0,
            all: 0,
            win: 0,
            seen: AVec::new(),
            #[cfg(feature = "planner")]
            again: AVec::new(),
            #[cfg(feature = "planner")]
            no_match: false,
            leak: None,
            mats: AVec::new(),
            update_from: false,
            probing: false,
            bloom: false,
            #[cfg(feature = "attach")]
            dbs: AVec::new(),
            #[cfg(feature = "attach")]
            exts: AVec::new(),
        }
    }

    /// The catalog that describes source `sp`'s table (v0.17,
    /// `attach`: `dbs`).
    #[cfg(feature = "attach")]
    fn cat_of(&self, sp: &SubSource) -> (&'a Catalog, &'a Arena) {
        let db = match usize::from(sp.ext).checked_sub(1) {
            _ if !sp.temp => 0,
            None => 1,
            Some(k) => self.exts.as_slice().get(k).copied().unwrap_or(0),
        };
        match self.dbs.as_slice().get(usize::from(db)) {
            Some(Some(c)) => *c,
            _ => (self.cat, self.ca),
        }
    }

    /// Describe with source `sp`'s catalog (`cat_of`) until `leave`.
    #[cfg(feature = "attach")]
    fn enter(&mut self, sp: &SubSource) -> (&'a Catalog, &'a Arena) {
        let was = (self.cat, self.ca);
        (self.cat, self.ca) = self.cat_of(sp);
        was
    }

    /// Run `f` twice: once to learn the select numbers in use, then
    /// to render with window co-routines numbered after them.
    pub(super) fn run(mut self, f: &dyn Fn(&mut Walk<'a>)) -> EqpRows {
        f(&mut self);
        let extra = self.all.saturating_sub(VIEW_SEL);
        self.win = self.parsed.saturating_add(extra);
        self.rows = AVec::new();
        self.seen = AVec::new();
        self.mats = AVec::new();
        f(&mut self);
        self.rows
    }

    /// A select number as the pin shows it.
    fn shown(&mut self, sel: u32) -> u32 {
        if sel > VIEW_SEL {
            self.all = self.all.max(sel);
            self.parsed.saturating_add(sel - VIEW_SEL)
        } else {
            self.parsed = self.parsed.max(sel);
            sel
        }
    }

    fn add(&mut self, parent: i64, parts: &[&[u8]]) -> i64 {
        let mut d = AVec::new();
        for p in parts {
            d.extend_from_slice(p);
        }
        let id = self.rows.len() as i64 + 1;
        self.rows.push((id, parent, d));
        id
    }

    fn add_n(&mut self, parent: i64, head: &[u8], n: u32, tail: &[u8]) -> i64 {
        let mut d = AVec::new();
        d.extend_from_slice(head);
        num(&mut d, u64::from(n), false);
        d.extend_from_slice(tail);
        self.add(parent, &[d.as_slice()])
    }

    /// A whole select statement under `parent`.
    pub(super) fn select_qp(&mut self, qp: &QueryPlan, parent: i64) {
        let s = sel_of_qp(qp);
        self.select(&s, parent);
    }

    pub(super) fn select_sub(&mut self, p: &SubPlan, parent: i64) {
        let s = sel_of_sub(p);
        self.select(&s, parent);
    }

    fn select(&mut self, s: &Sel<'_>, parent: i64) {
        let bloom = core::mem::take(&mut self.bloom);
        self.leak = None;
        for e in s.limit.iter().chain(s.offset.iter()) {
            self.exprs(core::slice::from_ref(*e), parent, &[]);
        }
        let n = s.cores.len();
        if n == 1 {
            if let Some((_, c)) = s.cores.as_slice().first() {
                let from = self.rows.len();
                self.core(c, parent, true);
                self.blooms(bloom, parent, from, 1);
            }
            return;
        }
        // A VALUES chain of one-row selects throughout is one line
        // (the pin's `multiSelectValues`, v0.17), of one row under a
        // LIMIT (a scalar / EXISTS subquery's: its `bShowAll`).
        if s.cores
            .iter()
            .all(|(op, c)| c.vchain && *op == CompoundOp::UnionAll)
        {
            if s.limit.is_some() {
                self.add(parent, &[b"SCAN 1 CONSTANT ROW"]);
            } else {
                self.add_n(parent, b"SCAN ", n as u32, b" CONSTANT ROWS");
            }
            for (_, c) in s.cores.iter() {
                self.shown(c.sel);
                for r in c.values.iter() {
                    self.exprs(r.as_slice(), parent, &[]);
                }
            }
            self.blooms(bloom, parent, self.rows.len(), n);
            return;
        }
        // (A COLLATE in the ORDER BY: `convertCompoundSelectToSubquery`.)
        let mut name = AVec::new();
        let mut under = parent;
        if s.sub.is_some() {
            let sel = s.cores.as_slice().last().map_or(0, |(_, c)| c.sel);
            name.extend_from_slice(b"(subquery-");
            let n = self.shown(sel);
            num(&mut name, u64::from(n), false);
            name.push(b')');
            under = self.add(parent, &[b"CO-ROUTINE ", name.as_slice()]);
        }
        let merged = s.comp_order > 0 && s.sub.is_none();
        let at = self.compound(
            s,
            (0, n - 1),
            (merged, false),
            bloom && s.sub.is_none(),
            under,
        );
        if let Some(done) = s.sub {
            self.add(parent, &[b"SCAN ", name.as_slice()]);
            self.sorter(parent, s.comp_order, done);
            return;
        }
        self.leak = Some(at).filter(|at| *at != self.up(parent));
    }

    /// The IN operator's Bloom filter lines under `parent` (`bloom`:
    /// the select fills one; v0.17): the pin's `CREATE BLOOM FILTER`
    /// once per place that writes the set's rows as they come — `n`
    /// one-row selects, a core's loop (not under a sorter of its ORDER
    /// BY: the sorted rows are written without the filter), or a
    /// merge's output routines (two for UNION / UNION ALL, one for
    /// INTERSECT / EXCEPT).
    fn blooms(&mut self, bloom: bool, parent: i64, from: usize, n: usize) {
        let sorted = self.rows.as_slice().get(from..).is_some_and(|r| {
            r.iter().any(|(_, p, d)| {
                *p == parent
                    && d.as_slice().starts_with(b"USE TEMP B-TREE FOR")
                    && d.as_slice().ends_with(b"ORDER BY")
            })
        });
        if !bloom || sorted {
            return;
        }
        // (A DISTINCT's temp b-tree line comes after the loop is
        // coded, the filter's inside it: the filter goes first.)
        let last = self.rows.as_mut_slice().last_mut();
        let distinct: &[u8] = b"USE TEMP B-TREE FOR DISTINCT";
        let moved = match last {
            Some((_, p, d)) if *p == parent && d.as_slice() == distinct => {
                d.clear();
                d.extend_from_slice(b"CREATE BLOOM FILTER");
                true
            }
            _ => false,
        };
        for _ in usize::from(moved)..n {
            self.add(parent, &[b"CREATE BLOOM FILTER"]);
        }
        if moved {
            self.add(parent, &[distinct]);
        }
    }

    /// The compound of cores `lo..=hi`, all of them (`merged`: under
    /// the statement's ORDER BY) or those one flattened reader became;
    /// returns the parent what follows it goes under. The pin merges
    /// it up to its last operator other than UNION ALL (all of it under
    /// an ORDER BY), as hipp's executor does (`session::run_compound`);
    /// the UNION ALL members after that are appended. `bloom`: it fills
    /// an IN operator's set with a Bloom filter (`blooms`).
    ///
    /// The node returned is the one the pin's explain stack is left at:
    /// it pops the compound's node and its caller's once the compound's
    /// last member is coded, but not for a flattened reader that other
    /// members follow (`next`: its last select has a `pNext`), whose
    /// node then stays open around them.
    fn compound(
        &mut self,
        s: &Sel<'_>,
        (lo, hi): (usize, usize),
        (merged, next): (bool, bool),
        bloom: bool,
        parent: i64,
    ) -> i64 {
        let ms = s.members(lo, hi);
        let ops = |j: usize| s.op((lo, hi), ms.as_slice(), j);
        let last = if merged {
            ms.len().saturating_sub(1)
        } else {
            (1..ms.len())
                .rev()
                .find(|j| ops(*j) != CompoundOp::UnionAll)
                .unwrap_or(0)
        };
        let ms = ms.as_slice();
        let mut up = parent;
        let Some(first) = ms.first() else {
            return up;
        };
        if last > 0 {
            // The merge key's length: the ORDER BY terms, and every
            // other column under an operator other than UNION ALL
            // (each merge node's own, `multiSelectByMerge`).
            let klen = if s.comp_order == 0 || s.sub.is_some() {
                usize::MAX
            } else {
                s.comp_order
            };
            self.merge_node(s, (lo, hi), ms.get(..=last).unwrap_or(&[]), klen, bloom, up);
            if last + 1 == ms.len() {
                return if next { up } else { self.up(up) };
            }
        } else {
            up = self.add(up, &[b"COMPOUND QUERY"]);
            let l = self.add(up, &[b"LEFT-MOST SUBQUERY"]);
            up = self.member(s, *first, true, bloom, l);
        }
        for (j, m) in ms.iter().enumerate().skip(last + 1) {
            let u = self.add(up, &[op_name(ops(j))]);
            up = self.member(s, *m, next || j + 1 < ms.len(), bloom, u);
        }
        if next { up } else { self.up(self.up(up)) }
    }

    /// The node `id` is under.
    fn up(&self, id: i64) -> i64 {
        usize::try_from(id - 1)
            .ok()
            .and_then(|i| self.rows.as_slice().get(i))
            .map_or(0, |r| r.1)
    }

    /// Member `lo..=hi` of an unmerged compound under its node
    /// `parent`; returns the node what follows goes under (`compound`).
    fn member(
        &mut self,
        s: &Sel<'_>,
        (lo, hi): (usize, usize),
        next: bool,
        bloom: bool,
        parent: i64,
    ) -> i64 {
        if lo < hi {
            return self.compound(s, (lo, hi), (false, next), bloom, parent);
        }
        if let Some((_, c)) = s.cores.as_slice().get(lo) {
            let from = self.rows.len();
            self.core(c, parent, true);
            self.blooms(bloom, parent, from, 1);
        }
        self.up(parent)
    }

    /// The merge of members `ms` of compound `range` under `parent`
    /// (the pin's `multiSelectByMerge` on the last; v0.17, #58): its
    /// key is `klen` terms long, every column under an operator other
    /// than UNION ALL. A chain of more than three members joined by one
    /// UNION / UNION ALL splits in the middle (`SQLITE_BalancedMerge`).
    fn merge_node(
        &mut self,
        s: &Sel<'_>,
        range: (usize, usize),
        ms: &[(usize, usize)],
        klen: usize,
        bloom: bool,
        parent: i64,
    ) {
        let Some(hi) = ms.len().checked_sub(1) else {
            return;
        };
        let op = s.op(range, ms, hi);
        let klen = if op == CompoundOp::UnionAll {
            klen
        } else {
            usize::MAX
        };
        let mut count = 1usize;
        if matches!(op, CompoundOp::Union | CompoundOp::UnionAll) {
            count += (1..=hi)
                .rev()
                .take_while(|j| s.op(range, ms, *j) == op)
                .count();
        }
        let split = if count <= 3 { hi } else { hi - (count - 1) / 2 };
        let m = self.add(parent, &[b"MERGE (", op_name(op), b")"]);
        let (left, right) = ms.split_at(split.min(ms.len()));
        for (side, part) in [(&b"LEFT"[..], left), (&b"RIGHT"[..], right)] {
            let at = self.add(m, &[side]);
            match part {
                [(a, b)] if a == b => {
                    if let Some((_, c)) = s.cores.as_slice().get(*a) {
                        self.core(c, at, false);
                        self.merge_sort(c, at, (klen, s.dups));
                    }
                }
                [(a, b)] => {
                    let inner = s.members(*a, *b);
                    self.merge_node(s, (*a, *b), inner.as_slice(), klen, false, at);
                }
                _ => self.merge_node(s, range, part, klen, false, at),
            }
        }
        let outs = match op {
            CompoundOp::Union | CompoundOp::UnionAll => 2,
            _ => 1,
        };
        self.blooms(bloom, m, self.rows.len(), outs);
    }

    /// A merged compound member's sort (hipp sorts each member).
    fn merge_sort(&mut self, c: &Core<'_>, parent: i64, (klen, dups): (usize, usize)) {
        // (A VALUES core's width is its rows'.)
        let width = match c.values.first() {
            Some(r) if c.items.is_empty() => r.len(),
            _ => c.items.len(),
        };
        let klen = if klen == usize::MAX {
            width + dups
        } else {
            klen
        };
        // (An aggregate without GROUP BY is one row: v0.17 fix.)
        if (c.values.len() <= 1 && c.sources.is_empty()) || (c.has_agg && c.group_by.is_empty()) {
            return;
        }
        // The merge key, when the member's lone loop delivers it
        // (`Connection::merge_core`).
        #[cfg(feature = "expr_index")]
        if c.sources.len() == 1
            && c.sources
                .first()
                .and_then(|s| s.access.as_deref())
                .is_some_and(|a| a.eqp.0 >= klen)
        {
            return;
        }
        let lone = c.sources.first().filter(|_| c.sources.len() == 1);
        // (A member the join planner laid out knows what its loops
        // deliver of the key.)
        #[cfg(feature = "planner")]
        let lone = lone.or_else(|| c.sources.first().filter(|s| s.eqp.joined));
        #[cfg(feature = "expr_index")]
        let done = lone
            .and_then(|s| s.access.as_deref())
            .map_or(0, |a| a.eqp.0);
        #[cfg(not(feature = "expr_index"))]
        let done = 0;
        let done = done.max(self.natural(lone));
        self.sorter(parent, klen, done);
    }

    /// `USE TEMP B-TREE FOR ORDER BY` for the `k - done` terms after
    /// the `done` a loop delivers.
    fn sorter(&mut self, parent: i64, k: usize, done: usize) {
        if done >= k {
            return;
        }
        let rest = k - done;
        if done == 0 {
            self.add(parent, &[b"USE TEMP B-TREE FOR ORDER BY"]);
        } else if rest == 1 {
            self.add(parent, &[b"USE TEMP B-TREE FOR LAST TERM OF ORDER BY"]);
        } else {
            self.add_n(
                parent,
                b"USE TEMP B-TREE FOR LAST ",
                rest as u32,
                b" TERMS OF ORDER BY",
            );
        }
    }

    /// One SELECT core; `own_order`: its ORDER BY is its own (not a
    /// merged compound member's).
    fn core(&mut self, c: &Core<'_>, parent: i64, own_order: bool) {
        self.shown(c.sel);
        // VALUES and FROM-less cores.
        if !c.values.is_empty() || c.sources.is_empty() {
            if c.values.len() > 1 {
                values_line(self, parent, c.values);
            } else {
                self.add(parent, &[b"SCAN CONSTANT ROW"]);
            }
            for r in c.values.iter() {
                self.exprs(r.as_slice(), parent, &[]);
            }
            // (A WHERE, a pushed term's, codes before the result.)
            if let Some(f) = c.filter {
                self.exprs(core::slice::from_ref(f), parent, &[]);
            }
            self.exprs(c.items, parent, &[]);
            return;
        }
        #[cfg(feature = "window")]
        {
            let mut classes: AVec<(usize, bool)> = AVec::new();
            win_classes(c.items, &mut classes);
            for (e, _) in c.order_by.iter() {
                win_classes(core::slice::from_ref(e), &mut classes);
            }
            if !classes.is_empty() {
                return self.window(c, parent, classes.as_slice());
            }
        }
        self.body(c, parent, own_order, c);
    }

    /// The window co-routines (v0.16, `window`): class 0 is computed
    /// over a co-routine computing class 1, and so on; the innermost
    /// one runs the core's loops. Each class with partition or order
    /// keys sorts its input.
    #[cfg(feature = "window")]
    fn window(&mut self, c: &Core<'_>, parent: i64, classes: &[(usize, bool)]) {
        let mut stack: AVec<(i64, u32)> = AVec::new();
        let mut p = parent;
        for _ in classes.iter() {
            self.win = self.win.saturating_add(1);
            let n = self.win;
            let mut d = AVec::new();
            d.extend_from_slice(b"CO-ROUTINE (subquery-");
            num(&mut d, u64::from(n), false);
            d.push(b')');
            let id = self.add(p, &[d.as_slice()]);
            stack.push((p, n));
            p = id;
        }
        // The innermost: the core without its ORDER BY.
        let inner = Core {
            sources: c.sources,
            items: &[],
            filter: c.filter,
            group_by: c.group_by,
            having: c.having,
            order_by: &[],
            distinct: false,
            has_agg: c.has_agg,
            values: &[],
            sel: c.sel,
            vchain: false,
        };
        self.body(&inner, p, false, c);
        // The innermost class's keys, which the loops may deliver.
        let first = c
            .sources
            .first()
            .filter(|_| !c.has_agg && c.group_by.is_empty())
            .filter(|_s| {
                #[cfg(feature = "planner")]
                let joined = _s.eqp.joined;
                #[cfg(not(feature = "planner"))]
                let joined = false;
                c.sources.len() == 1 || joined
            });
        #[cfg(feature = "expr_index")]
        let done = first
            .and_then(|s| s.access.as_deref())
            .map_or(0, |a| a.eqp.0);
        #[cfg(not(feature = "expr_index"))]
        let done = 0;
        let mut done = done.max(self.natural(first));
        // (An outer class reads the class inside it in that one's order.)
        let mut inner: AVec<(RExpr, crate::sql::SortOrder)> = AVec::new();
        for ((outer, n), (k, sorts)) in stack.iter().rev().zip(classes.iter().rev()) {
            let done = core::mem::take(&mut done);
            if *sorts {
                let keys =
                    crate::window::class_keys(c.items, c.order_by, Some(*k)).unwrap_or_default();
                // (All of its keys or none: `sqlite3WindowRewrite`.)
                let done = match leading(keys.as_slice(), inner.as_slice()) {
                    k if k == keys.len() => k,
                    _ => done,
                };
                self.sorter(p, keys.len(), done);
                inner = keys;
            } else {
                inner = AVec::new();
            }
            let mut d = AVec::new();
            d.extend_from_slice(b"SCAN (subquery-");
            num(&mut d, u64::from(*n), false);
            d.push(b')');
            self.add(*outer, &[d.as_slice()]);
            p = *outer;
        }
        self.exprs(c.items, parent, &[]);
        if c.distinct {
            self.add(parent, &[b"USE TEMP B-TREE FOR DISTINCT"]);
        }
        if !c.order_by.is_empty() {
            self.order_exprs(c, parent);
            // Rows leave the outermost class in its sort order, which
            // the pin knows satisfies an ORDER BY of its leading keys.
            let k0 = classes
                .first()
                .and_then(|(k, _)| crate::window::class_keys(c.items, c.order_by, Some(*k)))
                .unwrap_or_default();
            if leading(c.order_by, k0.as_slice()) < c.order_by.len() {
                self.add(parent, &[b"USE TEMP B-TREE FOR ORDER BY"]);
            }
        }
    }

    fn order_exprs(&mut self, c: &Core<'_>, parent: i64) {
        for (e, _) in c.order_by.iter() {
            self.exprs(core::slice::from_ref(e), parent, &[]);
        }
    }

    /// The table of a core the pin answers by counting a B-tree's
    /// entries (its `isSimpleCount`): `SELECT count(*) FROM t`, one
    /// table, no WHERE, GROUP BY or HAVING, no DISTINCT or FILTER.
    fn simple_count(&self, c: &Core<'_>) -> Option<&'a TableDef> {
        let [sp] = c.sources else { return None };
        let [
            RExpr::Agg {
                kind: crate::query::AggKind::Count,
                star: true,
                distinct: false,
                lvl: 0,
                ext: None,
                ..
            },
        ] = c.items
        else {
            return None;
        };
        if c.filter.is_some()
            || !c.group_by.is_empty()
            || c.having.is_some()
            || sp.derived.is_some()
        {
            return None;
        }
        #[cfg(feature = "vtab")]
        if sp.vt.is_some() {
            return None;
        }
        // (Another database's table: that one's name.)
        #[cfg(feature = "attach")]
        let cat = self.cat_of(sp).0;
        #[cfg(not(feature = "attach"))]
        let cat = self.cat;
        cat.tables.iter().find(|t| t.root == sp.root && sp.root > 1)
    }

    /// The aggregates' temp B-trees of core `c` (`agg_sorters`), in
    /// the pin's `aFunc` order: the result list's calls, then the
    /// ORDER BY's, then the HAVING's. A DISTINCT call whose one ORDER
    /// BY key is its argument deduplicates in its ORDER BY sorter.
    fn agg_lines(&mut self, c: &Core<'_>, parent: i64) {
        let mut aggs: AVec<&RExpr> = AVec::new();
        for e in c.items.iter() {
            agg_sorters(e, &mut aggs);
        }
        for (e, _) in c.order_by.iter() {
            agg_sorters(e, &mut aggs);
        }
        if let Some(h) = c.having {
            agg_sorters(h, &mut aggs);
        }
        for e in aggs.iter() {
            let RExpr::Agg {
                kind,
                distinct,
                ext,
                ..
            } = e
            else {
                continue;
            };
            let name = agg_name(*kind, ext.as_deref());
            #[cfg(feature = "functions")]
            let user = match (kind, self.calls.notes) {
                (crate::query::AggKind::User(f), Some(n)) => n.functions.name(*f),
                _ => AVec::new(),
            };
            #[cfg(feature = "functions")]
            let name = if user.is_empty() {
                name
            } else {
                user.as_slice()
            };
            let (order, unique) = ext
                .as_ref()
                .map_or((false, false), |x| (!x.order.is_empty(), x.unique));
            // A min() / max() query (v0.17, `planner`): no sorter
            // for its ORDER BY, nor for its DISTINCT when the loops
            // deliver the argument's order.
            #[cfg(feature = "planner")]
            let mm = c.sources.first().map_or(0, |s| s.eqp.minmax);
            #[cfg(not(feature = "planner"))]
            let mm = 0u8;
            if *distinct && !unique && mm != 2 {
                self.add(parent, &[b"USE TEMP B-TREE FOR ", name, b"(DISTINCT)"]);
            }
            if order && mm == 0 {
                self.add(parent, &[b"USE TEMP B-TREE FOR ", name, b"(ORDER BY)"]);
            }
        }
    }

    /// A core's loops, subqueries and sorters; `aggs`: the core whose
    /// aggregates these loops feed (`c` itself, or the core a window
    /// co-routine computes).
    fn body(&mut self, c: &Core<'_>, mut parent: i64, own_order: bool, aggs: &Core<'_>) {
        // The aggregates' sorters open before the loop without a GROUP
        // BY, and with one where each group's accumulators are reset:
        // after the loop, the GROUP BY sorter and the result columns
        // (v0.16 review fix: `f(ORDER BY)` was never shown, and a
        // grouped `f(DISTINCT)` came first).
        if c.group_by.is_empty() {
            self.agg_lines(aggs, parent);
        }
        // The subqueries an access path probes with: shown with its
        // loop, not again with the WHERE.
        let mut probes: AVec<usize> = AVec::new();
        // FROM subqueries, views and CTEs first.
        let n = c.sources.len();
        let ltorj = c.sources.iter().any(|s| s.kind.pads_left());
        // (In FROM-clause order, where the join planner reordered the
        // sources: v0.17, `planner`.)
        let mut from: AVec<&SubSource> = AVec::new();
        for sp in c.sources.iter() {
            from.push(sp);
        }
        #[cfg(feature = "planner")]
        crate::arena::sort_by(from.as_mut_slice(), &mut |a, b| {
            a.eqp.from_pos.cmp(&b.eqp.from_pos)
        });
        let from = from;
        for (i, sp) in from.iter().copied().enumerate() {
            let Some(d) = sp.derived.as_deref() else {
                continue;
            };
            #[cfg(any(feature = "json", feature = "vtab"))]
            if sp.tvf != 0 {
                continue;
            }
            if sp.eqp.mat.as_slice() == b"\0" {
                continue;
            }
            // The pin's `fromClauseTermCanBeCoroutine`, as far as the
            // position goes.
            let at = !ltorj
                && if i == 0 {
                    n == 1
                        || from
                            .as_slice()
                            .get(1)
                            .is_some_and(|s| s.kind == JoinKind::Cross)
                        || !self.update_from
                } else {
                    // (No LEFT or CROSS JOIN up to it, and no FROM
                    // subquery before it: v0.17 fix, CROSS JOIN.)
                    !self.update_from
                        && from.iter().take(i + 1).enumerate().all(|(j, s)| {
                            !matches!(s.kind, JoinKind::Left | JoinKind::Full | JoinKind::Cross)
                                && (j == i || s.derived.is_none())
                        })
                };
            if d.mat != 0 {
                if self.mats.iter().any(|m| *m == d.mat) {
                    continue;
                }
                self.mats.push(d.mat);
            }
            let co = d.mat == 0 && at;
            let mut h = AVec::new();
            h.extend_from_slice(if co { b"CO-ROUTINE " } else { b"MATERIALIZE " });
            self.sub_name(&mut h, sp.eqp.mat.as_slice(), d);
            let id = self.add(parent, &[h.as_slice()]);
            match d.rec {
                Some(r) => {
                    let mut s = sel_of_sub(d);
                    let split = r.split.min(s.cores.len());
                    let mut steps = Sel {
                        cores: AVec::new(),
                        nest: &[],
                        comp_order: 0,
                        dups: 0,
                        sub: None,
                        limit: None,
                        offset: None,
                    };
                    while s.cores.len() > split {
                        if let Some(c) = s.cores.pop() {
                            steps.cores.insert(0, c);
                        }
                    }
                    (s.comp_order, s.dups) = (0, 0);
                    let st = self.add(id, &[b"SETUP"]);
                    self.select(&s, st);
                    let rs = self.add(id, &[b"RECURSIVE STEP"]);
                    self.select(&steps, rs);
                }
                None => {
                    self.select_sub(d, id);
                    parent = self.leak.take().unwrap_or(parent);
                }
            }
        }
        let count_of = self.simple_count(c);
        // A join's WHERE terms with subqueries are shown after the loop
        // that makes them computable, where the pin codes them (v0.17,
        // `planner`): per term, that loop's position.
        #[cfg(feature = "planner")]
        let mut wterms: AVec<(&RExpr, usize)> = AVec::new();
        #[cfg(feature = "planner")]
        if n > 1
            && let Some(f) = c.filter
        {
            let mut parts: AVec<&RExpr> = AVec::new();
            crate::xplan::conjuncts(f, &mut parts);
            // (Not before the last RIGHT JOIN: `whereExprIsReady`.)
            let right = c.sources.iter().rposition(|s| s.kind.pads_left());
            for p in parts.iter() {
                let mut at = right.unwrap_or(0);
                for (j, sj) in c.sources.iter().enumerate() {
                    let band = crate::query::RefRange {
                        w: (sj.eqp.base, sj.eqp.base + sj.ncols),
                        s: (sj.eqp.src_end.saturating_sub(1), sj.eqp.src_end),
                    };
                    if crate::query::expr_refs_range(p, &band) {
                        at = at.max(j);
                    }
                }
                wterms.push((p, at));
            }
        }
        // A min() / max() query (the pin's `minMaxQuery`): its FROM
        // subqueries' and virtual tables' loops print SEARCH too
        // (v0.17 review fix).
        #[cfg(feature = "planner")]
        let mm_core = c.has_agg
            && c.having.is_none()
            && count_of.is_none()
            && crate::xmulti::minmax(c.items, c.order_by, !c.group_by.is_empty(), &|_| true)
                .is_some();
        #[cfg(feature = "planner")]
        let first_seen = self.seen.len();
        for (i, sp) in c.sources.iter().enumerate() {
            #[cfg(feature = "planner")]
            if sp.eqp.omit {
                continue;
            }
            #[cfg(feature = "planner")]
            let mut shown_before: AVec<usize> = AVec::new();
            #[cfg(feature = "planner")]
            for id in self.seen.iter().skip(first_seen) {
                shown_before.push(*id);
            }
            let mut line = AVec::new();
            self.loop_line(sp, &mut line, &mut probes);
            // The pin's count(*) loop names the table itself, never an
            // alias or schema (v0.16 review fix); `COUNT_MARK` keeps a
            // routed statement's qualifier off it (`requalify`).
            if let Some(t) = count_of {
                let mut shown = AVec::new();
                self.scan_name(sp, &mut shown);
                let tail = line
                    .as_slice()
                    .get(shown.len().saturating_add(5)..)
                    .unwrap_or(&[]);
                let mut l = copy_vec(b"SCAN ");
                #[cfg(feature = "attach")]
                let ca = self.cat_of(sp).1;
                #[cfg(not(feature = "attach"))]
                let ca = self.ca;
                l.extend_from_slice(handle_bytes(ca, t.name));
                l.extend_from_slice(tail);
                l.push(COUNT_MARK);
                line = l;
            }
            // A min() / max() query's loops all print SEARCH (v0.17,
            // `planner`; the pin's `WHERE_ORDERBY_MIN` / `_MAX`).
            #[cfg(feature = "planner")]
            if (sp.eqp.minmax != 0 || mm_core) && line.as_slice().starts_with(b"SCAN ") {
                let mut l = copy_vec(b"SEARCH ");
                l.extend_from_slice(line.as_slice().get(5..).unwrap_or(&[]));
                #[cfg(feature = "attach")]
                let cat = self.cat_of(sp).0;
                #[cfg(not(feature = "attach"))]
                let cat = self.cat;
                let wr_pk = sp.derived.is_none()
                    && cat
                        .tables
                        .iter()
                        .find(|t| t.root == sp.root)
                        .is_some_and(|t| !t.has_rowid())
                    && !l.as_slice().windows(7).any(|w| w == b" USING ");
                if wr_pk {
                    l.extend_from_slice(b" USING PRIMARY KEY");
                }
                line = l;
            }
            #[cfg(feature = "planner")]
            let multi = sp.access.as_deref().and_then(|a| a.or.as_deref());
            #[cfg(not(feature = "planner"))]
            let multi: Option<()> = None;
            if i > 0 && sp.kind.pads_right() && multi.is_none() {
                line.extend_from_slice(b" LEFT-JOIN");
            }
            // The Bloom filters built before this loop (v0.17,
            // `planner`): its own, and those pulled down to it.
            #[cfg(feature = "planner")]
            for (q, sq) in c.sources.iter().enumerate() {
                if sp.eqp.bloom_lines & (1u64 << q) != 0 {
                    let mut b = AVec::new();
                    #[cfg(feature = "attach")]
                    let was = self.enter(sq);
                    self.bloom_line(sq, &mut b);
                    #[cfg(feature = "attach")]
                    {
                        (self.cat, self.ca) = was;
                    }
                    self.add(parent, &[b.as_slice()]);
                }
            }
            // An automatic index's Bloom filter (v0.17, `planner`).
            #[cfg(feature = "planner")]
            if let Some(ai) = sp.access.as_deref().and_then(|a| a.auto.as_deref())
                && ai.bloom
            {
                let mut b = copy_vec(b"BLOOM FILTER ON ");
                self.scan_name(sp, &mut b);
                b.push(b' ');
                self.auto_keys(sp, ai, &mut b);
                self.add(parent, &[b.as_slice()]);
            }
            let id = self.add(parent, &[line.as_slice()]);
            // A MULTI-INDEX OR loop's branches (v0.17, `planner`).
            #[cfg(feature = "planner")]
            if let Some(o) = multi {
                self.or_branches(sp, o, id, i > 0 && sp.kind.pads_right());
            }
            #[cfg(not(feature = "planner"))]
            let _ = (id, multi);
            // An OR of full-text constraints: a filter per branch.
            #[cfg(feature = "fts5")]
            if let Some(v) = sp.vt.as_deref() {
                for (n, b) in (1u64..).zip(v.ors.iter()) {
                    let mut h = copy_vec(b"INDEX ");
                    num(&mut h, n, false);
                    let ix = self.add(id, &[h.as_slice()]);
                    let mut l = copy_vec(b"SCAN ");
                    self.scan_name(sp, &mut l);
                    vt_index(v.tab.module, b.0, b.1.as_slice(), &mut l);
                    self.add(ix, &[l.as_slice()]);
                }
            }
            #[cfg(feature = "expr_index")]
            if let Some(a) = sp.access.as_deref() {
                self.probe_subs(a, parent);
            }
            // A table-valued function's arguments' subqueries (v0.17
            // review fix: an IN argument's LIST SUBQUERY was lost).
            #[cfg(any(feature = "json", feature = "vtab"))]
            if sp.tvf != 0
                && let Some(r) = sp
                    .derived
                    .as_deref()
                    .and_then(|d| d.values.as_slice().first())
            {
                // (An IN argument's values drive the loop: no Bloom
                // filter.)
                self.probing = true;
                self.exprs(r.as_slice(), parent, &[]);
                self.probing = false;
            }
            if let Some(on) = &sp.on {
                self.exprs(core::slice::from_ref(on), parent, probes.as_slice());
            }
            #[cfg(feature = "planner")]
            {
                self.again = shown_before;
                for (p, at) in wterms.iter() {
                    if *at == i {
                        self.exprs(core::slice::from_ref(*p), parent, probes.as_slice());
                    }
                }
                self.again = AVec::new();
            }
        }
        #[cfg(not(feature = "planner"))]
        for (i, sp) in c.sources.iter().enumerate() {
            if i > 0 && sp.kind.pads_left() {
                let mut name = AVec::new();
                self.scan_name(sp, &mut name);
                let r = self.add(parent, &[b"RIGHT-JOIN ", name.as_slice()]);
                self.add(r, &[b"SCAN ", name.as_slice()]);
            }
        }
        #[cfg(feature = "planner")]
        let shown = !wterms.is_empty();
        #[cfg(not(feature = "planner"))]
        let shown = false;
        if let Some(f) = c.filter
            && !shown
        {
            self.exprs(core::slice::from_ref(f), parent, probes.as_slice());
        }
        // (A join the pin's planner ordered reports what it delivers
        // on its first loop: v0.17, `planner`.)
        #[cfg(feature = "planner")]
        let first = c.sources.first().filter(|s| n == 1 || s.eqp.joined);
        #[cfg(not(feature = "planner"))]
        let first = c.sources.first().filter(|_| n == 1);
        #[cfg(feature = "expr_index")]
        let acc = first.and_then(|s| s.access.as_deref());
        #[cfg(feature = "expr_index")]
        let delivered = acc.map_or(0, |a| a.eqp.0);
        #[cfg(not(feature = "expr_index"))]
        let delivered = 0usize;
        let delivered = delivered.max(self.natural(first));
        if !c.group_by.is_empty() {
            #[cfg(feature = "expr_index")]
            let grouped = acc.is_some_and(|a| a.groups);
            #[cfg(not(feature = "expr_index"))]
            let grouped = false;
            // (Or a lone FROM subquery's order delivers it: v0.17.)
            let grouped = grouped
                || self.natural(first) >= c.group_by.len()
                || first.is_some_and(|s| groups_adjacent(c.sources, c.group_by, s.eqp.base));
            if !grouped {
                self.add(parent, &[b"USE TEMP B-TREE FOR GROUP BY"]);
            }
            #[cfg(feature = "planner")]
            self.right_loops(c, parent, wterms.as_slice());
        }
        if let Some(h) = c.having {
            self.exprs(core::slice::from_ref(h), parent, &[]);
        }
        self.exprs(c.items, parent, &[]);
        if !c.group_by.is_empty() {
            self.agg_lines(aggs, parent);
        }
        #[cfg(feature = "planner")]
        if c.group_by.is_empty() && c.sources.iter().any(|s| s.kind.pads_left()) {
            if own_order && !c.has_agg {
                self.order_exprs(c, parent);
            }
            self.right_loops(c, parent, wterms.as_slice());
        }
        // The pin turns a DISTINCT whose ORDER BY is its result list
        // (any directions, default NULLS placements: `ob_grp`) into a
        // GROUP BY, which then delivers the ORDER BY.
        let as_group =
            c.distinct && !c.has_agg && c.group_by.is_empty() && super::ob_grp(c.items, c.order_by);
        // DISTINCT: delivered by the loop when the planner was given
        // it (no ORDER BY, no aggregate) or found the loop brings equal
        // rows together, or redundant (a rowid among the result columns
        // of a lone table).
        // (An aggregate without GROUP BY is one row, but the pin
        // still opens its DISTINCT table: v0.17 fix.)
        if c.distinct {
            let given = c.order_by.is_empty() && !c.has_agg;
            let unique = n == 1 && c.items.iter().any(|e| self.is_rowid(c.sources, e));
            #[cfg(feature = "expr_index")]
            let adjacent = acc.is_some_and(|a| a.eqp.3);
            #[cfg(not(feature = "expr_index"))]
            let adjacent = false;
            let adjacent = adjacent || first.is_some_and(|s| s.eqp.nat_distinct);
            let done = if c.has_agg && c.group_by.is_empty() {
                false
            } else if as_group {
                delivered >= c.items.len()
            } else {
                unique || adjacent || (given && delivered >= c.items.len())
            };
            if !done {
                self.add(parent, &[b"USE TEMP B-TREE FOR DISTINCT"]);
            }
        }
        if own_order && !c.order_by.is_empty() && (!as_group || one_row_distinct(c)) {
            self.order_exprs(c, parent);
            // An aggregate without GROUP BY is one row; a GROUP BY
            // the ORDER BY repeats sorts once — not in the other NULLs
            // placement, nor when the index delivering the groups
            // does not deliver it (v0.17 review fix).
            let single = c.has_agg && c.group_by.is_empty();
            let same_group = !c.group_by.is_empty()
                && crate::session::groups_sorted_at(
                    c.group_by,
                    c.order_by,
                    c.sources,
                    first.map_or(usize::MAX, |s| s.eqp.base),
                );
            let k = c.order_by.len();
            let done = if c.group_by.is_empty() && (!c.distinct || !c.has_agg) {
                delivered.min(k)
            } else {
                0
            };
            // A DISTINCT read through a one-row rowid lookup still sorts
            // for its ORDER BY on the pin (its group and distinct
            // logic sees no delivered order).
            let one_row = as_group && one_row_distinct(c);
            if one_row {
                self.sorter(parent, k, 0);
            } else if !single && !same_group {
                self.sorter(parent, k, done);
            }
        }
    }

    /// A MULTI-INDEX OR loop's branches under its line `id` (v0.17,
    /// `planner`): `INDEX n`, the subqueries its loop evaluates
    /// (its IN probes first), then its loop (`LEFT-JOIN` as the
    /// source's).
    #[cfg(feature = "planner")]
    fn or_branches(&mut self, sp: &SubSource, o: &crate::xmulti::OrAccess, id: i64, left: bool) {
        for sub in o.subs.iter() {
            let mut h = copy_vec(b"INDEX ");
            num(&mut h, u64::from(sub.n), false);
            let ix = self.add(id, &[h.as_slice()]);
            let mut skip: AVec<usize> = AVec::new();
            if let Some(a) = &sub.acc {
                self.probing = true;
                for p in a.eq.iter() {
                    if let Some(e) = &p.sub {
                        self.exprs(core::slice::from_ref(e), ix, &[]);
                        if let RExpr::InSub(_, s, _) = e {
                            skip.push(s.id);
                        }
                    }
                }
                self.probing = false;
            }
            self.exprs(core::slice::from_ref(&sub.cond), ix, skip.as_slice());
            let mut l = copy_vec(b"SCAN ");
            self.scan_name(sp, &mut l);
            if let Some(a) = &sub.acc {
                self.access(sp, a, &mut l);
            }
            if left {
                l.extend_from_slice(b" LEFT-JOIN");
            }
            self.add(ix, &[l.as_slice()]);
        }
    }

    /// The order terms a lone table read in its own order delivers
    /// (the planner leaves it without an access path;
    /// `xplan::natural_sat`), or a virtual table that consumes them.
    fn natural(&self, first: Option<&SubSource>) -> usize {
        // A virtual table that consumes the ORDER BY: fts5's rank /
        // rowid order, generate_series's value order.
        #[cfg(feature = "vtab")]
        if let Some(v) = first.and_then(|s| s.vt.as_deref()) {
            let consumed = match v.tab.module {
                #[cfg(feature = "fts5")]
                crate::vtab::Module::Fts5 => v.idx_num & 3 != 0,
                #[cfg(feature = "fts4")]
                crate::vtab::Module::Fts3 { .. } => !v.idx_str.is_empty(),
                #[cfg(feature = "fts4")]
                crate::vtab::Module::Fts4aux => v.ordered,
                crate::vtab::Module::Series => v.idx_num & 0x18 != 0,
                _ => false,
            };
            return if consumed { usize::MAX } else { 0 };
        }
        first.map_or(0, |s| s.eqp.natural)
    }

    /// Whether `e` is the rowid of the lone source.
    fn is_rowid(&self, srcs: &[SubSource], e: &RExpr) -> bool {
        let Some(s) = srcs.first() else { return false };
        if s.derived.is_some() {
            return false;
        }
        match e {
            RExpr::Rowid(_) => true,
            RExpr::Column(slot, ..) => s.rowid_alias.is_some_and(|a| a + s.eqp.base == *slot),
            _ => false,
        }
    }

    /// `name`, or `(subquery-n)` when it is empty — for a VALUES
    /// chain of one-row selects the pin's `0-ROW VALUES CLAUSE`
    /// (v0.17: its `u1.nRow` counts a co-routine's rows only).
    fn sub_name(&mut self, out: &mut AVec<u8>, name: &[u8], d: &SubPlan) {
        let sel = last_sel(d);
        if name.is_empty() && d.vchain && d.compound.iter().all(|(_, c)| c.vchain) {
            self.shown(sel);
            out.extend_from_slice(b"0-ROW VALUES CLAUSE");
        } else if name.is_empty() {
            out.extend_from_slice(b"(");
            // A parenthesised join (v0.17).
            #[cfg(feature = "nested_from")]
            out.extend_from_slice(if d.cols_in.is_empty() {
                b"subquery"
            } else {
                b"join"
            });
            #[cfg(not(feature = "nested_from"))]
            out.extend_from_slice(b"subquery");
            out.push(b'-');
            let n = self.shown(sel);
            num(out, u64::from(n), false);
            out.push(b')');
        } else {
            out.extend_from_slice(name);
        }
    }

    fn scan_name(&mut self, sp: &SubSource, out: &mut AVec<u8>) {
        match sp.derived.as_deref() {
            Some(d) => self.sub_name(out, sp.eqp.scan.as_slice(), d),
            None => out.extend_from_slice(sp.eqp.scan.as_slice()),
        }
    }

    /// Each RIGHT / FULL JOIN's no-match loop, coded where the pin ends
    /// the join's loops (`sqlite3WhereEnd`): a loop over its right side
    /// alone, which tests the WHERE clause's terms (`wterms`, each with
    /// the last source it reads) again, unless it is left of another.
    #[cfg(feature = "planner")]
    fn right_loops(&mut self, c: &Core<'_>, parent: i64, wterms: &[(&RExpr, usize)]) {
        for (i, sp) in c.sources.iter().enumerate() {
            if i == 0 || !sp.kind.pads_left() {
                continue;
            }
            let mut name = AVec::new();
            self.own_name(sp, &mut name);
            let r = self.add(parent, &[b"RIGHT-JOIN ", name.as_slice()]);
            let mut line = AVec::new();
            let mut lone = sp.clone();
            lone.access = lone.unmatched.take();
            let mut probes: AVec<usize> = AVec::new();
            self.loop_line(&lone, &mut line, &mut probes);
            let id = self.add(r, &[line.as_slice()]);
            self.again = self.seen.clone();
            self.no_match = true;
            if let Some(a) = lone.access.as_deref() {
                if let Some(o) = a.or.as_deref() {
                    self.or_branches(&lone, o, id, false);
                }
                self.probe_subs(a, r);
            }
            let last = !c.sources.iter().skip(i + 1).any(|s| s.kind.pads_left());
            for (p, at) in wterms.iter() {
                if last && *at <= i {
                    self.exprs(core::slice::from_ref(*p), r, probes.as_slice());
                }
            }
            self.no_match = false;
            self.again = AVec::new();
        }
    }

    /// The name a RIGHT JOIN's no-match loop gives its right side: the
    /// table's, view's or CTE's own, whatever its alias (v0.17,
    /// `planner`; smaller builds print the alias).
    #[cfg(feature = "planner")]
    fn own_name(&mut self, sp: &SubSource, out: &mut AVec<u8>) {
        #[cfg(feature = "attach")]
        let was = self.enter(sp);
        match sp.derived.as_deref() {
            Some(d) if sp.eqp.mat.as_slice() != b"\0" => {
                self.sub_name(out, sp.eqp.mat.as_slice(), d);
            }
            _ => match self.cat.tables.iter().find(|t| t.root == sp.root) {
                Some(t) if sp.derived.is_none() && sp.root > 1 => {
                    out.extend_from_slice(handle_bytes(self.ca, t.name));
                }
                _ => self.scan_name(sp, out),
            },
        }
        #[cfg(feature = "attach")]
        {
            (self.cat, self.ca) = was;
        }
    }

    /// The loop over one FROM source.
    fn loop_line(&mut self, sp: &SubSource, out: &mut AVec<u8>, probes: &mut AVec<usize>) {
        #[cfg(feature = "attach")]
        let was = self.enter(sp);
        self.loop_line_of(sp, out, probes);
        #[cfg(feature = "attach")]
        {
            (self.cat, self.ca) = was;
        }
        // A semi-join loop (v0.17, `planner`): `SEARCH t EXISTS ...`.
        #[cfg(feature = "planner")]
        if sp.exists {
            let mut nm = AVec::new();
            self.scan_name(sp, &mut nm);
            for head in [&b"SCAN "[..], &b"SEARCH "[..]] {
                let at = head.len() + nm.len();
                if out.as_slice().starts_with(head)
                    && out.as_slice().get(head.len()..at) == Some(nm.as_slice())
                {
                    out.replace_range(at, 0, b" EXISTS");
                    break;
                }
            }
        }
    }

    fn loop_line_of(&mut self, sp: &SubSource, out: &mut AVec<u8>, probes: &mut AVec<usize>) {
        out.extend_from_slice(b"SCAN ");
        self.scan_name(sp, out);
        #[cfg(feature = "vtab")]
        if let Some(v) = sp.vt.as_deref() {
            #[cfg(feature = "fts5")]
            if !v.ors.is_empty() {
                out.clear();
                out.extend_from_slice(b"MULTI-INDEX OR");
                return;
            }
            vt_index(v.tab.module, v.idx_num, v.idx_str.as_slice(), out);
            return;
        }
        #[cfg(any(feature = "json", feature = "vtab"))]
        if sp.tvf != 0 {
            // json_each / json_tree: the JSON argument, and the path.
            let n = sp
                .derived
                .as_deref()
                .and_then(|d| d.values.as_slice().first())
                .map_or(1, |r| match r.len() {
                    // (No JSON argument: a call whose argument reads
                    // a source past a CROSS JOIN, v0.17.)
                    0 => 0,
                    1 => 1,
                    _ => 3,
                });
            out.extend_from_slice(b" VIRTUAL TABLE INDEX ");
            num(out, n, false);
            out.push(b':');
            return;
        }
        // A VALUES co-routine read as the reader's own source (v0.17,
        // `planner`): `SEARCH n-ROW VALUES CLAUSE USING AUTOMATIC
        // COVERING INDEX (column1=?)` through an automatic index.
        // A FROM subquery read through an automatic index (v0.17,
        // `planner`): `SEARCH v USING AUTOMATIC COVERING INDEX ...`; a
        // VALUES co-routine read as the reader's own source, `SEARCH
        // n-ROW VALUES CLAUSE ...`.
        #[cfg(feature = "planner")]
        if sp.derived.is_some()
            && let Some(a) = sp.access.as_deref()
            && a.auto.is_some()
        {
            self.access(sp, a, out);
            return;
        }
        #[cfg(feature = "planner")]
        if sp.vclause {
            return;
        }
        if sp.eqp.mat.as_slice() == b"\0" {
            // A table-valued pragma function: the pin's pragma module
            // sets no index number.
            if sp
                .eqp
                .scan
                .as_slice()
                .get(..7)
                .is_some_and(|p| eq_ci(p, b"pragma_"))
            {
                out.extend_from_slice(b" VIRTUAL TABLE INDEX 0:");
            }
            return;
        }
        if sp.derived.is_some() || sp.rec != 0 {
            return;
        }
        #[cfg(feature = "expr_index")]
        if let Some(a) = sp.access.as_deref() {
            for p in a.eq.iter() {
                if let Some(RExpr::InSub(_, s, _)) = &p.sub {
                    probes.push(s.id);
                }
            }
            self.access(sp, a, out);
        }
        let _ = probes;
    }

    /// `BLOOM FILTER ON x (a=? AND b=?)` for a lookup loop's filter
    /// (v0.17, `planner`; `sqlite3WhereExplainBloomFilter`): the
    /// INTEGER PRIMARY KEY's name (or `rowid`), else the index's
    /// equality columns.
    #[cfg(feature = "planner")]
    fn bloom_line(&mut self, sp: &SubSource, out: &mut AVec<u8>) {
        out.extend_from_slice(b"BLOOM FILTER ON ");
        self.scan_name(sp, out);
        out.extend_from_slice(b" (");
        let Some(a) = sp.access.as_deref() else {
            return;
        };
        let n = a.bloom.as_ref().map_or(0, |k| k.len());
        let t = self.cat.tables.iter().find(|t| t.root == sp.root);
        let ix = self
            .cat
            .indexes
            .iter()
            .find(|i| i.root == a.root && a.root != 0);
        match (t, ix) {
            (Some(t), Some(i)) => {
                let mut keys: AVec<AVec<u8>> = AVec::new();
                self.key_names(t, i, &mut keys);
                for (k, name) in keys.iter().take(n).enumerate() {
                    if k > 0 {
                        out.extend_from_slice(b" AND ");
                    }
                    out.extend_from_slice(name.as_slice());
                    out.extend_from_slice(b"=?");
                }
            }
            (t, _) => {
                match t.and_then(|t| t.rowid_alias.and_then(|c| t.columns.as_slice().get(c))) {
                    Some(c) => out.extend_from_slice(handle_bytes(self.ca, c.name)),
                    None => out.extend_from_slice(b"rowid"),
                }
                out.extend_from_slice(b"=?");
            }
        }
        out.push(b')');
    }

    /// An automatic index's key: `(c=? AND d=?)` (v0.17,
    /// `planner`).
    #[cfg(feature = "planner")]
    fn auto_keys(&self, sp: &SubSource, ai: &crate::xplan::AutoIdx, out: &mut AVec<u8>) {
        #[cfg(feature = "attach")]
        let (cat, ca) = self.cat_of(sp);
        #[cfg(not(feature = "attach"))]
        let (cat, ca) = (self.cat, self.ca);
        let t = cat
            .tables
            .iter()
            .find(|t| t.root == sp.root && sp.derived.is_none());
        out.push(b'(');
        for (i, k) in ai.keys.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(b" AND ");
            }
            if let Some(c) = t.and_then(|t| t.columns.as_slice().get(k.col)) {
                out.extend_from_slice(handle_bytes(ca, c.name));
            } else if let Some(n) = sp
                .derived
                .as_deref()
                .and_then(|d| d.result_names.as_slice().get(k.col))
            {
                // (A FROM subquery's column, by its result name.)
                out.extend_from_slice(n.as_slice());
            }
            out.extend_from_slice(b"=?");
        }
        out.push(b')');
    }

    /// The index part of a loop's line.
    #[cfg(feature = "expr_index")]
    fn access(&mut self, sp: &SubSource, a: &crate::xplan::IdxAccess, out: &mut AVec<u8>) {
        #[cfg(feature = "attach")]
        let was = self.enter(sp);
        self.access_of(sp, a, out);
        #[cfg(feature = "attach")]
        {
            (self.cat, self.ca) = was;
        }
    }

    #[cfg(feature = "expr_index")]
    fn access_of(&mut self, sp: &SubSource, a: &crate::xplan::IdxAccess, out: &mut AVec<u8>) {
        #[cfg(feature = "planner")]
        if a.or.is_some() {
            out.truncate(0);
            out.extend_from_slice(b"MULTI-INDEX OR");
            return;
        }
        #[cfg(feature = "planner")]
        if let Some(ai) = a.auto.as_deref() {
            out.truncate(0);
            out.extend_from_slice(b"SEARCH ");
            self.scan_name(sp, out);
            out.extend_from_slice(if ai.partial {
                b" USING AUTOMATIC PARTIAL COVERING INDEX "
            } else {
                b" USING AUTOMATIC COVERING INDEX "
            });
            self.auto_keys(sp, ai, out);
            return;
        }
        let Some(t) = self.cat.tables.iter().find(|t| t.root == sp.root) else {
            return;
        };
        let constrained = !a.eq.is_empty() || a.lo.is_some() || a.hi.is_some() || a.eqp.2;
        let ix = self
            .cat
            .indexes
            .iter()
            .find(|i| i.root == a.root && a.root != 0);
        let mut keys: AVec<AVec<u8>> = AVec::new();
        match ix {
            None if t.has_rowid() => {
                if !constrained {
                    return;
                }
                out.truncate(0);
                out.extend_from_slice(b"SEARCH ");
                self.scan_name(sp, out);
                out.extend_from_slice(b" USING INTEGER PRIMARY KEY ");
                keys.push(copy_vec(b"rowid"));
                self.terms(a, keys.as_slice(), out);
                return;
            }
            Some(i) if !clustered(i) => {
                if constrained {
                    out.truncate(0);
                    out.extend_from_slice(b"SEARCH ");
                    self.scan_name(sp, out);
                }
                out.extend_from_slice(if a.eqp.1 {
                    b" USING COVERING INDEX "
                } else {
                    b" USING INDEX "
                });
                out.extend_from_slice(handle_bytes(self.ca, i.name));
                if !constrained {
                    return;
                }
                out.push(b' ');
                self.key_names(t, i, &mut keys);
            }
            _ => {
                // A WITHOUT ROWID table's own B-tree.
                if !constrained {
                    return;
                }
                let Some(pk) = self.pk_of(t) else {
                    return;
                };
                out.truncate(0);
                out.extend_from_slice(b"SEARCH ");
                self.scan_name(sp, out);
                out.extend_from_slice(b" USING PRIMARY KEY ");
                self.key_names(t, pk, &mut keys);
            }
        }
        self.terms(a, keys.as_slice(), out);
    }

    /// The line of an IN operator that reads its right-hand table in
    /// place of the subquery's values (the pin's `isCandidateForInOpt`
    /// and `sqlite3FindInIndex`; v0.17 review fix): an uncorrelated
    /// `SELECT cols FROM table` with no WHERE, GROUP BY, aggregate,
    /// LIMIT or compound, whose columns are the rowid (`USING ROWID
    /// SEARCH ON TABLE t FOR IN-OPERATOR`) or lead an index of the
    /// comparisons' collations (`USING INDEX i FOR IN-OPERATOR`; a
    /// UNIQUE one of exactly those columns when an index loop probes
    /// with the values), the affinities allowing it.
    #[cfg(feature = "planner")]
    fn in_index_of(&mut self, x: &RExpr, p: &SubPlan) -> Option<AVec<u8>> {
        #[cfg(feature = "attach")]
        let was = match p.sources.as_slice().first() {
            Some(sp) => self.enter(sp),
            None => (self.cat, self.ca),
        };
        let line = self.in_index(x, p);
        #[cfg(feature = "attach")]
        {
            (self.cat, self.ca) = was;
        }
        line
    }

    #[cfg(feature = "planner")]
    fn in_index(&self, x: &RExpr, p: &SubPlan) -> Option<AVec<u8>> {
        let (t, ix) = super::xindex::in_index_pick(
            self.cat,
            self.ca,
            x,
            p,
            (self.probing, p.sources.as_slice().first()?.eqp.base, &[]),
        )?;
        let mut line = AVec::new();
        match ix {
            None => {
                line.extend_from_slice(b"USING ROWID SEARCH ON TABLE ");
                line.extend_from_slice(handle_bytes(self.ca, t.name));
                line.extend_from_slice(b" FOR IN-OPERATOR");
            }
            Some(ix) => {
                line.extend_from_slice(b"USING INDEX ");
                line.extend_from_slice(handle_bytes(self.ca, ix.name));
                line.extend_from_slice(b" FOR IN-OPERATOR");
            }
        }
        Some(line)
    }

    /// A WITHOUT ROWID table's clustered PRIMARY KEY index.
    #[cfg(feature = "expr_index")]
    fn pk_of(&self, t: &TableDef) -> Option<&'a crate::schema::IndexDef> {
        let name = handle_bytes(self.ca, t.name);
        self.cat
            .indexes
            .iter()
            .find(|i| clustered(i) && eq_ci(handle_bytes(self.ca, i.table), name))
    }

    /// An index's key columns as the pin names them: the column, or
    /// `<expr>`; then the rowid, or a WITHOUT ROWID table's primary
    /// key columns the index does not hold.
    #[cfg(feature = "expr_index")]
    fn key_names(&self, t: &TableDef, ix: &crate::schema::IndexDef, keys: &mut AVec<AVec<u8>>) {
        let col = |c: usize| {
            t.columns
                .as_slice()
                .get(c)
                .map_or(AVec::new(), |c| copy_vec(handle_bytes(self.ca, c.name)))
        };
        for (i, k) in ix.columns.iter().enumerate() {
            let expr = ix
                .ext
                .as_ref()
                .is_some_and(|x| x.exprs.as_slice().get(i).is_some_and(|e| e.is_some()));
            keys.push(match (k.col, t.rowid_alias) {
                (Some(c), _) => col(c),
                // The INTEGER PRIMARY KEY column (the rowid).
                (None, Some(a)) if !expr => col(a),
                (None, None) if !expr => copy_vec(b"rowid"),
                _ => copy_vec(b"<expr>"),
            });
        }
        if clustered(ix) {
            return;
        }
        if t.has_rowid() {
            keys.push(copy_vec(b"rowid"));
        } else if let Some(pk) = self.pk_of(t) {
            for k in pk.columns.iter() {
                if !ix
                    .columns
                    .iter()
                    .any(|x| x.col == k.col && x.coll == k.coll)
                    && let Some(c) = k.col
                {
                    keys.push(col(c));
                }
            }
        }
    }

    /// `(a=? AND b>? AND b<?)`.
    #[cfg(feature = "expr_index")]
    fn terms(&self, a: &crate::xplan::IdxAccess, keys: &[AVec<u8>], out: &mut AVec<u8>) {
        out.push(b'(');
        let mut first = true;
        let mut sep = |out: &mut AVec<u8>| {
            if !first {
                out.extend_from_slice(b" AND ");
            }
            first = false;
        };
        #[cfg(feature = "planner")]
        let skip = a.skip;
        #[cfg(not(feature = "planner"))]
        let skip = 0;
        let k = a.eq.len() + skip;
        for (i, key) in keys.iter().take(k).enumerate() {
            sep(out);
            // A skip-scan's columns (v0.17, `planner`).
            if i < skip {
                out.extend_from_slice(b"ANY(");
                out.extend_from_slice(key.as_slice());
                out.push(b')');
                continue;
            }
            out.extend_from_slice(key.as_slice());
            out.extend_from_slice(b"=?");
        }
        let rk = if a.range_rowid {
            keys.last()
        } else {
            keys.get(k)
        };
        if let Some(rk) = rk {
            if a.lo.is_some() || a.eqp.2 {
                sep(out);
                out.extend_from_slice(rk.as_slice());
                out.extend_from_slice(b">?");
            }
            if a.hi.is_some() {
                sep(out);
                out.extend_from_slice(rk.as_slice());
                out.extend_from_slice(b"<?");
            }
        }
        out.push(b')');
    }

    /// The subqueries access path `a` probes with, coded with its
    /// loop: a scalar one in a probe's value or bound (v0.17 review
    /// fix), an IN's.
    #[cfg(feature = "expr_index")]
    fn probe_subs(&mut self, a: &crate::xplan::IdxAccess, parent: i64) {
        for p in a.eq.iter() {
            self.exprs(p.vals.as_slice(), parent, &[]);
            if let Some(e) = &p.sub {
                self.probing = true;
                self.exprs(core::slice::from_ref(e), parent, &[]);
                self.probing = false;
            }
        }
        for b in a.lo.iter().chain(a.hi.iter()) {
            self.exprs(core::slice::from_ref(&b.e), parent, &[]);
        }
    }

    /// The subqueries of `es`, each where it is evaluated (once per
    /// statement when uncorrelated), skipping those in `skip`.
    fn exprs(&mut self, es: &[RExpr], parent: i64, skip: &[usize]) {
        let mut found: AVec<&RExpr> = AVec::new();
        for e in es.iter() {
            subs(e, &mut found);
        }
        for e in found.iter() {
            let (p, list) = match e {
                RExpr::SubScalar(p) | RExpr::SubExists(p) => (p, false),
                RExpr::InSub(_, p, _) => (p, true),
                _ => continue,
            };
            #[cfg(feature = "planner")]
            let again = p.id != 0
                && (p.uncorrelated || self.no_match)
                && self.again.iter().any(|x| *x == p.id);
            #[cfg(not(feature = "planner"))]
            let again = false;
            if !again
                && (skip.contains(&p.id) || (p.id != 0 && self.seen.iter().any(|x| *x == p.id)))
            {
                continue;
            }
            self.seen.push(p.id);
            let n = self.shown(last_sel(p));
            // The IN operator reading a table's own rowids or index in
            // place of the subquery's values (the pin's
            // `sqlite3FindInIndex`; v0.17 review fix, `planner`).
            #[cfg(feature = "planner")]
            if let RExpr::InSub(x, ..) = e
                && let Some(line) = self.in_index_of(x, p)
            {
                self.add(parent, &[line.as_slice()]);
                continue;
            }
            let mut d = AVec::new();
            if again {
                d.extend_from_slice(if list {
                    b"REUSE LIST SUBQUERY "
                } else {
                    b"REUSE SUBQUERY "
                });
                num(&mut d, u64::from(n), false);
                self.add(parent, &[d.as_slice()]);
                continue;
            }
            if !p.uncorrelated {
                d.extend_from_slice(b"CORRELATED ");
            }
            d.extend_from_slice(if list {
                b"LIST SUBQUERY "
            } else {
                b"SCALAR SUBQUERY "
            });
            num(&mut d, u64::from(n), false);
            let id = self.add(parent, &[d.as_slice()]);
            let probing = core::mem::replace(&mut self.probing, false);
            // The IN operator's Bloom filter over an uncorrelated
            // subquery's values, unless an index loop probes with
            // them (v0.17 fix), or the comparison is not BINARY (v0.17
            // review fix); shown where its rows are written (`blooms`).
            self.bloom = list
                && p.uncorrelated
                && !probing
                && matches!(e, RExpr::InSub(x, ..) if in_binary(x, p));
            self.select_sub(p, id);
            self.bloom = false;
            self.probing = probing;
        }
    }

    /// The target loop of an UPDATE or DELETE.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write(
        &mut self,
        t: Option<&TableDef>,
        name: &[u8],
        #[cfg(feature = "expr_index")] access: Option<&crate::xplan::IdxAccess>,
        filter: Option<&RExpr>,
        from: &[SubSource],
        sets: &[RExpr],
        returning: &[RExpr],
    ) {
        let Some(t) = t else { return };
        let mut line = AVec::new();
        line.extend_from_slice(b"SCAN ");
        line.extend_from_slice(name);
        #[cfg(feature = "expr_index")]
        if let Some(a) = access {
            let sp = SubSource {
                root: t.root,
                ..placeholder(name)
            };
            self.access(&sp, a, &mut line);
        }
        #[cfg(not(feature = "expr_index"))]
        let _ = t;
        let id = self.add(0, &[line.as_slice()]);
        // A MULTI-INDEX OR loop's branches (v0.17, `planner`).
        #[cfg(feature = "planner")]
        if let Some(o) = access.and_then(|a| a.or.as_deref()) {
            let sp = SubSource {
                root: t.root,
                ..placeholder(name)
            };
            self.or_branches(&sp, o, id, false);
        }
        #[cfg(not(feature = "planner"))]
        let _ = id;
        #[cfg_attr(not(feature = "expr_index"), allow(unused_mut))]
        let mut probes: AVec<usize> = AVec::new();
        #[cfg(feature = "expr_index")]
        if let Some(a) = access {
            for p in a.eq.iter() {
                if let Some(RExpr::InSub(_, s, _)) = &p.sub {
                    probes.push(s.id);
                }
            }
            self.probe_subs(a, 0);
        }
        if !from.is_empty() {
            self.update_from = true;
            let c = Core {
                sources: from,
                items: &[],
                filter: None,
                group_by: &[],
                having: None,
                order_by: &[],
                distinct: false,
                has_agg: false,
                values: &[],
                sel: 0,
                vchain: false,
            };
            self.body(&c, 0, false, &c);
        }
        if let Some(f) = filter {
            self.exprs(core::slice::from_ref(f), 0, probes.as_slice());
        }
        self.exprs(sets, 0, &[]);
        self.exprs(returning, 0, &[]);
    }
}

impl<S: Storage> Connection<S> {
    /// How a write's loops show its target, table `name`, which it
    /// names by `h`: with main's qualifier where it is written (the name
    /// of another database's table gets its own back in `requalify`).
    pub(super) fn shown_target(
        &self,
        arena: &Arena,
        h: Option<crate::arena::ABytes>,
        name: &[u8],
    ) -> AVec<u8> {
        let mut out = AVec::new();
        #[cfg(all(feature = "error_text", feature = "attach"))]
        if self.alias.is_none()
            && !self.is_temp
            && let Some(q) = h.and_then(|h| arena.qualifier(h))
        {
            out.extend_from_slice(q);
            out.push(b'.');
        }
        #[cfg(not(all(feature = "error_text", feature = "attach")))]
        let _ = (arena, h);
        out.extend_from_slice(name);
        out
    }
}

/// A source with only a name, for an UPDATE's or DELETE's target.
#[cfg(feature = "expr_index")]
fn placeholder(name: &[u8]) -> SubSource {
    SubSource {
        root: 0,
        kind: JoinKind::Inner,
        on: None,
        rowid_alias: None,
        ncols: 0,
        affs: AVec::new(),
        defaults: AVec::new(),
        derived: None,
        gcols: None,
        rec: 0,
        #[cfg(any(feature = "json", feature = "vtab"))]
        tvf: 0,
        #[cfg(any(feature = "json", feature = "vtab"))]
        tvf_dead: AVec::new(),
        #[cfg(feature = "vtab")]
        vt: None,
        access: None,
        hint: crate::query::Hint::Any,
        temp: false,
        #[cfg(feature = "attach")]
        ext: 0,
        eqp: crate::query::EqpInfo {
            scan: copy_vec(name),
            ..Default::default()
        },
        #[cfg(feature = "planner")]
        exists: false,
        #[cfg(feature = "planner")]
        vclause: false,
        #[cfg(feature = "planner")]
        unmatched: None,
        #[cfg(feature = "planner")]
        nullable: false,
    }
}

/// How many leading terms of `keys` rows sorted by `by` come in.
#[cfg(feature = "window")]
fn leading(
    keys: &[(RExpr, crate::sql::SortOrder)],
    by: &[(RExpr, crate::sql::SortOrder)],
) -> usize {
    keys.iter()
        .zip(by.iter())
        .take_while(|((a, x), (b, y))| {
            x.desc == y.desc && x.nulls_first == y.nulls_first && crate::query::same_expr(a, b)
        })
        .count()
}

/// The window classes of `es` (v0.16, `window`): per class, whether
/// it sorts (has PARTITION BY or ORDER BY terms).
#[cfg(feature = "window")]
fn win_classes(es: &[RExpr], out: &mut AVec<(usize, bool)>) {
    for e in es.iter() {
        if let RExpr::Win(call, _) = e {
            let sorts = call.npart > 0 || !call.order.is_empty();
            match out
                .as_mut_slice()
                .iter_mut()
                .find(|(k, _)| *k == call.class)
            {
                Some(x) => x.1 |= sorts,
                None => {
                    let at = out.iter().position(|(k, _)| *k > call.class);
                    match at {
                        Some(i) => out.insert(i, (call.class, sorts)),
                        None => out.push((call.class, sorts)),
                    }
                }
            }
        }
        let mut kids: AVec<&RExpr> = AVec::new();
        children(e, &mut kids);
        for k in kids.iter() {
            win_classes(core::slice::from_ref(*k), out);
        }
    }
}

/// The rows of the plan `plan` of statement `ast` (see the module
/// docs). `Plan::Temp` / `Plan::Att` are described by the database
/// that runs them (`Statement::eqp_rows`).
pub(super) fn describe<S: Storage>(
    w: &mut Walk<'_>,
    plan: &Plan,
    ast: &Ast,
    arena: &Arena,
    conn: &Connection<S>,
) {
    let ast = match ast {
        Ast::With { body, .. } => body.as_ref(),
        a => a,
    };
    let ca = &conn.catalog_arena;
    let table = |root: u32| conn.catalog.tables.iter().find(|t| t.root == root);
    // The target's name as the loop shows it: the alias, else the
    // table's name.
    let target = |root: u32, alias: Option<crate::arena::ABytes>| -> AVec<u8> {
        match (alias, table(root)) {
            (Some(a), _) => copy_vec(handle_bytes(arena, a)),
            (None, Some(t)) => {
                let h = match ast {
                    Ast::Update { table, .. } | Ast::Delete { table, .. } => Some(*table),
                    _ => None,
                };
                conn.shown_target(arena, h, handle_bytes(ca, t.name))
            }
            (None, None) => AVec::new(),
        }
    };
    match plan {
        Plan::Query(qp) => w.select_qp(qp, 0),
        Plan::Scan { access, .. } => {
            let name = match ast {
                Ast::Select(s) => s
                    .from
                    .as_slice()
                    .first()
                    .map_or(AVec::new(), |f| source_names(f, arena).0),
                _ => AVec::new(),
            };
            // The lookup a `WHERE col = literal` became (v0.16 review
            // fix: a secondary-index lookup, and the one a NULL or
            // non-numeric literal short-circuits, printed as SCAN).
            let (rowid, ix) = legacy_lookup(conn, ast, arena, access);
            if rowid {
                w.add(
                    0,
                    &[
                        b"SEARCH ",
                        name.as_slice(),
                        b" USING INTEGER PRIMARY KEY (rowid=?)",
                    ],
                );
            } else if let Some((ix, col)) = ix {
                w.add(
                    0,
                    &[
                        b"SEARCH ",
                        name.as_slice(),
                        b" USING INDEX ",
                        ix.as_slice(),
                        b" (",
                        col.as_slice(),
                        b"=?)",
                    ],
                );
            } else {
                w.add(0, &[b"SCAN ", name.as_slice()]);
            }
        }
        Plan::Update {
            #[cfg(feature = "expr_index")]
            access,
            root,
            sets,
            filter,
            from_sources,
            returning,
            #[cfg(feature = "planner")]
            from_join,
            #[cfg(feature = "nested_from")]
            agg_from,
            ..
        } => {
            // An aggregate UPDATE ... FROM: its SELECT's loops.
            #[cfg(feature = "nested_from")]
            if *agg_from
                && let Some(d) = from_sources
                    .as_slice()
                    .first()
                    .and_then(|s| s.derived.as_deref())
            {
                w.select_sub(d, 0);
                w.exprs(returning.as_slice(), 0, &[]);
                return;
            }
            // An UPDATE ... FROM the join planner ordered (v0.17
            // review fix): its loops as a SELECT's.
            #[cfg(feature = "planner")]
            if let Some(j) = from_join.as_deref() {
                w.update_from = true;
                let c = Core {
                    sources: j.sources.as_slice(),
                    items: &[],
                    filter: None,
                    group_by: &[],
                    having: None,
                    order_by: &[],
                    distinct: false,
                    has_agg: false,
                    values: &[],
                    sel: 0,
                    vchain: false,
                };
                w.body(&c, 0, false, &c);
                if let Some(f) = &j.filter {
                    w.exprs(core::slice::from_ref(f), 0, &[]);
                }
                w.exprs(j.sets.as_slice(), 0, &[]);
                w.exprs(returning.as_slice(), 0, &[]);
                return;
            }
            let alias = match ast {
                Ast::Update { alias, .. } => *alias,
                _ => None,
            };
            let mut es: AVec<RExpr> = AVec::new();
            for (_, e) in sets.iter() {
                es.push(e.clone());
            }
            w.write(
                table(*root),
                target(*root, alias).as_slice(),
                #[cfg(feature = "expr_index")]
                access.as_deref(),
                filter.as_ref(),
                from_sources.as_slice(),
                es.as_slice(),
                returning.as_slice(),
            );
            #[cfg(feature = "planner")]
            if let Some(t) = table(*root) {
                let mut assigned: AVec<bool> = AVec::new();
                for _ in t.columns.iter() {
                    assigned.push(false);
                }
                let mut rowid = false;
                for (tg, _) in sets.iter() {
                    match tg {
                        super::Target::Col(c) => {
                            if let Some(x) = assigned.as_mut_slice().get_mut(*c) {
                                *x = true;
                            }
                        }
                        super::Target::Rowid => rowid = true,
                    }
                }
                fk_lines(w, conn, t, Some((assigned.as_slice(), rowid)), arena);
            }
        }
        Plan::Delete {
            #[cfg(feature = "expr_index")]
            access,
            root,
            filter,
            returning,
            ..
        } => {
            // With no WHERE, trigger (RETURNING is one) or foreign key the
            // pin clears the B-trees whole: no loop.
            #[cfg(feature = "expr_index")]
            let programs = table(*root).is_some_and(|t| conn.delete_programs(arena, t));
            #[cfg(all(feature = "triggers", not(feature = "expr_index")))]
            let programs = table(*root).is_some_and(|t| {
                let n = handle_bytes(ca, t.name);
                conn.catalog
                    .triggers_on(ca, n)
                    .any(|tr| tr.event == crate::sql::ast::TrigEvent::Delete)
            });
            #[cfg(not(any(feature = "triggers", feature = "expr_index")))]
            let programs = false;
            if filter.is_none() && returning.is_empty() && !programs {
                return;
            }
            // The pin deletes in one pass, reading whole rows, unless
            // triggers, foreign keys or a WHERE subquery make it collect the rowids first.
            #[cfg(feature = "expr_index")]
            let access = access.as_deref().map(|a| {
                let mut a = a.clone();
                a.eqp.1 &= !a.one_pass || table(*root).is_some_and(|t| !t.has_rowid());
                a
            });
            let alias = match ast {
                Ast::Delete { alias, .. } => *alias,
                _ => None,
            };
            w.write(
                table(*root),
                target(*root, alias).as_slice(),
                #[cfg(feature = "expr_index")]
                access.as_ref(),
                filter.as_ref(),
                &[],
                &[],
                returning.as_slice(),
            );
            #[cfg(feature = "planner")]
            if let Some(t) = table(*root) {
                fk_lines(w, conn, t, None, arena);
            }
        }
        Plan::Insert {
            select,
            rows_r,
            rows_v,
            returning,
            #[cfg(feature = "planner")]
            root,
            ..
        } => {
            if let Some(p) = select {
                w.select_sub(p, 0);
            }
            if rows_v.len() > 1 {
                w.add_n(0, b"SCAN ", rows_v.len() as u32, b"-ROW VALUES CLAUSE");
            }
            if let Some(rows) = rows_r {
                if rows.len() > 1 {
                    values_line(w, 0, rows.as_slice());
                }
                for r in rows.iter() {
                    w.exprs(r.as_slice(), 0, &[]);
                }
            }
            // The DO UPDATE runs inside the constraint checks: its
            // WHERE, its SET, and the RETURNING it fires (the pin
            // codes the RETURNING again for the update) — v0.16
            // review fix: none of these were shown.
            // v0.17 (#45): once per conflict check its clause
            // arbitrates, in the pin's code order.
            for up in upsert_sites(plan).iter() {
                let n = w.seen.len();
                if let Some(f) = &up.filter {
                    w.exprs(core::slice::from_ref(f), 0, &[]);
                }
                for (_, e) in up.sets.iter() {
                    w.exprs(core::slice::from_ref(e), 0, &[]);
                }
                w.exprs(returning.as_slice(), 0, &[]);
                w.seen.truncate(n);
            }
            w.exprs(returning.as_slice(), 0, &[]);
            #[cfg(feature = "planner")]
            if let Some(t) = table(*root) {
                fk_insert_lines(w, conn, t, plan, arena);
            }
        }
        Plan::CreateTableAs {
            select: Some(p), ..
        } => w.select_sub(p, 0),
        // A TEMP INSERT ... SELECT or CREATE ... AS SELECT that main
        // feeds (v0.17 fix, #99: nothing was shown).
        Plan::Temp { feed: Some(f), .. } => w.select_sub(&f.select, 0),
        // A write of a view through INSTEAD OF triggers: the rows are
        // computed, then each is handed to the triggers.
        #[cfg(feature = "triggers")]
        Plan::Instead(ip) => {
            let (name, insert) = match ast {
                Ast::Update { table, alias, .. } | Ast::Delete { table, alias, .. } => {
                    (alias.unwrap_or(*table), false)
                }
                Ast::Insert { table, .. } => (*table, true),
                _ => (crate::arena::ABytes::EMPTY, true),
            };
            if !(insert && !ip.source.values.is_empty() && ip.source.compound.is_empty()) {
                w.select_sub(&ip.source, 0);
            }
            if !insert {
                w.add(0, &[b"SCAN ", handle_bytes(arena, name)]);
            }
        }
        _ => {}
    }
}

/// EXPLAIN QUERY PLAN's foreign-key child scans after a parent
/// DELETE / UPDATE's loops (v0.17, `planner`; the pin's
/// `fkScanChildren`, once per key for a DELETE, for the old and then
/// the new row for an UPDATE).
#[cfg(feature = "planner")]
fn fk_lines<S: Storage>(
    w: &mut Walk<'_>,
    conn: &Connection<S>,
    t: &TableDef,
    upd: Option<(&[bool], bool)>,
    arena: &Arena,
) {
    let ca = &conn.catalog_arena;
    let ev = match upd {
        Some((a, r)) => super::fkey::Event::Update(a, r),
        None => super::fkey::Event::Delete,
    };
    let scans = conn.fk_scans(handle_bytes(ca, t.name), ev, true, arena);
    let lines = fk_child_lines(conn, w, scans.as_slice(), arena);
    let rounds = if upd.is_some() { 2 } else { 1 };
    for _ in 0..rounds {
        for l in lines.iter() {
            w.add(0, &[l.as_slice()]);
        }
    }
}

/// An INSERT's foreign-key child scans on its parent side (v0.17
/// review fix, `planner`; in the pin's code order): one round for
/// each REPLACE that can delete a row (the rowid when the INSERT
/// supplies it, each UNIQUE index whose action is REPLACE), the old
/// and the new row of an upsert DO UPDATE that changes a key, then
/// the inserted row's — only for a deferred key, unless the INSERT
/// writes more than one row (`isMultiWrite`: a SELECT or several
/// VALUES rows, a REPLACE, RETURNING, INSERT triggers, or a DO
/// UPDATE that changes a key).
#[cfg(feature = "planner")]
fn fk_insert_lines<S: Storage>(
    w: &mut Walk<'_>,
    conn: &Connection<S>,
    t: &TableDef,
    plan: &super::Plan,
    arena: &Arena,
) {
    use super::fkey::Event;
    let super::Plan::Insert {
        targets,
        rows_v,
        rows_r,
        select,
        ipk_act,
        indexes,
        returning,
        upsert,
        cols,
        rowid_alias,
        ..
    } = plan
    else {
        return;
    };
    let ca = &conn.catalog_arena;
    let name = handle_bytes(ca, t.name);
    let rowid_given = targets.iter().any(|x| {
        matches!(x, super::Target::Rowid)
            || matches!(x, super::Target::Col(c) if Some(*c) == *rowid_alias)
    });
    let deletes = usize::from(*ipk_act == super::ConflictAction::Replace && rowid_given)
        + indexes
            .iter()
            .filter(|ix| ix.unique && ix.act == super::ConflictAction::Replace)
            .count();
    let mut upd: AVec<super::fkey::FkScan> = AVec::new();
    for up in upsert
        .iter()
        .flat_map(|u| u.chain())
        .filter(|u| u.do_update)
    {
        let (a, r) = super::assigned_columns(up.sets.as_slice(), cols.len(), *rowid_alias);
        for x in conn.fk_scans(name, Event::Update(a.as_slice(), r), true, arena) {
            upd.push(x);
        }
    }
    #[cfg(feature = "triggers")]
    let trig = conn.catalog.triggers_on(ca, name).any(|x| {
        x.event == crate::sql::ast::TrigEvent::Insert
            && x.time != crate::sql::ast::TrigTime::Instead
    }) || super::trigger::foreign_fires(conn, name, crate::sql::ast::TrigEvent::Insert);
    #[cfg(not(feature = "triggers"))]
    let trig = false;
    let multi = select.is_some()
        || rows_v.len() > 1
        || rows_r.as_ref().is_some_and(|r| r.len() > 1)
        || deletes > 0
        || !returning.is_empty()
        || !upd.is_empty()
        || trig;
    if deletes > 0 {
        let all = conn.fk_scans(name, Event::Delete, true, arena);
        let lines = fk_child_lines(conn, w, all.as_slice(), arena);
        for _ in 0..deletes {
            for l in lines.iter() {
                w.add(0, &[l.as_slice()]);
            }
        }
    }
    let lines = fk_child_lines(conn, w, upd.as_slice(), arena);
    for _ in 0..2 {
        for l in lines.iter() {
            w.add(0, &[l.as_slice()]);
        }
    }
    let ins = conn.fk_scans(name, Event::Insert, multi, arena);
    for l in fk_child_lines(conn, w, ins.as_slice(), arena).iter() {
        w.add(0, &[l.as_slice()]);
    }
}

/// Each child scan's loop line: the child's loop for `parent_value =
/// child.key`, planned as a read of the key columns (v0.17 review
/// fix: the parent value carries the parent column's affinity and,
/// unless it is the INTEGER PRIMARY KEY, its collation, so an index
/// of another affinity class or collation is not searched; a key the
/// index does not hold whole is no covering read; a full scan reads
/// a narrower covering index).
#[cfg(feature = "planner")]
fn fk_child_lines<S: Storage>(
    conn: &Connection<S>,
    w: &mut Walk<'_>,
    scans: &[super::fkey::FkScan],
    arena: &Arena,
) -> AVec<AVec<u8>> {
    let ca = &conn.catalog_arena;
    let mut lines: AVec<AVec<u8>> = AVec::new();
    for (root, ccols, keys) in scans.iter() {
        let Some(c) = conn.catalog.tables.iter().find(|x| x.root == *root) else {
            continue;
        };
        let name = handle_bytes(ca, c.name);
        let mut sp = SubSource {
            root: c.root,
            ncols: c.columns.len(),
            rowid_alias: c.rowid_alias,
            ..placeholder(name)
        };
        for col in c.columns.iter() {
            sp.affs.push(col.affinity);
            sp.defaults.push(crate::record::OwnedValue::Null);
        }
        let mut filter: Option<RExpr> = None;
        for (k, (paff, pcoll, ipk)) in ccols.iter().zip(keys.iter()) {
            let Some(col) = c.columns.as_slice().get(*k) else {
                continue;
            };
            let key = if Some(*k) == c.rowid_alias {
                RExpr::Rowid(0)
            } else {
                RExpr::Column(*k, col.affinity, Some(col.coll))
            };
            let reg = RExpr::AffLiteral(
                crate::record::OwnedValue::Null,
                Some(if *ipk {
                    crate::record::Affinity::Integer
                } else {
                    *paff
                }),
                None,
            );
            let val = if *ipk {
                reg
            } else {
                RExpr::Collate(Box::new(reg), *pcoll, crate::record::Implicit::NO)
            };
            filter = Some(super::and_expr(
                filter,
                RExpr::Binary(crate::sql::BinOp::Eq, Box::new(val), Box::new(key)),
            ));
        }
        let info = super::xindex::CoreInfo {
            items: &[],
            filter: filter.as_ref(),
            group_by: &[],
            having: None,
            order_by: &[],
            has_agg: false,
            distinct: false,
            limit: None,
            also_reads: &[],
        };
        let mut one = [sp];
        if conn
            .plan_accesses(arena, &mut one, &[0], 0, (0, 0), &info)
            .is_err()
        {
            continue;
        }
        let [sp] = one;
        let mut line = AVec::new();
        line.extend_from_slice(b"SCAN ");
        line.extend_from_slice(name);
        if let Some(a) = sp.access.as_deref() {
            w.access(&sp, a, &mut line);
        }
        lines.push(line);
    }
    lines
}

/// Run `text` (an EXPLAIN QUERY PLAN) on `c` and collect its rows.
pub(super) async fn collect<T: Storage>(
    c: &mut Connection<T>,
    text: &[u8],
) -> Result<EqpRows, T::Error> {
    let Ok(t) = core::str::from_utf8(text) else {
        return Err(Error::Unsupported);
    };
    let prep: Prep<'_, '_, T> = Box::pin(c.prepare(t));
    let st = prep.await?;
    // The rows as made, marks included (`COUNT_MARK`).
    match &st.plan {
        Plan::Explain(rows) => Ok(rows.clone()),
        _ => Err(Error::Unsupported),
    }
}

/// `collect` on `c` with other databases' tables `lent`.
#[cfg(feature = "attach")]
async fn collect_lent<T: Storage>(
    c: &mut Connection<T>,
    lent: &mut super::far::Lent,
    text: &[u8],
) -> Result<EqpRows, T::Error> {
    lent.install(c);
    let r = collect(c, text).await;
    super::far::give_back(c);
    r
}

impl<S: Storage> Statement<'_, S> {
    /// The EXPLAIN QUERY PLAN rows of this statement's plan (v0.16,
    /// `explain`). A statement routed to the TEMP or an attached
    /// database is explained there.
    pub(super) async fn eqp_rows(&mut self) -> Result<EqpRows, S::Error> {
        #[cfg(feature = "params")]
        if matches!(self.plan, Plan::Deferred) {
            return Err(Error::Unsupported);
        }
        let text = |sql: &[u8]| {
            let mut t = copy_vec(b"EXPLAIN QUERY PLAN ");
            t.extend_from_slice(sql);
            t
        };
        if let Plan::Temp {
            sql, feed: None, ..
        } = &self.plan
        {
            let t = text(sql.as_slice());
            #[cfg(feature = "temp_triggers")]
            if self.conn.temp_main_fn(sql.as_slice()) {
                let link = super::far::Link::default();
                let fut: core::pin::Pin<Box<dyn core::future::Future<Output = _> + '_>> =
                    Box::pin(super::trigger::xdb::on_temp(self.conn, link, |c| {
                        Box::pin(async move { collect(c, t.as_slice()).await })
                    }));
                let (r, lost) = fut.await?;
                return r.map_err(|e| lost.unwrap_or(temp::mem_err(e)));
            }
            let c = self.conn.temp_conn().await?;
            return collect(c, t.as_slice()).await.map_err(temp::mem_err);
        }
        #[cfg(feature = "attach")]
        if let Plan::Att(p) = &self.plan {
            let (db, t) = (p.db, text(p.sql.as_slice()));
            // One whose table has TEMP triggers runs in main's place, and
            // is explained there (v0.17, #96).
            #[cfg(feature = "temp_triggers")]
            if self.conn.att_crosses(db, p.sql.as_slice()).0 {
                let mut lent = self.conn.lend_names(p.ext.as_slice(), false).await?;
                let g = super::trigger::xdb::RotIn::new(self.conn, db);
                let fut: core::pin::Pin<
                    Box<dyn core::future::Future<Output = Result<EqpRows, S::Error>> + '_>,
                > = Box::pin(collect_lent(&mut *g.0, &mut lent, t.as_slice()));
                return fut.await;
            }
            #[cfg(feature = "temp_triggers")]
            if db == super::attach::TEMP_DB && self.conn.temp_main_fn(p.sql.as_slice()) {
                let mut lent = self.conn.lend_beside(p.ext.as_slice(), false).await?;
                let link = lent.link();
                let fut: core::pin::Pin<Box<dyn core::future::Future<Output = _> + '_>> =
                    Box::pin(super::trigger::xdb::on_temp(self.conn, link, |c| {
                        Box::pin(async move { collect_lent(c, &mut lent, t.as_slice()).await })
                    }));
                let (r, lost) = fut.await?;
                return r.map_err(|e| lost.unwrap_or(temp::mem_err(e)));
            }
            let mut lent = self.conn.lend_tabs(p.ext.as_slice(), false).await?;
            let Some((target, mut host)) = self.conn.apart(db, &lent) else {
                return Err(Error::Schema {
                    kind: SchemaKind::NoSuchDatabase,
                });
            };
            let mut r = Err(Error::Unsupported);
            let served = host
                .serve(Box::pin(async {
                    r = match target {
                        super::far::Target::Temp(c) => collect_lent(c, &mut lent, t.as_slice())
                            .await
                            .map_err(temp::mem_err),
                        super::far::Target::Att(c) => {
                            collect_lent(c, &mut lent, t.as_slice()).await
                        }
                    };
                }))
                .await;
            return served.and(r);
        }
        let conn = &*self.conn;
        #[cfg_attr(not(feature = "attach"), allow(unused_mut))]
        let mut walk = Walk::new(&conn.catalog, &conn.catalog_arena, conn.env.calls());
        #[cfg(feature = "attach")]
        if conn.alias.is_none() && !conn.is_temp {
            walk.dbs.push(None);
            walk.dbs
                .push(conn.temp.as_deref().map(|c| (&c.catalog, &c.catalog_arena)));
            for a in conn.attached.iter() {
                walk.dbs
                    .push(Some((&a.conn.catalog, &a.conn.catalog_arena)));
            }
            for e in conn.ext.borrow().iter() {
                walk.exts.push(e.db);
            }
        }
        #[cfg(feature = "attach_index")]
        if conn.alias.is_some() || conn.is_temp {
            // What main lent it (`session::far`), in `ext`'s order.
            walk.dbs.push(None);
            for e in conn.ext.borrow().iter() {
                walk.exts
                    .push(u8::try_from(walk.dbs.len()).unwrap_or(u8::MAX));
                walk.dbs.push(conn.reach(e.db).map(|o| match o {
                    super::xindex::Own::Db(c) => (&c.catalog, &c.catalog_arena),
                    super::xindex::Own::Temp(c) => (&c.catalog, &c.catalog_arena),
                }));
            }
        }
        let (plan, ast, arena) = (&self.plan, &self.ast, &self.arena);
        Ok(walk.run(&|w| describe(w, plan, ast, arena, conn)))
    }

    /// Step an EXPLAIN QUERY PLAN: its rows (id, parent, notused,
    /// detail), made when it was prepared.
    pub(super) async fn step_explain(&mut self) -> Result<Step, S::Error> {
        if !self.query_loaded {
            let Plan::Explain(rows) = &self.plan else {
                return Err(Error::Unsupported);
            };
            let mut out = AVec::new();
            for (id, parent, d) in rows.iter() {
                let mut r = AVec::new();
                r.push(OwnedValue::Integer(*id));
                r.push(OwnedValue::Integer(*parent));
                r.push(OwnedValue::Integer(0));
                let d = d.as_slice();
                let d = d.strip_suffix(&[COUNT_MARK]).unwrap_or(d);
                r.push(OwnedValue::Text(copy_vec(d)));
                out.push(r);
                self.query_rowids.push(None);
            }
            self.query_rows = out;
            self.query_loaded = true;
            self.query_pos = 0;
        }
        let r = self.step_query().await;
        // The pin's EXPLAIN of a write ends as one that changed no
        // row: `changes()` is 0 after it.
        if matches!(r, Ok(Step::Done)) {
            let w = match &self.ast {
                Ast::With { body, .. } => &**body,
                a => a,
            };
            if matches!(
                w,
                Ast::Insert { .. } | Ast::Update { .. } | Ast::Delete { .. }
            ) {
                self.conn.env.changes.set(0);
            }
        }
        r
    }
}

/// An index lookup's (index name, key column name).
type IndexLine = (AVec<u8>, AVec<u8>);

/// The lookup a single-table scan's `WHERE col = literal` made
/// (`Connection::plan_legacy_select`): whether it seeks the rowid,
/// or the index (name, key column) it reads. An `Access::Empty`
/// lookup (a NULL, or a literal no rowid equals) is the seek the
/// literal's column took, decided before reading anything.
fn legacy_lookup<S: Storage>(
    conn: &Connection<S>,
    ast: &Ast,
    arena: &Arena,
    access: &Access,
) -> (bool, Option<IndexLine>) {
    let ca = &conn.catalog_arena;
    #[cfg_attr(
        not(all(feature = "indexes", not(feature = "expr_index"))),
        allow(unused_variables)
    )]
    let index_line = |root: u32| {
        let ix = conn.catalog.indexes.iter().find(|i| i.root == root)?;
        let t = conn.catalog.find(ca, handle_bytes(ca, ix.table))?;
        let c = ix.columns.as_slice().first()?.col?;
        let col = t.columns.as_slice().get(c)?;
        Some((
            copy_vec(handle_bytes(ca, ix.name)),
            copy_vec(handle_bytes(ca, col.name)),
        ))
    };
    match access {
        Access::FullScan => (false, None),
        Access::Rowid(_) => (true, None),
        #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
        Access::Index { root, .. } => (false, index_line(*root)),
        Access::Empty => {
            let Ast::Select(s) = ast else {
                return (false, None);
            };
            let (Some(f), Some(Expr::Binary(BinOp::Eq, l, _))) =
                (s.from.as_slice().first(), s.filter.as_ref())
            else {
                return (false, None);
            };
            let (Expr::Column { name, .. }, Some(t)) = (
                l.as_ref(),
                conn.catalog.find(ca, handle_bytes(arena, f.table)),
            ) else {
                return (false, None);
            };
            match conn.resolve_target(arena, t, handle_bytes(arena, *name), true) {
                Ok(Target::Rowid) => (true, None),
                Ok(Target::Col(i)) if Some(i) == t.rowid_alias => (true, None),
                #[cfg(all(feature = "indexes", not(feature = "expr_index")))]
                Ok(Target::Col(i)) => match conn.plan_index_access(
                    t,
                    handle_bytes(arena, f.table),
                    i,
                    arena,
                    Literal::Integer(0),
                ) {
                    Some(Access::Index { root, .. }) => (false, index_line(root)),
                    _ => (false, None),
                },
                _ => (false, None),
            }
        }
    }
}

/// Put back the schema qualifiers of a statement routed to the TEMP
/// or an attached database (v0.16 review fix): that database runs
/// the statement's text with the qualifiers `schema.` cut (and
/// `sqlite_temp_schema` / `sqlite_temp_master` read as its
/// `sqlite_schema`), so its loops name the tables bare; the pin
/// prints `SCAN temp.t` for `FROM temp.t`, the schema as written.
/// `sql` is the statement as written; `temp`: the TEMP route.
pub(super) fn requalify<E>(
    rows: &mut EqpRows,
    sql: &[u8],
    schema: &[u8],
    temp: bool,
    arena: &Arena,
) {
    use crate::sql::lexer::Tok;
    let Ok(toks) = crate::sql::parser::tokens::<E>(sql, arena) else {
        return;
    };
    let t = toks.as_slice();
    let name = |i: usize| match t.get(i).map(|x| x.tok) {
        Some(Tok::Ident(h, _)) | Some(Tok::Text(h)) => Some(handle_bytes(arena, h)),
        _ => None,
    };
    let is_dot = |i: usize| t.get(i).is_some_and(|x| x.tok == Tok::Dot);
    // (the name the routed database prints, the pin's).
    let mut map: AVec<(AVec<u8>, AVec<u8>)> = AVec::new();
    for i in 0..t.len() {
        let Some(n) = name(i) else { continue };
        if is_dot(i + 1) {
            continue;
        }
        let shown: &[u8] = if temp && super::temp::is_temp_schema_name(n) {
            b"sqlite_schema"
        } else {
            n
        };
        let q = i
            .checked_sub(2)
            .filter(|_| i.checked_sub(1).is_some_and(is_dot))
            .and_then(|k| name(k).filter(|q| eq_ci(q, schema)).map(|q| (k, q)));
        let mut pin = AVec::new();
        match q {
            Some((k, q)) if k.checked_sub(1).is_none_or(|d| !is_dot(d)) => {
                pin.extend_from_slice(q);
                pin.push(b'.');
            }
            Some(_) => continue,
            None if temp && shown != n => {}
            None => continue,
        }
        pin.extend_from_slice(n);
        if !map.iter().any(|(s, _)| s.as_slice() == shown) {
            map.push((copy_vec(shown), pin));
        }
    }
    for (_, _, d) in rows.as_mut_slice().iter_mut() {
        if d.as_slice().last() == Some(&COUNT_MARK) {
            continue;
        }
        let at = if d.as_slice().starts_with(b"SCAN ") {
            5
        } else if d.as_slice().starts_with(b"SEARCH ") {
            7
        } else if cfg!(feature = "planner") && d.as_slice().starts_with(b"BLOOM FILTER ON ") {
            16
        } else {
            continue;
        };
        let rest = d.as_slice().get(at..).unwrap_or(&[]);
        let Some((shown, pin)) = map.iter().find(|(s, _)| {
            rest.starts_with(s.as_slice()) && rest.get(s.len()).is_none_or(|c| *c == b' ')
        }) else {
            continue;
        };
        let mut out = AVec::new();
        out.extend_from_slice(d.as_slice().get(..at).unwrap_or(&[]));
        out.extend_from_slice(pin.as_slice());
        out.extend_from_slice(rest.get(shown.len()..).unwrap_or(&[]));
        *d = out;
    }
}

/// The DO UPDATE clauses an INSERT's upsert codes, one per conflict
/// check it arbitrates, in the pin's code order (v0.17, #45; see
/// `upsert_update_sites`).
fn upsert_sites(plan: &super::Plan) -> AVec<&super::UpsertPlan> {
    let super::Plan::Insert {
        upsert: Some(up),
        targets,
        rowid_alias,
        #[cfg(feature = "indexes")]
        indexes,
        ..
    } = plan
    else {
        return AVec::new();
    };
    let rowid_given = targets.iter().any(|x| {
        matches!(x, super::Target::Rowid)
            || matches!(x, super::Target::Col(c) if Some(*c) == *rowid_alias)
    });
    #[cfg(feature = "indexes")]
    {
        super::upsert_update_sites(up, indexes.as_slice(), *rowid_alias, rowid_given)
    }
    #[cfg(not(feature = "indexes"))]
    {
        up.chain()
            .find(|u| u.target.is_none() || u.targets_rowid())
            .filter(|u| rowid_given && u.do_update)
            .into_iter()
            .collect()
    }
}
